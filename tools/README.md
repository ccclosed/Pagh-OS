# `tools/` — хост-тулинг: сборка, тесты, E2E

Кроссплатформенный билд-драйвер, хост-тесты, CI-гейты и E2E-харнессы.

## Файлы

| Файл | Роль |
|---|---|
| `build.py` | Кроссплатформенный build/link/stage/run драйвер (бэкенд Makefile) |
| `limine.py` | Версионно-независимый локатор/установщик `BOOTX64.EFI`: ищет любой локальный `limine*/` (или `LIMINE_EFI`/`LIMINE_DIR`), иначе качает последний бинарный релиз Limine (`limine-binary.zip`) в `limine/`; путь на stdout, прогресс на stderr |
| `host_tests.py` | Определяет host triple, запускает общие property-тесты и userspace-тесты PNG/HTTP/TLS/ppkg, затем отдельные процессы production/test-ppkg против подписанного mini-repo |
| `build-ppkg.py` | Собирает static musl ELF через rust-lld, проверяет x86-64 и отсутствие `PT_INTERP`; `--test-repo` пишет отдельный `ppkg-test` |
| `test_ppkg_userspace.py` | Separate-process update/list/show/install и негативные проверки подписанного mini-repo; `--production-binary` доказывает отказ обычного бинарника от тестового ключа |
| `../tests/test_ppkg_harness.py` | Регрессионные serial-транскрипты ожидания команды `ppkg-userspace`: только новое приглашение после Enter завершает команду, начальное приглашение и эхо ввода игнорируются; входит в host-гейт |
| `../tests/test_rustc_harness.py` | Host-гейт: проверка уникального вывода hello, порядка этапов сборки и разных BOOTID при повторной загрузке одинакового ELF |
| `toolchain.sh` | Guard для `build.sh`/`run.sh`: отказывается собирать ненайтовым (stable/дистрибутивным) `cargo` — тот падает с `-Zjson-target-spec` и не называет настоящую причину. `tools/build.py` его не требует |
| `check_agents_md.py` | Гейт утверждений `AGENTS.md` против дерева (шесть гейтов, канонические entry points, версия/теги, release-notes) в обе стороны; `--probe` ломает каждый класс утверждений в scratch-копии и требует находку на каждую поломку; `--quiet` — только вердикт |
| `e2e.py` | Кроссплатформенный (Linux/CI, без pwsh) in-guest E2E-драйвер: режимы `ppkg-userspace`, `selftest`, `local-mirror`, `live-update`, `bigindex`, `shell`, `pagh-sh`, `coreutils`, `opencode`, `rustc`, `tcp-shot`, `smoke`, `usb`, `usb-storage`, `rndis`, `scroll`, `desktop`, `termux`, `termwindow`, `groups`, `netperms`; общие флаги `--features`/`--debug`/`--cpu`/`--disk`/`--nvme`/`--timeout`/`--settle`/`--expect`/`--keep-artifacts` |
| `check_safety.py` | CI-гейт unsafe-политики: сканирует `src/security/`, `src/arch/x86_64/linux/mod.rs`, `src/memory/vmm.rs`, `src/net/tls.rs`, `src/pkg/apt.rs` — каждый `unsafe {` обязан иметь `SAFETY:`-коммент в предыдущих 6 строках, иначе exit 1 |
| `worktrees.py` | Гигиена worktree по правилу AGENTS.md «после мержа PR ветку удаляют»: таблица всех worktree (state `merged`/`unique`/`dirty`/`detached`, ahead/unique по `git cherry`, число грязных путей), `--prune` (dry-run без `--yes`; не трогает грязные/уникальные/detached и «активные» — тронутые меньше `--min-idle-minutes`, по умолчанию 30), `--self-test` собирает временный репозиторий и проверяет классификатор и правила prune на нём) |
| `gen_ca_bundle.py` | Генератор trust-anchor бандла TLS-верификатора: скачивает curl/Mozilla CA extract, выбирает корни по subject CN (ISRG Root X1/X2, GTS R1/R4), пишет детерминированный `src/net/ca_bundle.rs` (DER-массивы + метки); сгенерированный файл коммитится, перегенерация — только осознанно |
| `fetch_p44_fixtures.py` | Генератор фикстур host-свойства P44: скачивает реальные ISRG Root X1 и лист `deb.debian.org`, пишет `host-tests/src/properties/p44_fixture_{root,leaf}.rs` (закоммичены; перегенерация — осознанно) |
| `gen_debian_keyring.py` | Генератор пиннутого Debian-keyring'а OpenPGP-верификатора (issue #32): качает зафиксированный по sha256 `debian-archive-keyring_*.deb` (или берёт `--deb FILE`), выбирает ключи **по v4-фингерпринту**, сверяет UID/алгоритм/размер/создание/истечение/подключи, пишет детерминированный `src/pkg/openpgp_keys.rs` (блоки байт + таблица пинов); `--check` — diff без записи, `--print-keyring` — тот же набор как бинарный keyring для `gpg --list-packets`. Перегенерация — только осознанно |
| `gen_openpgp_fixtures.py` | Генератор OpenPGP-фикстур для host-свойств P51–P53: настоящие подписи GnuPG 2.4 (`--faked-system-time`, Ed25519 + RSA-2048 c signing-подключом, просроченный и непроверенный ключи), пишет `host-tests/src/properties/openpgp_fixtures.rs` (закоммичены; генерация ключей случайна, поэтому перегенерация — осознанный акт) |
| `pgp_packets.py` | Мини-читалка OpenPGP-пакетов (реестр блоков, MPI, subpacket'ы, v4-фингерпринты) для обоих генераторов выше; только стандартная библиотека |
| `group_probe.c` | Freestanding x86_64 Linux-проба для режима `e2e.py groups`: raw-сисколлы `getgroups`/`setgroups`/`access`/`open` (без libc), режимы `root`/`drop`/`dropvideo`/`file`. Собирается `gcc -static -nostdlib` в `.cache/grpprobe` и инжектится в ext2 через `debugfs`; вывод — строки `GPROBE …`, которые грепает харнесс |
| `net_probe.c` | Freestanding x86_64 Linux-проба для режима `e2e.py netperms`: raw-сисколлы `socket`/`bind`/`listen` (без libc), режимы `root`/`drop`. Собирается `gcc -static -nostdlib` в `.cache/netprobe`, инжектится в ext2 через `debugfs`; вывод — строки `NPROBE …` (bind :80/:8080, `EADDRINUSE`, `EACCES`, raw-гейт), которые грепает харнесс |
| `ppkg_probe.c` | Freestanding ring-3 проба dirfd/no-follow, symlink/hardlink, inode/mode/stat, fsync, protected-hardlink policy, UDP recvmsg (scatter/truncation/address bounds/MSG_DONTWAIT) и sendmmsg (два ответа, msg_len, частичный успех); `ppkg-userspace` доставляет её как подписанный тестовый пакет в приватном mini-repo |
| `sh_probe.c` | Freestanding-супервизор для `e2e.py pagh-sh`: запускает настоящий musl shell, проверяет PATH/argv/cwd/stdin/статусы/ошибки exec. Супервизор использует `clone(SIGCHLD, 0)` без зависимости от `fork(2)`; сам shell — `std::process::Command`. Маркеры `SPROBE …`; проверка reaping идёт отдельным Rust-примером из самого родителя |
| `usb_probe.c` | Freestanding x86_64 Linux-проба для USB mass storage S1: старые режимы `mount`/`umount`/`hold`/`busy` для ext2 сохраняются, а `ro-fat` дополнительно делает raw `mount(2)` с `vfat` + `MS_RDONLY`, читает `/dev/uevent` + `PUEV_IOC_SNAPSHOT`, сравнивает известный файл, проверяет `statfs`/`EROFS` и снимает mount; вывод — строки `UPROBE …` |
| `usb_fat32.py` | Стандартная библиотека генерирует реалистичный FAT32-том с MBR, двумя FAT, FSInfo, backup boot sector и известным `/E2E.TXT`; `python3 tests/test_usb_storage_image.py` проверяет его структуру, режим `e2e.py usb-storage` пишет его только во временный путь и сверяет SHA-256 до/после QEMU |
| `mini_repo.py` | Мини Debian-зеркало в `tools/mini_repo/` для apt-E2E: **шесть suite'ов** — `stable` (корректный и **подписанный**), `tampered-index` (подпись валидна, но отдаваемый `Packages` не тот, что описан в подписанном `Release`; длина совпадает — ловится только SHA-256), `tampered-deb` (метаданные корректны, а `.deb` не тот; тоже равной длины), `unsigned` (подписей нет), `untrusted` (подписан непроверенным ключом) и `stale` (корректный, но более старый triplet — `apt` его принимает, харнесс печатает NOTE). `stable` дополнительно несёт фикстуру `links-pagh` (symlink/hardlink/длинное имя, issue #18). Подпись — `tools/openpgp_sign.py` по детерминированному тестовому seed'у, без секретов в репозитории |
| `openpgp_sign.py` | Детерминированная OpenPGP-подпись для фикстур (issue #32): RFC 8032 Ed25519 от фиксированного seed + v4-пакеты (public key с легаси-OID, UID, сертификация 0x13, detached/clearsign) + armor с CRC24. Только stdlib, векторы RFC 8032 проверяются перед каждой генерацией; применим только для тестовых фикстур |
| `gen_openpgp_testkey.py` | Генератор E2E-**тестового** trust-anchor'а `src/pkg/openpgp_test_keys.rs` (компилируется только под `lx_selftest`/`lx_bigindex`): детерминированный Ed25519-ключ + три пиннутых ключа Debian в одной таблице. `--print-keyring DIR` выкладывает бинарные блоки для `gpg --list-packets` |
| `gen_font.py` | Генератор шрифта консоли: растеризует TTF (по умолчанию ищет **Fira Code**, затем DejaVu Sans Mono) в `assets/font8x18.bin` — 95 глифов ASCII 0x20..0x7E, **8 бит покрытия** на пиксель (0 — фон, 255 — чернила), байт на пиксель, построчно. Размер em **выводится из ширины клетки** (0.6154 em у Fira Code → ровно 8.00 px при em 13 для клетки 8 px), базовая линия ставится по измеренным чернилам, `--check` требует побайтового совпадения с закоммиченным ассетом, `--png` рисует предпросмотр так, как его смешает ядро; `--gamma`/`--alpha-floor`/`--alpha-ceil` правят вес штрихов. Нужны fontTools + Pillow — только на хосте, в ядро и CI не попадают |
| `font_check.py` | Проверка шрифта консоли: (1) без QEMU — контракт ассета (95 глифов × высота клетки, ровно один пустой глиф — пробел, дубликаты, края) и сверка `CHAR_WIDTH`/`CHAR_HEIGHT` из `src/drivers/framebuffer.rs` с ассетом; (2) по скриншоту — побайтовое сравнение нарисованного текста с ассетом: `--find` сам ищет строку на экране, `--fg` фиксирует цвет чернил, `--scan-all` обходит все клетки консоли, `--diff-out` пишет панели expected/screen/diff. Exit 0 = совпало, 1 = расхождение, 2 = ошибка входа. Ловит даже один стёртый пиксель в букве, поэтому подмена шрифта не может проехать незамеченной |
| `qemu_shot.py` | Драйвер живого QEMU через monitor: `screendump` (PNG фреймбуфера — консоль, `nano`, курсор, статус-бар) и `sendkey` (ввод в гостя; shell читает **PS/2**, а не serial). `send_key`/`--key` шлёт клавиши без символа (стрелки, Enter, Esc) — `send_keys`/`--keys` печатают текст. Умеет сам поднять headless-инстанс, ответить `n` на вопрос про python3 и дождаться промпта |
| `build-rust-app.sh` | Сборка userland-приложений (`rust-apps/`) под `x86_64-unknown-linux-musl` |
| `e2e_shell_tools.script` | Сценарий `e2e.py shell` для shell-команд (`free`, `date`, `head`/`tail`/`wc`/`grep`, `ls -l/-la/--`, `chmod`/`chown`), POSIX-форм getopt (`id -u/-un`, `df -H`, `ps -ef`, `nano --settings`, неизвестные опции) и PATH-поиска (`fastfetch`, `rustc`, `paint`, `lxrun nano`, not-found со списком каталогов), включая алиас `rust`: без сети |
| `e2e_curl_install.script` | Настоящий Debian curl: версия libc/libcurl, DNS из гостевого resolv.conf, HTTPS с CA-проверкой, загрузка установщика и `curl … \| bash -s -- --help`; не устанавливает CLI |
| `e2e_pipeline.script` | Потоки внешних ELF: bash читает stdin, >64 КиБ через три стадии, ранний close/EPIPE, stderr отдельно, ошибочные стадии и живая следующая команда shell |
| `e2e_opencode_install.script` | Живой `curl -fsSL https://opencode.ai/v2/install \| bash`, два exit=0, установленный executable, настоящий `--version` через pipe и возврат shell; только отдельный disposable-диск, не доказательство TUI/провайдера |
| `e2e_local_mirror.ps1` | Детерминированный apt E2E: release-сборка c `--features lx_selftest`, stage, serve mini_repo, QEMU, assert serial-маркеров |
| `e2e_live_update.ps1` | Live `ppkg update` против `deb.debian.org` (`--features lx_livetest`) **по HTTPS** (issue #19 закрыт: живой путь идёт аутентифицированным транспортом, харнесс отказывается стартовать на cleartext-конфиге); assert `LIVE_APT_UPDATE: count=N`, N ≥ 50000; тайминги soft |
| `e2e_bigindex.ps1` | Репро parse-краша #14 (`--features lx_bigindex`, `-InRam` добавляет `lx_bigindex_inram`); скан serial на `[EXC #14]` |
| `smoke_assertions.ps1` | Проверка smoke-критериев R4.1/R4.2/R7.4 по захваченным serial-логам (промпт достигнут, debug-link работает, аутентификация HTTPS-сервера подтверждена: `LXSELFTEST https_get PASS` либо отказ верификатора `Package_Fetcher(tls): stage=verify cause=…`) |
| `mini_repo/` | Сгенерированное дерево зеркала (**закоммичено**, чтобы e2e не требовал сборки) |

## build.py — как собирается ядро

- `build`: `cargo build --locked [--release] [--features ...]`, затем линковка `libpagh.a`
  (`pagh.lib`) в `pagh.elf` через rust-lld:
  `rust-lld -flavor gnu -T linker.ld -nostdlib -static --whole-archive <archive> --no-whole-archive -o pagh.elf`.
- `stage`: чистка + пересборка `iso_root/` — `pagh.elf` в корень, `EFI/BOOT/BOOTX64.EFI`
  через `limine.py` (любая локальная `limine*/`-дерево, иначе автоскачивание),
  `boot/limine.conf` записывается в двух местах (корень ISO + `EFI/BOOT/`).
  Также собирается production `ppkg` (`rustup target add x86_64-unknown-linux-musl`)
  и добавляется Limine-модулем `/ppkg`. `mkimage.py` переносит этот ELF на носитель.
- `python3 tools/e2e.py ppkg-userspace` — обычное ядро без reference-фич и отдельный
  userspace ELF с явным `test-repo`: форматируется только приватный временный диск,
  затем ring-3 процессы выполняют `setmirror`, `update`, `show`, `install` и запускают
  установленные `hello-pagh` и `ppkg-probe` (файловые ABI/права и UDP recvmsg
  с локальным echo-сервером). BOOTID обязателен;
  пользовательский `--disk` отвергается. Нужен gcc или clang для сборки пробы.
  `--live` выбирает production-бинарник и настоящий Debian HTTPS-индекс (≥50 000
  пакетов), затем устанавливает и запускает `busybox-static`; `--kernel-selftest`
  дополнительно запускает kernel-selftest после пакетных операций.
- `run`: stage + QEMU (`-cpu max` по умолчанию, `-bios <OVMF>`, `fat:rw:iso_root`, virtio-blk `disk.img`, e1000 NIC
  с hostfwd `tcp/udp 5555->7`, `-m 1024M`, `-serial stdio`, debug-трейс в `qemu_debug.log`).
  По умолчанию `-cpu max`: TLS-путь требует RDSEED/RDRAND, которых у дефолтного `qemu64`
  нет, поэтому живой HTTPS-чек падает с `stage=entropy` (и ничего не объясняет).
  Без RDSEED/RDRAND деградирует и ELF `AT_RANDOM` (issue #16): он идёт через смешанный
  boot-seed, печатает `entropy: stage=degraded cause=NoHardwareEntropy` при загрузке и
  `SELFTEST at_random: blocks=64 distinct=64 digest=… entropy=none …` в `selftest` —
  `python3 tools/e2e.py selftest --cpu qemu64` и есть прогон этого пути.
- `python3 tools/e2e.py selftest --nvme [--disk PATH]` — тот же in-guest selftest, но
  data-disk подключён как NVMe (`-device nvme,...`) вместо virtio-blk: на свежем
  образе проверяются формат/монтирование ext2 на NVMe, а routine
  `nvme::PRP-list multi-page read + batch depth` реально исполняется (без `--nvme`
  она печатает `skip`, потому что `nvme0` не зарегистрирован).
- `python3 tools/e2e.py groups` — приёмка фазы 1 «группы отдельно от root» **реальными
  сисколлами из ring 3** (in-QEMU `selftest` исполняется в ring 0 и массив `gid_t*` туда
  передать не может). Два boot'а: первый форматирует чистый 64-МиБ диск (хост-`mkfs` ядро не
  монтирует), затем `tools/group_probe.c` инжектится в ext2 через `debugfs`, второй boot
  монтирует его и гоняет probe: `root` (контракт `getgroups`/`setgroups`: count, `EINVAL` на
  `size < n` и `size > 32`, `EFAULT` на плохом списке, очистка), `drop` (root сбрасывает
  uid до 1000 без групп: `root:video 0640`-файл и `/dev/fb0`/`event0`/`vtconsole0` —
  `EACCES`, `/dev/null` — 0), `dropvideo` (root ставит **дополнительную** video(44) и
  сбрасывает uid: файл и fb0 открываются, tty-устройство — нет — доказывает, что group-класс
  использует любой supplementary gid, а не `egid`), `file` (после `su oleg`: uid 1000,
  groups 5/44/105 открывают всё разрешённое, `setgroups` — `EPERM`; uid/groups печатает сам
  probe, т.е. наследование сессии в `lxrun` видно с другой стороны). Утверждения — точные
  строки `GPROBE …`, `ls -l /dev/fb0`, `id`/`groups` после `su` и `su: groups=…`; отдельно
  проверяется отсутствие `PANIC`/`[EXC`. Требуется `gcc`, `qemu-img`, `debugfs`.
- `python3 tools/e2e.py netperms` — приёмка порт-гейта `bind(2)` и raw-гейта
  **реальными сисколлами из ring 3** (selftest в ring 0 не может передать
  пользовательский `struct sockaddr_in`). Два boot'а, как у `groups`, но второй — с NIC:
  `bind(2)` резервирует порт в таблице стека, поэтому стек должен существовать. Probe
  `tools/net_probe.c` гоняется дважды: `root` (bind :80 и :8080 — 0, повторный bind :8080 —
  `EADDRINUSE`=98, `listen` — 0, `SOCK_RAW` — `EOPNOTSUPP`=95) и `drop` (root сбрасывает
  uid/gid до 1000: bind :80 — `EACCES`=13, **тот же** сокет затем успешно биндит :8080 —
  отказ ничего не зарезервировал, `listen` — 0, `SOCK_RAW` — `EPERM`=1). Утверждения —
  точные строки `NPROBE …` и отсутствие `PANIC`/`[EXC`. Требуется `gcc`, `qemu-img`,
  `debugfs`.
- `python3 tools/e2e.py tcp-shot [--port 8099]` — регрессия на «пир ответил и закрылся
  одним залпом»: хост поднимает одноразовый TCP-сервер (`OneShotServer`), который
  отправляет полезную нагрузку и сразу закрывает соединение, а гость делает
  `nc 10.0.2.2 <port> pagh-shot`. Такой пир прогоняет сокет
  `SYN-SENT → ESTABLISHED → CLOSE-WAIT` в одном проходе poll, поэтому тест падает, если
  завершение `connect(2)` снова начнут определять через `state == Established`
  (проверено негативным контролем: со старым предикатом — FAIL, с исправленным — PASS).
- `python3 tools/e2e.py usb` — приёмка **USB-ввода** (xHCI + HID, а не PS/2): QEMU
  поднимается с `-device qemu-xhci -device usb-kbd -device usb-mouse` и детерминированным
  64-МиБ диском с MBR (два пустых раздела — иначе меню диска нечего показывать, а
  `disk.img` в чистом checkout нет). Меню диска проходится клавишами через monitor по
  эмулируемой USB-клавиатуре: `down`/`up` (обе стрелки), Enter на пустом разделе (должен
  отказать), `F` + Esc (отмена подтверждения), затем `F` + набранное имя раздела + Enter —
  единственный путь, который форматирует; после промпта в шелле набирается `usb`. Утверждения:
  `fs: operator chose to format …`, `ext2 mounted at /mnt`, `input: usb: …` с `kbd N reports`
  (N > 0 ещё до первого набора в шелле), `xhci: HID device on port …` с protocol=1
  (клавиатура) и protocol=2 (мышь), вывод `usb` и рост счётчика key reports после набора в
  шелле. PS/2-контроллер q35 всё равно эмулирует (`ps2: yes`) и убрать его нельзя, поэтому
  доказательство — счётчики **HID-отчётов xHCI**: PS/2-путь их не увеличивает. Снимки меню и
  шелла — `.cache/e2e_usb_*.png`; новых зависимостей нет (python3, qemu-system-x86_64, OVMF —
  как у остальных режимов, monitor-протокол — через `tools/qemu_shot.py`). `--disk`/`--nvme`
  режим не принимает: диск для меню он пишет сам.
- `python3 tools/e2e.py pagh-sh --debug` — приёмка отдельного userspace-shell:
  собирает static musl `pagh-sh` и родительскую reap-пробу, создаёт временный
  ext2-образ и запускает 16 сценариев `SPROBE` (PATH, argv, cwd, stdin, exit/EOF,
  ошибки exec и последующий spawn, отсутствие несобранных детей). Затем живой
  tty: prompt, Backspace, ввод дочерней программы и `exit` обратно в исходную
  консоль. Требует Cargo/rust-src, QEMU/OVMF, `debugfs`, gcc или clang;
  пользовательские `--disk`/`--nvme` не принимает, `disk.img` не трогает.
  Подробный контракт и ограничения — `rust-apps/pagh-sh/README.md`.
- `python3 tools/e2e.py opencode --fetch` — [OpenCode 2.6.6](../docs/opencode-native.md):
  клавиатура, мышь и восстановление сессии SQLite после холодного старта на том же
  временном диске. Повторный запуск с проверенными архивами не требует `--fetch`.
- `python3 tools/e2e.py coreutils` — static musl `pagh-coreutils` и `pagh-sh`
  на временном ext2: восемь внешних команд через PATH, байтовый stdin/stdout,
  exit status/stderr, содержимое файлов, ссылки и отказ копирования в себя.
  Проверяет времена существующего файла после `touch`, доставку `SIGABRT` при
  musl `abort()` и возврат в kernel shell. BOOTID обязателен; `disk.img` не
  трогает, `--disk`/`--nvme`/`--reuse-scratch-disk` не принимает. Сборка и
  ограничения — `rust-apps/pagh-coreutils/README.md`, staging —
  `bash tools/build-coreutils.sh` (без установки на диск).
- `python3 tools/e2e.py usb-storage` — приёмка **USB mass storage S1**: харнесс создаёт
  два независимых временных образа (системный ext2 и отдельный FAT32 с MBR), подключает
  FAT32 через `qemu-xhci`/`usb-storage`, ждёт `usb0p1`, а затем запускает инжектированную
  freestanding-пробу `usb_probe.c`. Режим проверяет реальный `/dev/uevent` ADD/FAT32,
  `mount("usb0p1", "/usb0p1", "vfat", MS_RDONLY, ...)`, чтение `/usb0p1/E2E.TXT`,
  `statfs` с `0x4d44`, отказ записи `EROFS=30`, `umount` и SHA-256 образа до/после
  остановки QEMU. Образ генерируется `tools/usb_fat32.py` без `disk.img`, физических
  дисков и host `mkfs`; probe собирается в `TemporaryDirectory`. Требуются QEMU/OVMF,
  `debugfs` и gcc или clang для гостевой пробы; BOOTID обязателен, пользовательские
  `--disk`/`--nvme` и повторное использование scratch-диска намеренно запрещены.
- `python3 tools/e2e.py rndis` — приёмка **USB-тетеринга**: QEMU поднимается **без
  e1000**, с `-device qemu-xhci -device usb-net,msos-desc=on` (RNDIS-конфигурация
  QEMU), и проверяет, что зелёный результат нельзя объяснить Intel-NIC. Утверждения:
  `usb-rndis: iface=… data=… mac=… link=up`, DHCP-lease `10.0.2.15/24` в `ifconfig`,
  `ping: reply from 10.0.2.2` и HTTP GET (`pkg 10.0.2.2 /README.md`, локальный
  `http.server`) — то есть путь до данных, а не только MAC. Требует QEMU с `usb-net`
  (проверено на 10.2.2) и OVMF; реальное железо режим не заменяет.
- `python3 tools/e2e.py desktop` — приёмка **desktop-варианта B** (живой путь, не демо):
  собирает статические musl-бинарники (`pagh-desktop`, `pagh-files`, `pagh-terminal`),
  готовит pagh-ext2 диск и ставит в его копию `/mnt/etc/autorun` (рецепт
  `rust-apps/pagh-desktop/desktop-autorun` с настоящими `--launch-target`, см. `--autorun`
  у `mkimage.py`), затем грузит гостем и проверяет по serial и кадрам QEMU: композитор
  открыл `/dev/fb0`, прочитал оба ioctl и пережил selfcheck; evdev-бэкенд декодировал
  настоящие keyboard(F10)/mouse(REL, BTN_LEFT) события; `pagh-files` подключился по PDP/1 и
  его окно нарисовано; глобальный Alt+Shift+F4 отправляет `launch` (type 13) и композитор
  поднимает сконфигурированную цель (реальный бинарник, его PNG под `/mnt` — доказательство);
  `pagh-terminal` подключается вторым окном и продолжает коммитить кадры; serial-shell
  переживает всё это, kernel-консоль остаётся suspended (takeover), паники/`ENOSYS` нет.
  Флаги: `--skip-build` (взять уже собранные бинарники), `--reuse-desktop-disk` (переиспользовать
  `.cache/e2e_desktop_disk.img`), `--run-ms`, `--pd-lifetime-ms`, `--selfcheck-ms`.
  `--legacy-demo` оставляет **прежний** сценарий с демо-клиентом (`pagh-desktop-demo` +
  `--spawn-demo`) как регрессию тестового фолбэка: обычный путь демо-клиент не инжектит и
  `--spawn-demo` не передаёт.
- `python3 tools/e2e.py termwindow` — приёмка **stage 2**: терминальное окно desktop'а
  есть ПОЛНАЯ kernel-shell сессия (`/dev/vtfb1` + `/dev/vtinput1`), а не зеркало и не
  userspace-shell. Композитор (`/mnt/pd`) и его `--launch-target` поднимаются через
  `/mnt/etc/autorun` (шиповая рецептура `desktop-autorun`): команда содержит `{socket}`,
  а набранные через QMP скобки под TCG оставляли залипший Ctrl — и первый же `c` в гостя
  превращался в настоящий `^C`. Harness кликает окно и печатает в него `df`, `ps`,
  `ps -ef`, `id`, `id -un`, `groups`, `ls -la /mnt`, `disk list`, `clear`, `help`,
  `nano` (открыть → текст → `Ctrl+S` → `Ctrl+Q`), затем (если нет `--no-distro`)
  `ppkg update`, `ppkg install nano fastfetch ncurses-base`, `lxrun nano -I`
  (`Ctrl+O`/Enter/`Ctrl+X`) и голое `fastfetch` (PATH-fallback, без `lxrun`); перед
  `fastfetch` отправляется `clear`, чтобы compat-VT начинал с верхней строки и кадр
  evidence показывал логотип `PAGH` в левом верхнем углу (как neofetch) — сам
  `fastfetch` печатает от текущего курсора, то есть без `clear` от приглашения внизу.
  Утверждения: пара
  `[DIAG] window session=1 command=…/done=…` на каждую команду (ядро печатает её мимо
  фильтра сессии) + PNG кадра (`.cache/termwindow-*.png`), идентичность `fastfetch`
  (строки `OS:`/`Kernel:` называют `Pagh-OS`, а не `Linux`; `Disk (/)` — ёмкость ext2,
  а не объём RAM — сравнивается с `Memory`), отсутствие вывода команд окна
  в serial (`1K-blocks`/`STAT COMMAND`/`uid=0(root)` — иначе команда исполнилась в
  boot-shell), сохранённые `nano` файлы, прочитанные обратно из ext2 через `debugfs`, и
  отсутствие `PANIC`/`[EXC`. Диск по умолчанию 256 МиБ (`--disk-mb`; 64 МиБ хватает
  только на инъекцию бинарей, но не на `ppkg install`). Интерактивность ncurses-программ
  через `lxrun` не доказывается (§6.10: у `drivers::vt` нет alternate screen/DEC-режимов) —
  режим помечает её `unverified`, а не зелёным. Требует `qemu-img`, `debugfs`, OVMF;
  сеть — только для distro-шага. Снимки — `.cache/termwindow-*.png`.
- Env-оверрады: `LIMINE_DIR`/`LIMINE_EFI` (иначе автопоиск/автоскачивание), `OVMF`/`--ovmf`
  (если заданы и файл существует — берутся они; иначе `OVMF.fd` из корня репо; иначе системный
  `OVMF_CODE.fd`, напр. `/usr/share/edk2/ovmf/`), `PAGH_DISK` (дефолт `disk.img`),
  `PAGH_QEMU_CPU` (дефолт `max` — **только для `build.py`**: три `e2e_*.ps1` жёстко передают
  `-cpu max`, а `run.sh` читает другое имя `PAGH_CPU`).

## rustc

```sh
python3 tools/e2e.py rustc
python3 tools/e2e.py rustc --kernel
```

Для Linux x86-64 с glibc нужны QEMU/KVM, OVMF, Limine, `debugfs`, `mformat`,
`mcopy`, GCC с объектами запуска glibc, `ldd`, Bash, Python с `tomllib` и
`tarfile` с фильтром `data`, запиненный nightly из `rust-toolchain.toml` с
`rust-src`. Сначала соберите ядро на хосте, чтобы заполнить кэш Cargo.
По умолчанию VM получает 4096 МиБ памяти, один CPU и временный диск 3 ГиБ.
OVMF читает загрузочный ESP через virtio-SCSI; единственный диск virtio-blk
содержит рабочую ext2.
`--disk`, `--nvme` и `--reuse-scratch-disk` отвергаются. В VM сеть отключена.
С `--keep-artifacts` отдельный диск с установленным Rust останется в
`.cache/rustc-<маркер>.img`; путь записывается в отчёт как `guest disk`.

Сначала Pagh форматирует ext2 с WAL. `rustc_e2e.py` переносит в него компилятор,
Cargo, системные библиотеки, `rust-lld` и входные файлы. `rust_ld.c` — маленькая
обёртка линкера для Linux-программ: добавляет путь поиска библиотек, `Scrt1.o`
и интерпретатор для исполняемых файлов. Её собирает GCC на хосте. В госте Bash
запускает `rustc -Vv`, `cargo -V`, компилирует `/mnt/hello.rs` и исполняет новый
ELF. Для каждого прогона генерируется уникальная строка, которую должна вывести
программа. Лог — `serial_rustc.log`, отчёт — `.cache/e2e_rustc_summary.json`.

`--kernel` дополнительно переносит исходники ядра и стандартной библиотеки,
конфигурацию target, шрифты, записи локального sparse-индекса crates.io и архивы
из двух `Cargo.lock`. В образ не попадают `target/`, настройки пользователя или
токены Cargo. Сборка идёт из `/mnt/pagh` с `--offline --locked -j1 --release`,
`CARGO_INCREMENTAL=0`, `CARGO_PROFILE_RELEASE_DEBUG=0` и отдельными флагами
линкера для Linux-зависимостей (`build.rs`, proc-macro). Флаги целевого ядра
задаёт `.cargo/config.toml`. В госте `rust-lld` собирает `pagh.elf` из `libpagh.a`
по `linker.ld`. Лимит времени гостевой сборки — 3600 с, настраивается `--timeout`.
В JSON `guest cargo and link seconds` измеряет время от `RUSTPROBE cargo` до
`RUSTPROBE PASS` после линковки. `guest script seconds` включает ещё запуск Bash,
версии инструментов и сборку с исполнением hello. Оба замера используют монотонные
часы хоста с опросом serial раз в 250 мс; подготовка образа и перезагрузка исключены.

После успешной линковки драйвер останавливает QEMU, сохраняет `build.log` и
извлечённый `pagh.elf` в `.cache/rustc-*/`, ставит BOOTID в отдельную копию ELF,
заново загружает VM и требует `selftest` с нулём ошибок. Конечный serial относится
к этой загрузке. Подготовка ESP и перезапуск остаются операциями хоста.

Контрольный прогон до смены версии с 2.25.0 на 2.26.0 на QEMU/KVM (1 vCPU, 4096 МиБ, без сети,
`--kernel --key-delay 0.05 --keep-artifacts`): 214,59 с от старта Cargo
до готового ELF, 276,2 с за весь E2E с подготовкой и повторной загрузкой.
На собранном ядре — 149 процедур, 0 ошибок, 4 пропуска (сеть и NVMe).
Это замер одного прогона. Гостевой Cargo показал 2 мин 49 с: его часы
зависят от тиков LAPIC, а финальный вызов `rust-lld` идёт после Cargo.

## mkimage.py — загрузочный носитель для реального ПК

```sh
python3 tools/build.py stage --release                 # iso_root/pagh.elf
python3 tools/mkimage.py --usb dist/pagh-usb.img       # GPT + ESP, для dd
python3 tools/mkimage.py --iso dist/pagh.iso           # ISO для Ventoy / CD
```

Оба образа несут `disk.img`: ядро монтирует только virtio-blk и
NVMe, поэтому ПК без такого диска поднимался вообще без `/mnt` — шелл и ни одной
программы. Limine отдаёт образ ядру как модуль, `drivers::memdisk` показывает его
блочным устройством `ram0`, `/mnt` монтируется из памяти. USB-образ — UEFI-only;
ISO — **dual-firmware (BIOS + UEFI)**.

**USB-образ** (GPT + один FAT32 ESP): `sudo dd if=dist/pagh-usb.img of=/dev/sdX
bs=4M status=progress conv=fsync`.

**ISO**: гибридный BIOS+UEFI диск, собранный из **штатных CD-загрузчиков Limine**
(`limine-bios-cd.bin` как BIOS El Torito + `limine-bios.sys` на томе и
`limine-uefi-cd.bin` как EFI boot image), а ядро и `disk.img` лежат на самом
ISO9660-томе и адресуются из конфига как `boot():/pagh.elf` / `boot():/disk.img`
(CD-загрузчики Limine читают ISO-том). Гибрид нужен Ventoy: он предлагает
Legacy- и UEFI-режимы, а ISO с одним EFI-записью в Legacy не грузится вообще.
В загрузочный образ ядро положить нельзя: запись El Torito описывает максимум
32 МиБ, а ядро занимает ~21 МиБ.

**Для ISO нужен `xorriso`** (`dnf install xorriso` / `ppkg install xorriso`) —
сборщик вызывает его с `-b limine-bios-cd.bin -no-emul-boot -boot-load-size 4
-boot-info-table --efi-boot limine-uefi-cd.bin -efi-boot-part --efi-boot-image
--protective-msdos-label -V PAGH_OS`. Ручной ISO9660+El Torito (или UEFI-only
EFI-образ) не годится: том получается валидный (сторонний читатель перечисляет
дерево и достаёт файлы), но диск не грузится — прошивка запускает EFI-образ, а
Limine не находит конфиг; поэтому же первый ISO здесь был заменён на
`limine-uefi-cd.bin`. `mkimage.py --iso` падает с внятной ошибкой, если xorriso
не найден, вместо того чтобы выдать негрузящийся диск.

Прочие флаги: `--elf` (ядро, дефолт `iso_root/pagh.elf`), `--disk` (какой
`disk.img` вкладывать, дефолт одноимённый), `--size-mb` (минимальный размер
USB-образа), `--make-disk PATH [--disk-size-mb 1024] [--userland DIR]` — собрать
GPT-диск с одним ext2-разделом и выйти (или вложить его в образ тем же прогоном).

`--autorun RECIPE` ставит рецепт в **копию** `--disk` (не в оригинал) как
`/mnt/etc/autorun` через `debugfs`: shell исполняет его один раз перед промптом
(`src/shell/mod.rs::run_autorun`). Обычный рецепт —
`rust-apps/pagh-desktop/desktop-autorun` с настоящими `--launch-target`; демо-клиент и
его флаги (`--spawn-demo`/`--demo-window`) тестовые и в рецепт не входят. Рецепт
обязан влезать в 512 байт: ядро читает файл в буфер 512 и исполняет непустые строки,
не начинающиеся с `#`. Том должен быть bare ext2, а `debugfs` (e2fsprogs) — в `PATH`;
иначе сборщик падает с внятной ошибкой, а не выпускает образ без desktop.

Записать на Ventoy — просто скопировать файл: Ventoy ищет `iso/wim/img/vhd(x)` в
любых каталогах своей первой флешки, а `.img` грузит через memdisk.

Честно про ограничения RAM-варианта: **запись идёт в ОЗУ и не переживает
перезагрузку**, образ на носителе не меняется. Журнал на таком томе даёт только
атомарность внутри сессии (`src/fs/README.md`, «Журнал на RAM-диске»). Нужно
сохранение — настоящий носитель: NVMe с разделом ext2+WAL (в шелле `disk setup`
отформатирует и смонтирует его).

## mini_repo.py

Моды: `build` (собирает `dists/<suite>/…` + pool для **шести** suite'ов: `stable` —
`hello-pagh_1.0_amd64.deb` (hand-assembled static ELF, печатающий `hello from apt`) и
`links-pagh_1.0_amd64.deb` (symlink/hardlink/длинное имя, issue #18) — плюс
`tampered-index`, `tampered-deb`, `unsigned`, `untrusted` и `stale`; каждый, кроме
`unsigned`, подписан детерминированным тестовым ключом, `stable` — эталонный),
`serve [port]` (bind 0.0.0.0; из гостя виден как `10.0.2.2:8000`),
`bigindex [N] [port]` — синтетический 60000-станзовый `Packages.gz` для репро-харнесса.

`stable` держит Debian-раскладку пула (`pool/main/…`), поэтому её артефакты совпадают с
закоммиченными байт-в-байт; остальные suite'ы пишут в `pool/<suite>/…`, чтобы один прогон
мог отдавать несколько противоречащих release-triplet'ов сразу. Подписанный
release-триплет — то, что делает возможным `python3 tools/e2e.py local-mirror`;
отрицательные suite'ы разбирает `run_apt_verify_checks()` в `src/selftest_lx.rs`.

## E2E-скрипты (PowerShell)

- Общий паттерн: сборка feature-ELF → перезапись `iso_root/pagh.elf` → serve → QEMU →
  assert по serial → восстановление дефолтного ELF. `-KeepArtifacts` сохраняет артефакты.
- Параметры: `-Port` (8000; `e2e_local_mirror`/`e2e_bigindex`), `-Stanzas` (60000; только
  `e2e_bigindex`), `-TimeoutSec` (120 / 1200 / 240), `-KeepArtifacts`, `-InRam` (только
  bigindex), `-SkipDebugBuild` (smoke). У `e2e_live_update.ps1` параметра `-Port` нет.
- Замечание: `mini_repo.py serve` слушает 0.0.0.0; скрипты ждут раскладки
  `BOOTX64.EFI` (через `limine.py`) + `OVMF.fd`.


## qemu_shot.py — увидеть экран и нажать клавиши

Serial-лог показывает только то, что ядро пишет в COM1. Фреймбуфер (консоль, desktop,
курсор, статус-бар) и **ввод** доступны через QEMU monitor, и это единственный способ
запустить in-QEMU селфтесты без человека за клавиатурой: shell читает PS/2-сканкоды, из
serial он не читает ничего.

```sh
# поднять headless-инстанс, ответить n на вопрос про python3 и снять скриншот промпта
python3 tools/qemu_shot.py --boot --answer-n --out /tmp/pagh-shell.png

# набрать команду и снять результат (--keep-running = не гасить QEMU после снимка)
python3 tools/qemu_shot.py --boot --answer-n --keep-running --out /tmp/pagh.png
python3 tools/qemu_shot.py --monitor /tmp/pagh_mon.sock --keys "selftest\n" --settle 100 --out /tmp/pagh-selftest.png

```

Результат — обычный PNG 1280×800; `screendump` работает и с `-display none` (VGA-устройство
эмулируется, поверхности достаточно), так что X-сервер не нужен. Вопрос про python3
печатается **только во фреймбуфер**, поэтому `--answer-n` ждёт в serial строку
`waiting for the Y/n answer` — флаг остался для образов, где вопрос ещё есть; на текущем ядре его просто не дожидается.

Клавиши делятся на два вида, и путать их нельзя. `--keys`/`send_keys` **печатают текст**:
на каждый символ уходит отдельный `sendkey`, поэтому `send_keys("down")` набирает буквы
d-o-w-n, а не жмёт стрелку. Клавиши без символа — стрелки, Enter (`ret`), Esc, Tab,
Backspace, F1–F12 — шлются `send_key`/`--key` (имена — как в QEMU):

```sh
# меню выбора диска на загрузке: вниз до строки с чужим разделом, Enter, снимок
python3 tools/qemu_shot.py --monitor /tmp/menu_mon.sock --key down --key ret --settle 1 --out /tmp/menu-foreign.png
```

Это единственный способ проверить загрузочное меню без человека за клавиатурой: оно читает
**PS/2 ИЛИ USB HID** (оба опрашиваются синхронно, потому что бежит до включения
прерываний), и `sendkey` в QEMU попадает в PS/2-путь так же, как настоящая клавиатура.

`--monitor` принимает путь к unix-сокету или `host:port` (`tcp:host:port` тоже понимается);
OVMF ищется тем же кодом, что и в `build.py` (репозиторий → системные пути), так что
`OVMF.fd` в корне не обязателен. Снимок пишется во временный файл и переименовывается
только при успехе: отклонённый `screendump` больше не удаляет существующий `--out`.
Ошибку монитора (`Error`/`unknown command`) скрипт печатает и падает сразу, а не ждёт
20 секунд «screendump produced no file». Отсутствующий `--disk` создаётся пустым на 64 МиБ —
и ядро его отформатирует, о чём скрипт предупреждает.

Скриншоты — не замена serial-ассертам (E2E грепают маркеры), а дополнение: то, что видно
только на экране (отрисовка GUI, курсор, паника во фреймбуфере), иначе не проверить. В
частности, надпись `Self-test complete (see serial log)` печатается безусловно — PNG
доказывает, что набор **запустился**, а не что он прошёл; вердикт берётся из serial
(`SELFTEST SUMMARY: N routines, M failed checks`).
### Регрессия много-МБ TLS-потока (issue #19)

Отдельный харнесс `lx_tlsbig` (`selftest_lx::run_tls_big_check`) качает ОДИН
много-МБ объект — полный `Packages.gz` живой зеркала (`stable/main/amd64`,
≈13 МБ, ровно тот класс размера, где #19 сообщал детерминированную стойку) — и
печатает `LXSELFTEST tls_big PASS (TLS 1.3; N bytes decrypted end to end)`.
Он останавливается ДО фаз decompress/parse, поэтому падение здесь указывает на
транспорт, а не на парсер индекса. Гоняется через `e2e.py shell` со скриптом
ожидания:

```sh
python3 tools/e2e.py shell --features lx_tlsbig --script tools/e2e_tlsbig.script \
    --timeout 1000 --settle 30
```

Строка-доказательство в serial-логе: `Package_Fetcher(tls): stage=done …
body=13332733 raw_in=… read_polls=… pending_polls=… bytes_per_s=…`
(≈2 MB/s под QEMU/TCG). Если трансфер встанет, watchdog печатает
`stage=stall … sock=state=… rx=…/… free=… adv_wnd=… wnd_update=…` — по этой
строке видно, кто встал: сокет, транспорт или record-слой.

### Приёмка скроллбека консоли (`scroll`)

`python3 tools/e2e.py scroll` — boot, `help` до заполнения экрана, затем:

- три щелчка колеса вверх через **QMP** `input-send-event` (HMP-монитор умеет
  `sendkey`/`mouse_move`, но не колесо): гость должен напечатать
  `[DIAG] console scroll wheel view=N` с N>0;
- `PageUp`/`PageDown` — маркеры `[DIAG] console scroll pageup/pagedown`;
- `Esc` (обычная клавиша) — `[DIAG] console scroll reset` и рабочая команда после;
- два скриншота live/history обязаны побайтово различаться (скролл без перерисовки
  кадра — провал, который модельные тесты не видят);
- `wallpaper scanlines` + колесо + сброс: обои должны вернуться (внутри текстовой
  сетки тоже), раунд-трип проверяется по пикселям скриншотов.

Скриншоты остаются в `.cache/e2e_scroll_*.png`.

### Регрессия shell-команд (`free`, текст, `ls`, `id`, `df`, `ps`, PATH)

`tools/e2e_shell_tools.script` — сценарий для `e2e.py shell`: печатает в гостя
`free`, `date`, `head`/`tail`/`wc`/`grep` по `/mnt/etc/hosts`, `head -n 2
/proc/meminfo`, `ls -l`/`-la`/`--`, round-trip `chmod`/`chown`, POSIX-формы
`id -u`/`id -un`, `df -H`, `ps -ef`, `nano --settings`, диагностику неизвестных
опций (`ls -q`, `id -x`, `df -q`, `ps -q`, `nano -q`), PATH-fallback голого имени
(`fastfetch`, `lxrun nano` — `not found in PATH` со списком каталогов),
неизменность полного пути (`lxrun /mnt/…`, `rust /mnt/…`) и честные заглушки
`mount`/`umount`, затем ассертит вывод regex'ами по serial-логу:

```sh
python3 tools/e2e.py shell --script tools/e2e_shell_tools.script
```

Ожидаемый вердикт — `E2E RESULT: PASS` (99 строк `cmd`/`expect`, 54 asserts);
сеть не нужна, scratch-диск e2e создаёт сам. Сценарий фиксирует пользовательское
поведение команд, а не их внутренности — колонки и парсинг отдельно покрыты
`Property 30` в in-kernel selftest и host-свойствами `lxpath_paths`/`getopt_args`.

## worktrees.py — гигиена worktree

Правило AGENTS.md («сразу после мержа PR удалить ветку — remote и local — и
перецелить стеки на `main`») до сих пор жило только текстом: один checkout
успел накопить 24 worktree и 28 полностью смерженных локальных веток, часть —
с грязным деревом из старого коммита. `worktrees.py` отвечает на два вопроса,
которые решают судьбу worktree: **смержен ли патч** (не «ветка является
предком»: ребейзнутая/черри-пикнутая ветка смержена, и арбитр здесь
`git cherry`) и **чисто ли дерево** (грязное не удаляется никогда).

```sh
python3 tools/worktrees.py                      # таблица: state/ahead/unique/dirty, ничего не меняет
python3 tools/worktrees.py --prune              # план + вопрос; dry-run без --yes
python3 tools/worktrees.py --prune --yes        # удалить смерженные и чистые
python3 tools/worktrees.py --prune --min-idle-minutes 0   # не жалеть «активные»
python3 tools/worktrees.py --self-test          # доказать классификатор на временном репозитории
```

Почему `git cherry`, а не `git rev-list --count`: ветка, чей патч уже в `main`
через cherry-pick или ребейз, остаётся «впереди на N», хотя терять в ней нечего —
`cherry` сравнивает патчи и помечает такие строки `-`.

Что тулинг **сознательно не делает**: не удаляет remote-ветки (это решение не
про локальную уборку), не трогает главный checkout и тот, из которого запущен,
не делает `--force` по грязному дереву: такая строка печатается с причиной, а
решает человек. `--prune` дополнительно пропускает worktree, тронутые меньше
`--min-idle-minutes` минут (gitdir/index/HEAD), чтобы не снести checkout, в
котором прямо сейчас работают.


## Грабли

- E2E-скрипты перезаписывают `iso_root/pagh.elf` и восстанавливают его после — не убить
  дефолтный артефакт посреди прогона.
- `build.py` даёт диск 64 MiB и `-m 1024M`, а `run.sh` — 1 GiB диск и `-m 1024M` (куче нужно
  ≥1 GiB RAM; см. `src/memory/README.md`; на машинах с меньшей RAM ядро само капит кучу
  с `[WARN]` вместо паники).
- NIC: e1000 в `build.py` и `run.sh`.

## Грабли: «не тот cargo»

Если `cargo` в `PATH` — не rustup-шим, а дистрибутивный бинарь, сборка падает с

```
error: `.json` target specs require -Zjson-target-spec to be added to the cargo invocation
```

Причина не в этой опции: у ядра кастомный target `x86_64-unknown-none.json`, а
`json-target-spec` — unstable-опция, поэтому stable-cargo до реальной проблемы просто не
доходит. Нужен toolchain из `rust-toolchain.toml` (nightly + `rust-src` + `rust-lld`).

Лечится добавлением rustup в `PATH` — `. "$HOME/.cargo/env"` (и эту же строку в `~/.bashrc`).
`build.sh`/`run.sh` теперь проверяют это сами (`tools/toolchain.sh`) и печатают объяснение
вместо ошибки про `-Zjson-target-spec`.
