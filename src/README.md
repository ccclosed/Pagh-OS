# `src/` — карта кодовой базы ядра pagh

Ядро — `#![no_std]`-крейт `pagh` (crate-type `staticlib`), target `x86_64-unknown-none`,
boot через Limine. Корень крейта — `lib.rs`, вся init-последовательность — в `boot.rs`.
Документация по подсистемам — в `README.md` внутри каждой папки.

## Папки

| Папка | Назначение | Документация |
|---|---|---|
| `arch/` | CPU-слой: GDT/IDT/TSS/IST, APIC/ACPI, syscall-вход, Linux compat layer | [arch/README.md](arch/README.md) |
| `debug/` | Stack trace без heap (panic/фолт-контексты) | [debug/README.md](debug/README.md) |
| `drivers/` | Все устройства: PCI, e1000, virtio-blk, NVMe, PS/2, framebuffer, VT, курсор, serial, управляющий терминал (foreground process group) | [drivers/README.md](drivers/README.md) |
| `fs/` | ext2 + WAL-журнал | [fs/README.md](fs/README.md) |
| `memory/` | PMM (битмап + COW), VMM (4-уровневый paging), куча, layout | [memory/README.md](memory/README.md) |
| `net/` | Собственный TCP/IP-стек; HTTP/TLS и DNS reference-реализации закрыты фичей | [net/README.md](net/README.md) |
| `pkg/` | Общие исходники парсеров/верификации для userspace; kernel reference закрыт фичей | [pkg/README.md](pkg/README.md) |
| `security/` | Аппаратная энтропия (fail-closed) | [security/README.md](security/README.md) |
| `shell/` | Интерактивный shell, `nano+`, `settings`, запуск установленных Linux-программ по PATH | [shell/README.md](shell/README.md) |
| `sync/` | Спинлок с маскированием IF | [sync/README.md](sync/README.md) |
| `task/` | Планировщик RR, процессы, fd-таблица, Linux compat-состояние | [task/README.md](task/README.md) |
| `vfs/` | VFS-трейт, ramfs, синтетический `/proc`, ELF-загрузчик | [vfs/README.md](vfs/README.md) |

## Верхнеуровневые файлы

### `lib.rs` — корень крейта
- Атрибуты: `no_std`, `no_main`, фичи (`abi_x86_interrupt`, `allocator_api`,
  `custom_test_frameworks`, `sync_unsafe_cell`); `#![test_runner]` — пустой стаб,
  реальный харнесс — `test::run_all()` из shell.
- Дерево модулей: `arch, boot, boot_menu, debug, drivers, fs, log, logfile, memory, net, pkg,
  provision, security, shell, sync, task, test, vfs`; `selftest_lx` — под feature-гейтами
  (`lx_selftest`/`lx_livetest`/`lx_bigindex`/`lx_tlsbig`).
- Limine-запросы в секции `.requests`: `BASE_REVISION` (rev 2), `HHDM_REQUEST`,
  `MEMMAP_REQUEST`, `KERNEL_ADDR_REQUEST`, `FRAMEBUFFER_REQUEST`, `RSDP_REQUEST`,
  `MODULES_REQUEST` (диск-образ с загрузочного носителя, см. `drivers::memdisk`).
- Глобалы: `HHDM_OFFSET`, `KERNEL_BASE`, `KERNEL_SIZE` (заполняет `boot::start`).
- `_start() -> !` → `boot::start()`.
- `#[panic_handler]`: cli → `[PANIC] file:line — msg` → `debug::unwind::stack_trace()` → halt.

### `boot.rs` — оркестратор загрузки
Инициализация по фазам, каждая — приватная fn, ошибка → `fatal(step)` (error + halt).
Точный порядок:
1. `enable_sse()` — первым (Limine отдаёт управление с CR4.OSFXSR=0, а прологи
   `x86-interrupt` эмитят `movaps` — иначе `#UD`-хендлер рекурсирует в triple fault).
2. `serial::init` (COM1); `pat::init` — `IA32_PAT` entry 4/5 = WC, чтобы
   `/dev/fb0` можно было отобразить write-combined (до первого fb0 mmap;
   без PAT — fallback `NO_CACHE|WRITE_THROUGH` и лог `fb0: PAT missing, uncached`).
3. Проверка Limine base revision; чтение HHDM/KERNEL_ADDR ответов.
4. `gdt::init` + `idt::init`.
5. `syscall::init` (после GDT — STAR читает селекторы).
6. `pmm::init` → `vmm::init` → `heap::init`.
7. `apic::init` + роутинг IRQ1/IRQ12 (клавиатура/мышь).
8. `drivers::init` (PS/2 + framebuffer).
9. virtio: `pci::enumerate()` → `virtio::blk::init_blk` (после кучи — enumerate аллоцирует Vec).
10. `scheduler::init`, `init_usb` (xHCI-контроллер, если он есть в PCI; провал не
    фатален — остаётся PS/2-путь), `vfs::init` (монтирует `/dev`, ramfs `/tmp` и
    синтетический `/proc` — issue #11; содержимое `/proc` рендерится лениво, поэтому
    порядок boot-фаз не меняется, но к этому моменту уже готовы PMM, heap и тик-клок).
11. `init_ramdisk`: первый Limine-модуль с именем `*.img` регистрируется как RAM-диск
    `ram0` (`drivers::memdisk`) — на машине без поддерживаемого диска система едет на
    загрузочном носителе.
12. `init_fs`: attach NVMe → разбор GPT/MBR (`drivers::partition`, каждый раздел — своё
    устройство `nvme0p1`/`virtio-blk0p1`) → `boot_menu::run()`: список разделов и
    RAM-диска с тем, что каждый держит (`pagh volume` по WAL-маркеру, `empty`,
    `FOREIGN fs`, `unknown data`). `Enter` монтирует, `F` форматирует **только после
    ввода имени устройства**, таймаут 20 с уходит в недеструктивный выбор. Меню — вопрос
    «один раз на машину»: рисуется, только пока не записан ВЫБОР монтирования
    (`fs::mount_choice`, сырой сектор 1 тома), а после успешного монтирования маркер
    пишется последним и следующие загрузки рисуют «boot disk menu skipped». Наличие
    готового pagh-тома меню НЕ скипает: образ из `tools/mkimage.py` приезжает с уже
    провижненным томом, и скип по тому навсегда скрывал вопрос от того, кто его не видел.
    Без выбора: свой том (WAL-маркер) → RAM-диск с носителя → virtio-blk0 → NVMe.
    Раздел форматируется исключительно по явной команде человека из меню;
    автоматически форматируется лишь RAM-диск (scratch). `fs::format_policy` осталась
    политикой для `disk setup` и для этого автоматического пути; ext3/ext4 отсекаются по
    feature-словам, чужой ext2 — по отсутствию WAL. Затем
    `vfs::mount_at_named("/mnt", root, "ext2")`; `fs_boot_demo()`; `provision::seed()`.
13. `net::init()` + echo-сервисы на порту 7 (UDP и TCP).
`kernel_main`: спавн `shell_thread` (PID 1), `drivers::inputd::inputd_thread` (диспетчер
физического ввода), `net::net_thread` (`netd`), `drivers::xhci::usb_thread` и
`logfile::flush_thread`; feature-гейтнутые selftest-хуки; `enable_interrupts()`; main-поток —
`halt_loop()`. `shell_thread` после стабилизации запускает shell (никаких вопросов на
консоли: юзерленд ставится из shell через `ppkg`).

Грабли: `create_user_process` обязан идти с выключенными прерываниями (тик, увидев чужой CR3,
ломает планирование); отсутствие диска/NIC — warn, не fatal; ext2-маунт до включения прерываний;
`activate_task` пишет `FS.base` при **каждом** переключении (значение compat-состояния или 0 —
иначе задача без compat-состояния наследует чужой `%fs`, см. `task/README.md`).
`linux_dispatch(regs, reentry_allowed)` размаскирует IF только при ненулевом втором аргументе:
оба входных стаба передают 1 (настоящий syscall на планируемой задаче), а boot-selftest —
0, потому что загрузочный поток ещё не планируемая задача и размаскировка там паркует его
навсегда на первом же тике.

### `boot_menu.rs` — меню выбора диска на загрузке
Единственное место, где раздел может быть отформатирован. Рисует список устройств прямо в
фреймбуфер (до существования shell и до готовности ФС), у каждой строки — что она держит:
`pagh volume (ext2+wal)` (в томе есть WAL-суперблок pagh), `empty`, `FOREIGN fs
(ext2/ext4)`, `unknown data`; RAM-диск с носителя помечен `[RAM]`. `Enter` монтирует
только заведомо монтируемое — на пустом разделе ответ объясняет, что нужен `F`, на чужой
ФС предупреждает; `F` открывает ввод имени устройства, и формат происходит лишь при
точном совпадении; `Esc`/`S` — пропустить; 20 с без клавиш — недеструктивный дефолт.
Ввод: `xhci::poll()` (USB HID) опрашивается напрямую, затем PS/2-порт и `ps2_kbd::take_scancode`
— меню бежит в `init_fs`, когда прерывания ещё выключены, поэтому оба драйвера
опрашиваются синхронно, и это же делает меню рабочим на машине без PS/2.
Между `framebuffer::is_initialized()` и пустым списком устройств меню не показывается
вовсе, так что неинтерактивная загрузка не блокируется. Скипает меню ровно одно —
ЗАПИСАННЫЙ ВЫБОР (`boot_menu::record_choice` пишет `fs::mount_choice` в сектор 1 тома
после монтирования и посева, `boot::init_fs`). «Том уже есть» вопросом не является:
провижненный диск без маркера (любой образ `mkimage`, любой диск с прошлой версии) меню
ОДИН раз покажет, а дальше молча монтирует свой том — то, что просил оператор («показывать
один раз, а не 4334»), вместо прежних двух крайностей: вопрос на каждой загрузке и вопрос,
не показанный ни разу. Порча/чужой сектор читается как «выбора нет» (меню спросит снова),
поэтому пропустить вопрос случайно нельзя. Если при наличии своего тома нужно
занять/смонтировать другой диск, это делается из shell (`disk mount` / `disk setup`).
Ограничение названо: образ, приехавший модулем Limine (`ram0`), распаковывается в память
заново, и записанный в него маркер до следующей загрузки не доживает.

### `log.rs`, `logfile.rs` (зеркало лога в файл на диске) — логгирование
Leveled-фасад: `error!/warn!/info!/debug!/trace!` + runtime-фильтр (`ACTIVE_LEVEL`, дефолт Info).
Проверка уровня до форматирования; запись потоковая в sinks, без heap-String.
Sinks: serial всегда, framebuffer условно. Гейты fb-зеркала: `FB_MIRROR_PAUSED`
(фоновые задачи глушат fb-чат) и `FB_WARN_MIRROR` (дефолт false — warn/info на fb заглушены,
тумблер `warn on|off` в shell; чтобы не ломать TUI). `[ERROR]` зеркалится всегда.

### `provision.rs` — первичный userland
- `seed()` — идемпотентный посев ФС первого бута (guard `/mnt/etc/pagh-release`):
  `etc/`, `home/user/`, `usr/share/pagh/`; `resolv.conf` (10.0.2.3),
  `hosts`, `motd`, README, LICENSE-NOTICE. `write_once` — не перезаписывает,
  а сам маркер `pagh-release` пишется последним: оборванный посев доделывается на
  следующей загрузке, а не считается завершённым. `seed_identity()` пишет
  канонический `/etc/os-release` (`NAME="Pagh-OS"`, `ID=pagh`, версия),
  досоздаёт его на диске, провижиненном старым ядром, и обновляет `VERSION` после
  смены версии (чужую идентичность не перезаписывает); форматтеры и UTS-константы —
  `os_identity.rs`, модель — `docs/os-identity.md`.
- `seed_ppkg()` копирует отдельный Limine-модуль `/ppkg` в `/mnt/usr/bin/ppkg`
  при отсутствии файла; проверяет ELF64/x86-64 перед записью. Уже установленный
  бинарник сохраняется. Архивы пакетов при этом не разбираются.
- `record_mount_choice()` — человекочитаемое зеркало выбора монтирования
  (`/mnt/etc/pagh-mount-choice`, `write_once`). Boot-решение принимает не этот файл, а
  сырой `fs::mount_choice` в секторе 1 тома: `/mnt` до монтирования прочитать нельзя.
  Зависит только от `vfs` (`VfsNode`/`VfsError`): никакого apt/python в этой функции уже
  нет — юзерленд ставится из shell по явной команде (`ppkg update` + `ppkg install python3`).

### `selftest_lx.rs` — Linux-совместимость selftests (feature-gated)
Компилируется только под `lx_selftest`/`lx_livetest`/`lx_bigindex`/`lx_tlsbig`.
- `run()` — 22 проверки до включения прерываний: end-to-end запуск hand-assembled Linux ELF
  (write + exit_group), изоляция exit, ENOENT, arch_prctl/uname/tid, сохранность регистров
  через `linux_dispatch` (прямой вызов с `reentry_allowed = 0` — см. «Грабли» ниже),
  OOM-rollback brk/mmap, fetch без сети, ext2 install roundtrip,
  getcwd/chdir/dup/gettimeofday/getdents.
- `run_post_net_checks()` — apt E2E через локальное мини-зеркало (`tools/mini_repo.py`) +
  HTTPS smoke (реальный TLS 1.3 GET на deb.debian.org).
- `run_live_update_check()` (`lx_livetest`) — полный live `ppkg update` **по HTTPS** (TLS 1.3;
  зеркало из `apt::DEFAULT_MIRROR_HOST/BASE`; на cleartext-конфиге харнесс не стартует и
  печатает FAIL, так что «случайный PASS по HTTP» невозможен), assert count ≥ 50 000.
  Стойки на больших стримах нет — issue #19 опровергнут байт-трейсом (13 332 733 B одним
  fetch'ем), см. `docs/issue-19-tls-large-stream.md`.
- `run_tls_big_check()` (`lx_tlsbig`) — регресс-пин #19: один много-МБ HTTPS GET того же
  `Packages.gz` ДО фаз decompress/parse (порог 4 MiB), печатает
  `LXSELFTEST tls_big PASS (TLS 1.3; N bytes decrypted end to end)`.
- `run_bigindex_check()` (`lx_bigindex`) — репро parse-краша #14; вариант in-RAM
  (`lx_bigindex_inram`) отделяет parse/heap от net/scheduler.
Все проверки печатают `LXSELFTEST <name> PASS/FAIL` и возвращаются — паника в проверке
убила бы харнесс (`panic = "abort"`). Хелпер `with_synth_compat` ставит временный
`CompatState`; scratch-страница на `0x0000_4000_0000_0000` для user-указателей.

### `test.rs` — in-QEMU kernel self-test suite (список рутин — `all_tests()`)
- Реестр, счётчики и общие макросы находятся в `test.rs`, реализации — в
  [`test/`](test/README.md). Порядок `all_tests()` определяет порядок запуска.
- `assert_kernel!`/`assert_eq_kernel!` печатают `FAIL: file:line: msg` и продолжают (не аборт).
- `all_tests() -> Vec<(&'static str, fn())>`; `run_all()` — вызывается вручную командой
  `selftest` в shell, не на буте. Все рутины неразрушающие (восстанавливают PMM, кучу, IF, VFS).
- `mock_block` — RAM-блокдевайс с crash-инъекцией (`set_crash_after(n)` — тишие дропы записей
  после N, симуляция потери питания для тестов журнала).
- Покрытие: PMM (P1/P2/P15), VMM (P3/P4), heap (P5), spinlock (P6), планировщик + 21-словный
  фрейм (P7), ELF reject-матрица + фаззинг (P8), log-монотонность (P9), journal
  replay/atomicity/idempotence/corruption (P10–P13), virtio-blk roundtrip (P14/P16),
  net RX-ring модель (P17), ext2 (P18–P20), shell-инварианты (P21–P29).
- Детерминизм: приватный XorShift64 с фиксированными сидами; near-OOM — skip, не fail.
- Scratch-маппинги сигналов/tty/netdata/VMM/COW и ELF rollback исполняются в приватном user PML4
  (`with_scratch_user_space`): снятие листа через `unmap` не освобождает PT/PD/PDPT,
  поэтому после возврата исходного CR3 helper освобождает всё приватное дерево.
  Общую верхнюю половину ядра он не трогает; новые kernel-потоки не наследуют scratch
  CR3. `selftest 2` должен вернуть все кадры в каждом проходе, не только во втором.

## Зависимости крейта (кратко)

`limine 0.6`, `spin 0.9`, `x86_64 0.15`,
`lazy_static (spin_no_std)`, `bitflags`, `uart_16550`, `volatile`,
`good_memory_allocator 0.1` (заменил `linked_list_allocator` — тот деградировал до ~O(n²)
под churn парсера apt-индекса), `virtio-drivers 0.11`, `miniz_oxide =0.8.9`, `ruzstd =0.8.3`,
`xz4rust =0.2.1`, `embedded-tls =0.19.0` (только транспорт/крипто: сертификаты проверяет
собственный верификатор `net::tls` → `tls_auth`/`tls_chain`/`ca_bundle`, см. SECURITY),
`embedded-io(-async)`,
`rand_core`, `acpi 5.0`. Профили: `panic = "abort"`, release: `lto = true, opt-level = "z"`.

Feature-флаги: `default = ["network_packages"]` разрешает shell запускать userspace `ppkg`.
`kernel_pkg_reference` включает старый kernel-конвейер только для явных регрессионных
харнессов и делает крипто-/compression-зависимости ядра optional. Обычный kernel
не компилирует `pkg`, HTTP/TLS и X.509. Остальные фичи:
`lx_selftest`, `lx_livetest`, `lx_bigindex`, `lx_bigindex_inram`, `insecure_network_demo`
(историческое имя низкоуровневого гейта, который включает `network_packages`; сам HTTPS-транспорт
аутентифицирует зеркало fail-closed).
