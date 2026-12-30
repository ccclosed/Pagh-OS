# TODO: что можно добавить в ядро pagh

Снимок дерева: коммит `02a1bca2`, `Cargo.toml` = `2.25.0`.

Список собран по текущему коду и документации: `README.md`, `AGENTS.md`
(раздел «Известные открытые пробелы»), `SECURITY.md`, `docs/HARDENING.md`,
`docs/security-model.md`, `docs/security/groups.md`, `docs/hybrid-integration-plan.md`
и `README.md` подсистем в `src/`. Каждый пункт — самостоятельная тема для PR;
перед работой стоит обновить README подсистемы и добавить host-свойство, если
логика чистая.

Обозначения:

- **P0** — небольшой объём, высокая отдача, почти ничего не ломает.
- **P1** — следующий уровень: заметная функциональность или важная граница.
- **P2** — крупный проект на несколько этапов.
- **S/M/L/XL** — грубая оценка: дни / недели / месяц+ / сезон+.

---

## 0. Быстрые победы

- [ ] **Недостающие базовые сисколлы: `link`, `linkat`, `symlink`, `symlinkat`, `mknod`, `mknodat`** (P0, S).
  Сейчас `SUPPORTED_SYSCALLS` не содержит ни одного из них: userspace не может
  создать жёсткую/символическую ссылку или узел устройства, хотя VFS это умеет
  внутри (`src/arch/x86_64/linux/abi.rs`, `src/vfs/mod.rs`). Нужны ветки
  диспетчера, проверки прав на родительский каталог, хост-свойства на политику.

- [ ] **`prctl(2)`** (P0, S).
  Нет ни номера, ни обработчика. Минимум: `PR_SET_NAME`/`PR_GET_NAME`,
  `PR_SET_DUMPABLE`, `PR_SET_NO_NEW_PRIVS`, `PR_SET_PDEATHSIG`,
  `PR_SET_CHILD_SUBREAPER`. `NO_NEW_PRIVS` и `DUMPABLE` прямо нужны
  setuid-модели (`SECURITY.md`), а имя процесса полезно `ps`/`/proc`.
  `src/arch/x86_64/linux/abi.rs`, `src/task/compat.rs`.

- [ ] **`utimensat`/`futimens`** (P0, S).
  `touch`, `tar`, `cp -p` не могут выставить mtime/atime. ext2 уже хранит
  метаданные inode, нужна только обвязка `AT_SYMLINK_NOFOLLOW`/`UTIME_NOW`.

- [x] **`close_range(2)`** (P0, S).
  Включительный диапазон, пропуск дырок, `UINT_MAX`, `CLOSE_RANGE_CLOEXEC` и
  `CLOSE_RANGE_UNSHARE` (fd-таблица уже частная для потока). Host-свойство
  `close_range` и `LXSELFTEST close_range` проверяют границы, флаги и эффект.

- [ ] **`waitid`, `pidfd_open`, `pidfd_send_signal`** (P0, S/M).
  `wait4` есть, остального нет. pidfd часто зовут современные
  libc и менеджеры процессов; он заодно даёт гонко-безопасную адресацию
  процесса, которой сейчас не хватает `kill` по pid.

- [ ] **`mlock`/`mlockall`/`munlock`/`mincore`** (P0, S).
  `mlock` отсутствует в таблице. Для IPC-серверов и криптоключей это базовый
  примитив «не выгружай и не перемещай»; `mincore` нужен профилировщикам и
  аллокаторам.

- [ ] **ACPI poweroff/reboot и `reboot(2)`** (P0, S).
  Есть только разбор MADT (`src/arch/x86_64/acpi.rs`); FADT/DSDT не читаются,
  команды выключения нет. Минимум: `FADT`, поиск `_S5_` (или reset через
  8042), `reboot(2)`, UEFI `ResetSystem` как запасной путь. Без этого машину
  нельзя штатно выключить из ОС.

- [ ] **`/proc/<pid>/task/*` и недостающие поля `/proc`** (P0, S).
  Уже есть `/proc/<pid>/{stat,status,maps,...}`, но нет каталога задач и
  части необязательных полей `mountinfo`/`statfs` (`AGENTS.md`, `docs/procfs.md`).
  `thread_group_pids(tgid)` уже даёт готовый снапшот тредов.

- [ ] **User-space ASLR** (P0, S).
  Случайность сейчас есть только в `AT_RANDOM`; база стека, mmap и ELF-образа
  фиксирована (`src/task/stack_map.rs`, `src/memory/layout.rs`). Рандомизировать
  `USER_STACK_TOP`, `USER_MMAP_BASE` и bias `ET_DYN` на страничной сетке.

- [ ] **Микрокод CPU при загрузке** (P0, S).
  Нет загрузки микрокода, хотя это дёшево: файл `intel-ucode`/`amd-ucode` с
  загрузочного носителя + `WRMSR 0x79`. Закрывает часть errata и security-дыр
  до того, как их начнёт исправлять ОС.

- [ ] **`init_on_alloc`/`init_on_free` и охрана кучи** (P0/P1, S/M).
  Куча выдаёт непроинициализированную память, а `Uninit`-чтения из ядра уже
  приводили к находкам аудита. Обнуление при выдаче/освобождении, guard-страницы
  и карантин для `good_memory_allocator`-обёртки (`src/memory/heap.rs`).

- [ ] **vDSO (и, при необходимости, эмуляция vsyscall)** (P1, M).
  `vdso`/`vsyscall` в дереве отсутствуют. vDSO для `clock_gettime`,
  `gettimeofday`, `time`, `getcpu` убирает сисколл с горячего пути glibc и
  делает поведение ближе к Linux; старые статические бинари иногда ждут
  vsyscall-страницу.

---

## 1. Архитектура, планировщик, синхронизация

- [ ] **SMP: подъём AP** (P2, XL).
  Сейчас явно «одно CPU, строгий Round-Robin» (`src/task/README.md`), а `-smp`
  не используется в `run.sh`. Нужны: разбор processor-записей MADT, trampoline
  `INIT`/`SIPI`, per-CPU GDT/TSS/IDT/стеки, APIC-ID, IPI, per-CPU тики, отдельные
  runqueue и балансировка, TLB shootdown, multicore-safe спинлоки.
  Это самый большой архитектурный пробел.

- [ ] **Per-CPU инфраструктура** (P1, M).
  `GS`-базированные per-CPU данные, `this_cpu()`, per-CPU счётчики и аллокаторы,
  локальные очереди. Без этого SMP будет набором глобальных локов.

- [ ] **Классы планировщика и приоритеты** (P1, L).
  Только RR; `sched_setscheduler` принимает лишь `SCHED_OTHER`,
  `getpriority` всегда 20, `sched_rr_get_interval` отдаёт нули
  (`src/arch/x86_64/linux/misc.rs`). Добавить хотя бы `SCHED_FIFO`/`SCHED_RR`
  с приоритетами и EEVDF/CFS-подобный справедливый класс, а также
  `sched_setattr`/`sched_getattr`.

- [ ] **Реальный CPU affinity** (P1, S после SMP).
  `sched_{set,get}affinity` сейчас принимают только CPU 0 и возвращают маску
  `1` (`src/arch/x86_64/linux/misc.rs`).

- [ ] **Sleepable-примитивы: mutex, rwlock, wait queue, completion, semaphore** (P1, L).
  В `src/sync/` только `Spinlock`, который глушит прерывания; блокирующие
  ожидания сделаны кооперативными циклами `yield_current()`. Для драйверов и
  будущего SMP нужны нормальные очереди ожидания и приоритетное наследование
  (PI-futex тоже опирается на них).

- [ ] **Асинхронный executor ядра** (P1, M).
  Сейчас асинхронность точечная (`block_on` в TLS, циклы в net/task). Нужен
  executor с waker'ами и очередью готовности, чтобы драйверы и I/O не держали
  поток.

- [ ] **Расширенное управление FPU/CPU-состоянием: XSAVE/AVX/AMX** (P1, M).
  `src/task/fpu.rs` сохраняет только 512-байтный FXSAVE; AVX/XSAVE-состояние
  не учитывается, поэтому AVX в userspace пока нельзя безопасно разрешать.
  Добавить `XGETBV`, per-task XSAVE-область и ленивое выделение.

- [ ] **PCID/INVPCID, FSGSBASE, SMAP, CET/shadow stack, PKU** (P1/P2, M/L).
  Сейчас используется только SMEP (и только если CPUID его показывает),
  `SECURITY.md` честно перечисляет остальное. PCID уменьшит стоимость
  переключения CR3, SMAP закроет класс kernel-доступа к user-памяти,
  CET/PKU — отдельные проекты.

- [ ] **5-уровневые таблицы (LA57)** (P2, L).
  `memory::vmm` рассчитан на 4 уровня. LA57 расширит адресное пространство и
  пригодится для больших RAM/VA-окон IPC.

- [ ] **CPU hotplug и offline** (P2, XL).
  После SMP: остановка/запуск ядра на CPU, миграция задач, drain per-CPU очередей.

- [ ] **32-битный Linux-ABI (ia32)** (P2, XL).
  Сейчас грузятся только 64-битные ELF. Совместимость с i386 потребует
  отдельных syscall-входов, структур ABI, сегментов и vDSO32.

---

## 2. Память

- [ ] **Единый page cache + file-backed `MAP_SHARED` + writeback** (P1, XL).
  Сейчас `MAP_SHARED` обычного файла отвергается `EINVAL`
  (`src/arch/x86_64/linux/mem_sys.rs`), а ext2 ходит в блочное устройство
  напрямую. Нужны: кэш страниц по (устройство, inode, offset), грязные страницы,
  фоновый writeback, согласование с WAL и `msync`.
  Это фундамент для нормального mmap, swap и производительности ФС.

- [ ] **Swap: устройство/файл, reclaim, OOM killer** (P2, XL).
  `swapon`/`swapoff` отсутствуют, reclaim'а нет, OOM в ядре приводит к abort.
  Минимум: swap-слоты, LRU активных/неактивных страниц, вытеснение anon-страниц,
  выбор жертвы вместо паники.

- [ ] **Растущая куча и slab-аллокатор** (P1, L).
  `HEAP_INITIAL_PAGES = 512 MiB`, роста нет, OOM = null → abort
  (`src/memory/README.md`). Добавить рост региона, кэши slab для частых объектов
  (fd, VmRegion, Tcb, страницы IPC) и fallible-пути.

- [ ] **Huge pages/THP, `MAP_POPULATE`, `MAP_LOCKED`, расширенный `madvise`** (P1, M).
  Сейчас есть только базовый anon mmap и demand paging; 2 MiB-страницы для
  user-пространства не выдаются, хотя VMM умеет ходить по huge pages.
  Это уменьшит TLB-давление у больших процессов.

- [ ] **Применять rlimits, а не только отдавать их** (P1, M).
  `getrlimit`/`setrlimit` есть, но `FD_TABLE_LIMIT` жёстко 1024, а пределы на
  адресное пространство/стек/data/core/nproc реально не ограничивают. Нужно
  проверять их в mmap/brk/fork/exec и в аллокациях fd.

- [ ] **KPTI / изоляция таблиц ядра от user-пространства** (P2, L).
  Общие листовые таблицы ядра между адресными пространствами названы
  структурным ограничением в `SECURITY.md`. KPTI (или аналогичная изоляция)
  сильно уменьшит поверхность атак через side channels и stray pointers.

- [ ] **KASLR** (P1, M).
  База ядра и кучи фиксированы, поэтому PoC хардкодят адреса (`SECURITY.md`).
  Нужны рандомизация физической/виртуальной базы, перенос образа и кучи,
  а также учёт этого в стектрейсах/символах.

- [ ] **NUMA/SRAT и локальность памяти** (P2, XL).
  После SMP: разбор SRAT/SLIT, NUMA-узлы в PMM, локальные аллокаторы,
  миграция задач по топологии.

- [ ] **Память под устройства и DMA-буферы** (P1, M).
  Сейчас `map_mmio` живёт в HHDM-окне, а DMA-аллокации для virtio делаются вручную
  (`virtio/hal.rs`). Нужен общий DMA-API: когерентные/стриминговые аллокации,
  маски адресов, выравнивание, учёт IOMMU-доменов.

---

## 3. Файловые системы и хранилище

- [x] **FAT32/exFAT — read-only база** (P1, M).
  Реализованы чтение каталогов/файлов и USB `mount(2)` с `MS_RDONLY`, мутации
  возвращают `EROFS`; есть чистые host-тесты обеих ФС. Запись и форматирование
  остаются открытыми; FAT12/16 не поддерживаются, обход каталогов ограничен.

- [ ] **ext4 (хотя бы read-only, затем журнал/extents/64-bit)** (P2, XL).
  Сейчас только ext2 + собственный WAL. ext4 понадобится для современных Debian-разделов,
  а `metadata_csum`, extents и `huge_file` уже встречаются на реальных дисках.

- [x] **ISO9660 — read-only база с Joliet и ограниченным Rock Ridge** (P1, M).
  Реализованы чтение, USB `mount(2)` с `MS_RDONLY` и отказ мутаций с `EROFS`;
  есть host-тесты. Multi-extent, interleave, zisofs и Rock Ridge relocation
  не поддерживаются; физический CD/DVD-привод и live-boot остаются открытыми.

- [ ] **tmpfs и devtmpfs/sysfs** (P1, M).
  ramfs уже есть, но без swap-учёта и лимитов; `/sys` отсутствует как ФС.
  Полноценные tmpfs/devtmpfs/sysfs нужны для udev-подобных сценариев и `/sys`.

- [ ] **Хранение xattr, ACL, квоты** (P1/P2, M/L).
  Сисколлы `*xattr` перечислены в разделе 7, но хранить атрибуты тоже негде:
  в ext2 нет xattr-блока. Начать с `security.*` и `user.*`, затем POSIX ACL
  и quota.

- [ ] **inotify/fanotify** (P1, M).
  Приложениям (редакторам, композитору, `ppkg`) нужны уведомления об изменениях
  файлов; сейчас их нет.

- [ ] **AHCI/SATA** (P1, L).
  В `src/drivers/` нет `ahci`/`sata`; диски поддерживаются через virtio-blk,
  NVMe и USB MSC. AHCI откроет реальные SATA-машины и типичный QEMU `-device ide-hd`.

- [ ] **Блочный слой: multi-queue, I/O scheduler, discard/TRIM, barriers** (P1, L).
  Сейчас каждый драйвер сам реализует `BlockDevice` с 512-байтными секторами,
  а virtio-blk держит собственный 2 MiB кэш. Нужна общая очередь запросов,
  слияние/сортировка, `discard`, честные `flush`/`FUA`.

- [ ] **NVMe: MSI-X, несколько I/O-очередей, timeout recovery, SMART, shutdown** (P1, M).
  Прямо перечислено в `AGENTS.md`: одна пара очередей, до 4 команд в полёте,
  нет восстановления по таймауту, SMART/self-test и shutdown notification.
  Плюс батчинг RMW для невыровненных записей.

- [ ] **USB mass storage: UAS, 4K-секторы, LBA > 32 бит, несколько LUN** (P1/P2, M).
  Сейчас только BOT/SCSI, 512-байтовый блок, LBA ≤ 32 бит и LUN 0
  (`AGENTS.md`). UAS и 4K нужны для современных SSD-мостов.

- [ ] **Опции монтирования (`ro`, `nosuid`, `noexec`, `nodev`, `noatime`, `sync`)** (P1, M).
  Для setuid-модели `MS_NOSUID` назван явным пробелом (`SECURITY.md`,
  `docs/security/groups.md`). Проверка этих флагов должна быть в VFS, а не в каждой ФС.

- [ ] **WAL: контрольные суммы, replay-тесты, fast recovery** (P1, M).
  Журнал уже есть, но стоит добавить checksum записей, идемпотентный replay
  после обрыва питания и тест «убить QEMU посреди транзакции».

- [ ] **dm-crypt/LUKS, MD RAID, LVM, SMART** (P2, XL).
  Шифрование дисков, программный RAID, тома и мониторинг здоровья дисков.
  Каждый пункт — отдельный проект, но вместе они превращают хранилище из демо
  в пригодное для реальных данных.

---

## 4. Сеть

- [ ] **virtio-net** (P1, M).
  Сеть работает через e1000 или USB-RNDIS (`src/net/README.md`), virtio-net нет.
  В QEMU это обычно быстрее и стабильнее e1000; драйвер можно сделать на уже
  имеющейся virtio-обвязке (`virtio/hal.rs`).

- [ ] **IRQ/MSI-X для сетевых карт** (P1, M).
  e1000 опрашивается, обработчика прерываний нет. Вместе с MSI-X это снизит
  latency и нагрузку на `net_thread`.

- [ ] **Довести IPv6: TX-фрагментация, ICMP-ошибки, DHCPv6, privacy addresses** (P1, M).
  IPv6 уже есть (NDP/RA/SLAAC), но TX не фрагментируется, а UDP-демультиплексор
  молча роняет при переполнении; ICMP port-unreachable не отправляется
  (`src/net/README.md`).

- [ ] **TCP CUBIC/BBR и расширенные опции** (P1, M).
  Сейчас Reno с SACK и window scaling. CUBIC — дефолт Linux; BBR полезен на
  потерях. Плюс TCP keepalive, PMTUD, `SO_REUSEPORT`.

- [ ] **AF_PACKET и полноценные raw-сокеты** (P1, M).
  Raw-гейт есть, но `AF_PACKET`-диспетчера нет; это нужно для `tcpdump`, DHCP-клиентов
  и сетевых тестов.

- [ ] **Firewall/NAT/conntrack (nftables-подобный минимальный)** (P2, XL).
  Сейчас фильтрации нет вообще. Минимум: цепочки input/output/forward,
  conntrack, NAT masquerade, match по портам/адресам.

- [ ] **Сетевые namespace'ы** (P2, XL).
  Один глобальный `NET: Spinlock<Option<Stack>>`. Для контейнеров нужен per-netns
  стек, таблицы сокетов и маршруты (зависит от namespaces из раздела 6).

- [ ] **Zero-copy, checksum offload, TSO/GSO** (P2, L).
  Сейчас данные копируются через буферы стека. Это производительность на больших
  потоках, после page cache и MSI-X.

- [ ] **WiFi и PPP/мобильный модем** (P2, XL).
  Большие самостоятельные подсистемы; без них на реальном ноутбуке нет беспроводной
  сети. Отдельно от них можно добавить поддержку Wi-Fi-чипов через firmware-протокол.

- [ ] **TLS: отзыв сертификатов (CRL/OCSP) и обновление trust anchors** (P1, M).
  `docs/HARDENING.md` называет это оставшимся пробелом: цепочка, SAN, срок действия
  и `CertificateVerify` проверяются fail-closed, но отзыв не проверяется, а
  доверие ограничено четырьмя запиненными корнями.

- [ ] **`adjtimex`/`clock_adjtime` и дисциплина часов** (P1, M).
  Без них NTP-клиент не сможет подстраивать частоту; сейчас есть только
  `clock_settime` поверх RTC/тиков.

---

## 5. Драйверы, железо, графика, звук, питание

- [ ] **PCIe ECAM (MCFG) и нормальный PCI-слой** (P1, M).
  Конфигурационное пространство читается только legacy-портами
  (`src/drivers/pci/mod.rs`); ECAM нужен для современных машин и large BAR.

- [ ] **MSI/MSI-X** (P1, M).
  В коде нет ни `msi`, ни `msi-x`: все IRQ идут через I/O APIC, а драйверы
  опрашиваются. Это блокер для производительности NVMe/xHCI/сети.

- [ ] **IOMMU (VT-d/AMD-Vi)** (P2, XL).
  DMA-изоляции нет. Без IOMMU устройство с шины может писать в любую физическую
  память; для безопасности и виртуализации это важный слой.

- [ ] **PCIe: AER, hotplug, SR-IOV** (P2, L).
  После ECAM/MSI: обработка ошибок, горячее подключение, виртуальные функции.

- [ ] **xHCI: внешние хабы, изохронные передачи, классы audio/video, power management** (P1/P2, M/L).
  `AGENTS.md`: реализованы только корневые порты, нет изохронных передач,
  RNDIS не разбирает hot-unplug и interrupt-IN. Хабы и isoc-передачи нужны
  для большинства реальных устройств.

- [ ] **Audio-подсистема: HDA/virtio-snd, микшер, устройство вывода** (P2, L).
  Звука нет вообще (`audio`/`hda` не встречаются в `src/`). Нужны драйвер
  контроллера, mixer, PCM-буферы, `read`/`write` API или ALSA-подобный интерфейс.

- [ ] **DRM/KMS-минимум и virtio-gpu** (P2, L).
  Графика сейчас только framebuffer (+ offscreen-сессии). KMS даст нормальное
  управление режимами, double buffering и ускорение; virtio-gpu легко проверить
  в QEMU.

- [ ] **Double buffering, vsync, аппаратный курсор** (P1, M).
  Курсор программный, scanout рисуется напрямую. Это простые улучшения без
  полноценного DRM.

- [ ] **HID: touchscreen, планшеты, геймпады, датчики** (P1, M).
  Парсер HID уже есть, но поддержаны в основном клавиатура/мышь. Нужны
  multitouch, абсолютные оси, force feedback (хотя бы события).

- [ ] **ACPI: S3 suspend/resume, батарея, термозоны, вентиляторы, cpufreq, idle** (P2, L).
  Сейчас из ACPI только MADT; нет ни сна, ни батареи, ни управления частотой.
  Для ноутбука это обязательный слой.

- [ ] **UEFI runtime services: переменные, `ResetSystem`, capsule update** (P1, M).
  После `ExitBootServices` runtime-сервисы не используются; переменные нужны
  загрузчику и обновлению прошивки.

- [ ] **Hardware watchdog, hwmon/EDAC и SMART-сенсоры** (P2, M).
  Сейчас есть программный watchdog зависших сисколлов, но нет аппаратного,
  мониторинга температур/напряжений и памяти с коррекцией ошибок.

- [ ] **TSC/HPET как clocksource и RTC alarm** (P1, M).
  Время считается по LAPIC-тикам, TSC калибруется только для xHCI. Нужны
  стабильный clocksource, калибровка и будильник RTC.

---

## 6. Безопасность и изоляция

- [ ] **Capabilities** (P1, M).
  Сейчас root — это всё сразу. Разложить на `CAP_DAC_OVERRIDE`,
  `CAP_DAC_READ_SEARCH`, `CAP_SETUID/GID`, `CAP_CHOWN/FOWNER`,
  `CAP_SYS_TTY_CONFIG` и т.д.; `wheel` станет группой администраторов,
  но не заменой проверок (`docs/security/groups.md`).

- [ ] **seccomp-bpf** (P1, L).
  Позволит демонам и пакетному менеджеру ограничить набор сисколлов.
  Нужны BPF-фильтры, наследование через fork/exec и `NO_NEW_PRIVS`.

- [ ] **Namespaces: user/mount/pid/net/uts/ipc** (P2, XL).
  Сейчас в `abi.rs` нет `unshare`/`setns`, а `clone` не поддерживает `CLONE_NEW*`.
  Это база для контейнеров и для безопасного запуска пакетов.

- [ ] **cgroups v2 (хотя бы memory/pids/cpu)** (P2, XL).
  Без групп нет лимитов на память/процессы и нет единого механизма изоляции.

- [ ] **LSM-хуки и audit trail** (P2, L).
  Точки принуждения сейчас размазаны по syscall-слою. Нужны хуки
  (inode/file/cred/task) и журнал смены идентичности/попыток входа.

- [ ] **Аутентифицированная загрузка: Secure Boot + подпись ядра + TPM measured boot** (P2, L).
  `SECURITY.md` прямо говорит, что аутентифицированной загрузки нет. Для
  доверия к ядру на реальной машине это ключевой слой.

- [ ] **Kernel CSPRNG (ChaCha20 DRBG) с reseed из RDSEED/RDRAND** (P1, M).
  Сейчас `security::entropy` отдаёт слова напрямую, а `AT_RANDOM` в деградации
  опирается на тайминговый seed. DRBG с per-CPU состоянием, reseed и
  key erasure даст нормальную криптографическую границу.

- [ ] **Hardened allocator: guard pages, quarantine, canaries, KASAN/KFENCE** (P1, M/L).
  Куча фиксирована, UAF/double-free уже находили аудитом. KASAN в QEMU-сборке
  и KFENCE в release-подобной дадут ловить эти классы автоматически.

- [ ] **Доделать setuid-модель: `MS_NOSUID`, `ptrace`/`dumpable`, сброс групп, `wheel`-гейт, аудит** (P1, M).
  Перечислено в `docs/security/groups.md` §7. Сейчас setuid-переход решает
  только inode-бит, а `prctl(PR_SET_DUMPABLE)` и `no_new_privs` вообще отсутствуют.

- [ ] **Login/PAM/getty и per-user сессии** (P1, M).
  Есть `su`/`login` с паролем и `/etc/shadow`, но вход только из уже запущенной
  консольной сессии. Нужны getty-эквивалент, `login.defs`, блокировка после
  N попыток, сроки паролей, PAM-подобный минимум.

- [ ] **ACL/fsuid и наследование прав через VFS** (P2, M).
  После xattr-сисколлов: POSIX ACL, `fsuid`, `umask` при создании, проверка прав
  на симлинки и `O_PATH`.

- [ ] **Изоляция пакетного менеджера и привилегированных демонов** (P2, M).
  `ppkg` ставит пакеты как root; после capabilities/seccomp стоит вынести установку
  в отдельный процесс с минимальными правами и проверяемым манифестом.

---

## 7. Linux-совместимость (расширение syscall-набора)

Актуальный набор номеров — `abi::SUPPORTED_SYSCALLS`. Ниже — семейства,
которые ещё нужны реальным бинарям.

- [x] **`fork`** (P1, S).
  Прямой syscall 57 использует COW-путь `clone`; проверены оба возврата,
  исходный стек ребёнка, `wait4` и изоляция записи в стек/данные.

- [ ] **`vfork`** (P1, S).
  Отдельного syscall 58 пока нет: нужны общее адресное пространство и ожидание
  родителем `exec`/exit ребёнка; подмена обычным `fork` не даёт этот контракт.

- [ ] **xattr-семейство: `setxattr`, `lsetxattr`, `fsetxattr`, `getxattr`, `listxattr`, `removexattr`** (P1, M).
  Вместе с хранением xattr в ФС (раздел 3).

- [ ] **inotify/fanotify** (P1, M).
  Вместе с файловыми уведомлениями из раздела 3; отдельно нужны ABI-структуры,
  очереди событий и интеграция с epoll.

- [ ] **POSIX timers: `timer_create`, `timer_settime`, `timer_gettime`, `timer_delete`** (P1, M).
  `timerfd` есть, классических таймеров с сигналом нет.

- [ ] **`process_vm_readv/writev`, `ptrace`, `kcmp`** (P2, L).
  Отладчики и профилировщики пока не смогут работать; `ptrace` заодно нужен
  для модели `dumpable`.

- [ ] **`seccomp`, `bpf`, `perf_event_open`, `userfaultfd`, `memfd_secret`, `landlock`** (P2, L/XL).
  Современные песочницы и трейсеры; делать после базовых capabilities/namespaces.

- [ ] **`unshare`, `setns`, mount API (`fsopen`, `open_tree`, `move_mount`)** (P2, XL).
  Вместе с namespaces.

- [ ] **`openat2`, `clone3`, `futex_waitv`, `sendmmsg/recvmmsg`, `signalfd`-мелочи** (P1, M).
  `openat2` и `clone3` уже становятся дефолтом в новых libc.

- [ ] **`splice`, `tee`, `vmsplice`** (P1, M).
  Для копирования между pipe и файлом без двойного буфера; особенно полезно с page cache.

- [ ] **`swapon`/`swapoff`, `reboot`, `kexec`, `quotactl`** (P2, M).
  По мере появления соответствующих подсистем.

- [ ] **`adjtimex`, `clock_adjtime`, `sched_setattr`, `ioprio_set/get`, `sched_getattr`** (P1, M).
  Для NTP, RT-планировщика и управления I/O-приоритетами.

- [ ] **`/sys` и `cgroupfs` как монтируемые ФС** (P2, L).
  Без них `systemd`-подобные компоненты и udev-правила не заведутся; но это
  зависит от namespaces/cgroups.

- [ ] **Полный `termios` и PTY (`/dev/ptmx`, `/dev/pts/*`)** (P1, M).
  Сейчас действуют только `ICANON`/`ECHO`/`ISIG`/`TOSTOP`, а управляющий
  терминал один на сессию (`AGENTS.md`, `docs/terminal-session.md` §6).
  PTY нужен `ssh`, `script`, `tmux`, тестовым обвязкам.

- [ ] **32-битный ia32-ABI** (P2, XL).
  Только если появится спрос: сейчас все ELF 64-битные.

---

## 8. Наблюдаемость, отладка, тесты

- [ ] **Трассировка: ring buffer, tracepoints, ftrace-подобный интерфейс** (P2, L).
  Сейчас есть только стектрейсы и `logfile`. Для отладки SMP и драйверов нужны
  события планировщика, блокировок, syscall'ов, IRQ и просмотр через `/sys`/сырой интерфейс.

- [ ] **`perf_event_open`-минимум и сэмплирование профилей** (P2, L).
  После трассировки; нужно для поиска горячих мест ядра.

- [ ] **Crash dump/pstore и kexec** (P2, L).
  Паника сейчас печатает стектрейс в serial/framebuffer и останавливает машину;
  сохранение дампа в диск/RAM позволит разбирать постфактум.

- [ ] **KASAN/KFENCE/lockdep/coverage в QEMU-сборках** (P1, M).
  Отдельные конфигурации сборки, не влияющие на release; CI прогоняет selftest
  и набор e2e под ними.

- [ ] **Fuzzing: `cargo-fuzz` для чистых модулей и syscall-фаззер в QEMU** (P1, M).
  Чистые модули (`abi`, `validate`, `wire`, ext2-парсеры, tar, USB-дескрипторы)
  уже host-testable; фаззер даст крафтеные входы для парсеров.

- [ ] **Матрица QEMU: `-smp 2`, 512M/1G/4G, `-cpu qemu64`/`max`, virtio/e1000/USB** (P1, M).
  Сейчас `run.sh` фиксирует 1 CPU и 1 GiB; SMP, мало памяти и разные CPU-модели
  нужно гонять в CI, иначе они сломаются молча.

- [x] **E2E для USB mass storage — read-only база** (P1, M).
  Автоматический `tools/e2e.py usb-storage` использует generated FAT32-образ:
  ring-3 проба проверяет `/dev/uevent`, mount с `MS_RDONLY`, чтение, statfs,
  `EROFS` и umount. Есть чистые mount/block/exFAT/FAT32/ISO9660 host-тесты.
  E2E записи, физического ISO-привода, 4K/LBA64/LUN>0/UAS/хабов и реальных
  устройств остаются вне этапа; сценарии exFAT/ISO9660 в QEMU ещё открыты.

- [ ] **Стресс-тесты: fork/exec-циклы, OOM, ext2-recovery, lossy TCP, SMP-нагрузка** (P1, L).
  Регрессии чаще всего ловятся не одним тестом, а длинной нагрузкой.

- [ ] **Реальное железо в CI или регулярный полевой прогон** (P2, L).
  Многие пункты (`xhci`, NVMe, USB-RNDIS, SATA, аудио) проверены только в QEMU;
  нужен стенд с реальной машиной и отчётом логов.

---

## 9. Предлагаемая последовательность

1. **Дешёвые дыры ABI и платформы:** link/symlink/mknod, prctl, utimensat,
   waitid/close_range/pidfd, mlock/mincore, `/proc/<pid>/task`, ACPI poweroff,
   user ASLR, микрокод, init_on_alloc.
2. **Драйверная опора:** PCIe ECAM + MSI/MSI-X, virtio-net, xHCI-хабы,
   NVMe-очереди. Read-only база FAT32/exFAT/ISO9660, USB mount с `MS_RDONLY`/
   `EROFS` и ring-3 FAT32 E2E выполнены; запись и app UX остаются отложены.
3. **Память и ФС:** page cache + file-backed `MAP_SHARED`, растущая куча/slab,
   sleepable-локи, ext4 read-only, tmpfs, xattr.
4. **SMP и планировщик:** per-CPU, подъём AP, классы и приоритеты, реальный
   affinity, PI-futex.
5. **Изоляция и hardening:** capabilities, seccomp, namespaces/cgroups,
   KASLR/KPTI/SMAP, CSPRNG, KASAN/KFENCE.
6. **Большие горизонты:** swap/reclaim, IOMMU, DRM/KMS, аудио, WiFi,
   управление питанием, authenticated boot.
