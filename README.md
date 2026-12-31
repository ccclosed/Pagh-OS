<h1 align="center">pagh</h1>

<p align="center">
  Небольшое 64-битное ядро ОС на Rust: ext2 + WAL, свой стек TCP/IP, framebuffer-GUI,
  Linux-compat и гибридный IPC. Загружается на реальном UEFI через Limine.
</p>

---

## Что уже работает

- **Загрузка:** Limine/UEFI → framebuffer-консоль 1280×800, цвета, статус-строка.
- **Shell:** редактирование, история, completion, прокрутка, `ls`/`tree`/`chmod`/`df`/
  `free`/`ps`/`ifconfig`, файловые операции ext2, `selftest`.
  Отдельный экспериментальный [`pagh-sh`](rust-apps/pagh-sh/README.md) работает
  в userspace: PATH, запуск/ожидание программы, `cd`/`pwd`/`exit`/`help`;
  включается вручную, без PTY и без замены загрузочной консоли.
  [`pagh-coreutils`](rust-apps/pagh-coreutils/README.md) добавляет opt-in внешние
  `ls`/`cat`/`echo`/`mkdir`/`touch`/`rm`/`cp`/`mv` для `pagh-sh` и PATH;
  встроенные команды ядра остаются, автоматической установки пока нет.
- **GUI:** мышью управляемые `nano+`, `settings` (темы, обои) в ядре; вариант B
  отдаёт экран userspace-композитору (`pagh-desktop`/`pagh-files`/`pagh-terminal` по
  `/dev/fb0`, `/dev/input/event0`, `memfd` + `SCM_RIGHTS`) — см. [`docs/desktop-b.md`](docs/desktop-b.md).
- **Хранилище:** ext2-совместимая read/write ФС с журналом WAL на virtio-blk/NVMe/RAM-диске;
  FAT32/vfat, ISO9660 и exFAT подключаются как read-only ФС первого этапа.
- **Терминал** принимает UTF-8 при вставке в shell и выводит текст в VT. Широкие символы
  занимают две клетки. Составные графемы пока не поддерживаются.
- **Сеть:** TCP/IP поверх e1000 или USB-RNDIS: DHCP/ARP/TCP/UDP, `/proc/net/dev`, `SIOCGIF*`.
  `sendmmsg` для парных DNS-запросов glibc поддерживает UDP без ancillary data.
- **Процессы:** вытесняющий планировщик ~1 кГц, ring-3 процессы, `SYSCALL`/`int 0x80`,
  `clone` и прямой `fork(2)` с copy-on-write.
- **Linux-userland:** статические ELF и Debian-пакеты (`ppkg update/install` по HTTPS/TLS
  с OpenPGP-проверкой, CPython, `nvim`), сигналы, job control, procfs,
  `close_range(2)` с `CLOEXEC`/`UNSHARE` (разделение таблицы при `CLONE_FILES`).
- **Пакетный менеджер в userspace:** `ppkg`, HTTP/TLS, OpenPGP, парсеры и
  декомпрессоры выполняются в ring 3; обычная сборка ядра их не включает.
  Конфигурация и проверенный индекс сохраняются между запусками. См.
  [`docs/ppkg-userspace.md`](docs/ppkg-userspace.md).
- **Гибридный IPC:** схемы как capability (`NAME:NUMBER` через namespace), SQE/CQE,
  zero-copy `capture_user` страниц клиента в сервера, пиннинг с отложенным освобождением,
  fmap с разделением кадров.

### Read-only USB storage (Phase 1)

Ядро принимает USB mass-storage source в виде `usbN` или `usbNpM` и монтирует его в
`/<source>` (например, `usb0p1` → `/usb0p1`). Для ext2 `mount(2)` получает `flags=0`;
для `vfat`/FAT32, `iso9660` и `exfat` обязательно передаётся ровно
`flags=1` (`MS_RDONLY`). Shell-команда `mount` пока остаётся заглушкой; низкоуровневую
проверку USB-устройства выполняет `tools/usb_probe.c`.

Новые драйверы дают чтение через VFS, сообщают read-only состояние узла и magic ФС,
а операции изменения возвращают `VfsError::ReadOnly`. Для этого этапа не заявляются
запись в эти ФС, ext4, аппаратный CD-ROM или ранняя автоматическая загрузка с USB.

Демо-образ: [2.24.0-demo](https://github.com/ccclosed/Pagh-OS/releases/tag/2.24.0-demo)
(Pre-release; `tar xzf pagh-demo-x86_64.tar.gz && cd pagh-demo-x86_64 && ./run.sh`,
нужны `qemu-system-x86_64` + OVMF). Запись: [`docs/demo.mp4`](docs/demo.mp4).

---

## Сборка и запуск

Нужны **Rust nightly с `rust-src`** (запинен в `rust-toolchain.toml`), **QEMU** и **OVMF**;
Limine скачивается автоматически в `limine/` через `tools/limine.py`.

```sh
git clone https://github.com/ccclosed/Pagh-OS && cd Pagh-OS
./build.sh                          # debug-сборка + линковка
./build.sh --release --stage        # release + staging ESP
./run.sh --release                  # собрать, застейджить и загрузить в QEMU
./run.sh --headless                 # QEMU только с serial
```

Кроссплатформенно (Windows/Linux) — один драйвер:
`python tools/build.py build|stage|run [--release]`.
`OVMF.fd` кладётся в корень репозитория или задаётся `OVMF=`; `disk.img` создаётся сам.
Выход из QEMU: `Ctrl-A`, затем `X`.

---

## Архитектура

- `src/` — ядро (`pagh`, `staticlib`, target `x86_64-unknown-none`): `arch`
  (CPU + Linux-compat), `drivers`, `fs` (ext2 + WAL и read-only FAT32/ISO9660/exFAT),
  `memory` (PMM/VMM/heap),
  `net`, `pkg` (apt), `shell`, `task`, `vfs`, `ipc`, `sync`, `security`, `debug`.
- `host-tests/` — proptest-набор на хосте для чистой логики, общей с ядром через `#[path]`.
- `crates/` — общие библиотеки userspace: HTTP/TLS, пакетный менеджер и
  [декодер PNG](crates/pagh-png/README.md) для Files и композитора.
- `tools/` — сборщик, in-guest E2E-харнесс (`e2e.py`), генераторы и проверки.
- `rust-apps/` — userspace-приложения варианта B; `docs/` и `AGENTS.md` — документация.

Полная раскладка и инварианты — в [`AGENTS.md`](AGENTS.md), README подсистем лежат рядом
с их кодом.

---

## Тестирование

- In-QEMU: команда `selftest` в shell прогоняет реестр свойств/регрессий ядра и печатает
  машиночитаемый вердикт `SELFTEST SUMMARY: N routines, M failed checks, K skipped`.
- Host: `cd host-tests && cargo test` (или `python tools/host_tests.py`) — нумерованные
  свойства `p01`–`p74` и именованные модули на `proptest`.
- E2E: `python tools/e2e.py selftest|shell|usb|…` управляет гостем через QEMU monitor.
- **Компиляция внутри Pagh:** `python3 tools/e2e.py rustc` запускает Linux-версии
  `rustc`, Cargo и `rust-lld` в госте, компилирует программу и проверяет её вывод.
  `--kernel` запускает в госте офлайн-сборку release-ядра с чистым `target/`,
  включая `core`, `alloc` и зависимости. Хост извлекает `pagh.elf` и повторно
  запускает QEMU для проверки BOOTID и `selftest`. Компилятор и Cargo поставляются
  готовыми. Подготовка образа и замер времени — [в справочнике](tools/README.md#rustc).

---

## Ограничения сборки

Нативный OpenCode остаётся на этапе bring-up. В QEMU/KVM проверены сетевая
установка **2.7.0** командой `curl -fsSL https://opencode.ai/v2/install | bash`
и `--version`/`--help` после повторной загрузки того же диска (4 ГиБ RAM,
подготовленный Debian-userland). Установщик не настроил PATH.
Отдельно на **2.6.6** проверены TUI, мышь и восстановление сессии SQLite после
перезагрузки. Запрос к внешней модели в эти тесты не входит.
ext2 кэширует имена, отсутствующие записи и inode в пределах одного монтирования.
Linux ELF и интерпретатор получают приватные страницы по обращению. При первом
запуске ядро читает файл целиком; ext2 хранит до восьми снимков (в сумме до 320 МиБ).
Лимит ELF остаётся 320 МиБ. Причины исправлений, регрессии, serial-доказательства
и ограничения — [`docs/opencode-native.md`](docs/opencode-native.md).

Обязательны и сохраняются по всей кодовой базе:

- `#![no_std]`, `panic = "abort"` (dev и release).
- Кастомный target `x86_64-unknown-none.json`, `build-std = [core, compiler_builtins, alloc]`.
- Limine-запросы в секции `.requests`; higher-half база `0xffffffff80000000` (`linker.ld`).
- Frame pointers включены (`-Cforce-frame-pointers=yes`) для panic-стектрейса.
- Ядро **soft-float** (`"rustc-abi": "softfloat"`): SSE/AVX выключены в спецификации
  target, сисколлы и переключения контекста не трогают пользовательские XMM/MXCSR.

Ключевые зависимости: `acpi` (MADT), `good_memory_allocator` (куча ядра), `virtio-drivers`,
`embedded-tls` (TLS 1.3, свой fail-closed верификатор), `miniz_oxide`/`xz4rust`/`ruzstd`
(`.deb` и индекс), `proptest` (host). TCP/IP и e1000 — собственный код (`src/net`,
`src/drivers/e1000.rs`).

---

## Участие, ветки, лицензия

- [`CONTRIBUTING.md`](CONTRIBUTING.md) / [`docs/CONTRIBUTING.en.md`](docs/CONTRIBUTING.en.md);
  шаблоны issue и PR — в `.github/`.
- `main` — стабильная, `dev` — интеграционная; feature/fix-PR целятся в `dev`
  ([`BRANCHING.md`](BRANCHING.md), [`RELEASING.md`](RELEASING.md)).
- Модель безопасности и честные границы: [`SECURITY.md`](SECURITY.md).
- MIT ([`LICENSE`](LICENSE)); `rust-apps/tinygl` содержит TinyGL 0.4.1 (MIT) —
  см. `rust-apps/tinygl/THIRD_PARTY_NOTICES.md`.
