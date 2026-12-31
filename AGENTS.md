# AGENTS.md — руководство для AI-агентов (и людей), работающих над pagh

Небольшое 64-битное ядро ОС на Rust (`#![no_std]`), загружаемое через Limine на UEFI и
работающее под QEMU/OVMF. Написано AI под надзором человека — прочитайте этот файл до того,
как трогать код: здесь перечислены команды, которые обязаны проходить, и инварианты, которые
легко сломать молча.

## Авторитетная документация

Читайте в этом порядке; не полагайтесь на память вместо этих файлов:

| Файл | Содержимое |
|---|---|
| `README.md` | Архитектура, возможности, сборка/запуск, честные ограничения |
| `src/README.md` | Карта корня крейта, точная последовательность загрузки (порядок фаз важен) |
| `src/<subsystem>/README.md` | Design-доки подсистем — **each folder documents itself**; обновляйте README при изменении дизайна |
| `CONTRIBUTING.md` | Руководство для контрибьюторов (RU) |
| `tools/README.md` | Справочник по сборке/тестам/E2E-инструментам |

## Commands (all six must be green before you push)

```sh
cargo fmt --all -- --check                  # formatting gate
python3 tools/build.py build                # debug kernel + link (CI parity)
python3 tools/build.py build --release      # release kernel + link
python3 tools/host_tests.py                 # host property tests (or: cd host-tests && cargo test)
python3 tools/check_safety.py               # unsafe-policy gate
python3 tools/check_agents_md.py            # the claims in this file vs the tree
```

CI (`.github/workflows/ci.yml`) запускает ровно эти шесть, по одному job на каждую. Арбитр —
CI: локальный зелёный необходим, но недостаточен. Блок — это *множество*, а не пожелание:
`tools/check_agents_md.py` сравнивает его с шагами `run:` workflow в обе стороны, поэтому
гейт, который CI запускает, а блок не упоминает (или наоборот), валит проверку. Для более
быстрого внутреннего цикла `cargo build` собирает только debug-библиотеку;
`tools/build.py build` дополнительно линкует, а `tools/build.py stage` пишет загрузочный ESP
для QEMU. Чтобы увидеть, как claim-гейт доказывает сам себя, запустите его с `--probe`: он
ломает каждый класс утверждений в scratch-копии и требует находку на каждую поломку.

Ядру нужен запиненный nightly (`rust-toolchain.toml`) с `rust-src` (build-std) и
`rust-lld`; линковка идёт через `linker.ld` в `pagh.elf`. Кроссплатформенно:
`python tools/build.py build|run`; на Linux ещё `./build.sh` / `./run.sh`. `OVMF.fd` и `disk.img` локальны и
git-ignored — никогда их не коммитьте. Загрузчик Limine версионно-агностичен: любое дерево
`limine*/` git-ignored; `tools/limine.py` находит его (или автоматически скачивает
последний бинарный релиз в `limine/`) — не хардкодьте версии Limine в скриптах.

## Canonical entry points

Одна роль — один актуальный путь, который должны использовать CI, доки и свежий checkout.
Компаньон `-legacy` сохраняется для паритета на другой ОС и **не** запускается здесь. Какая
строка актуальна — утверждение о репозитории, а не то, что гейт может вывести из файловой
системы, поэтому это записано, а `tools/check_agents_md.py` проверяет таблицу: каждый путь
существует, у `-legacy`-строки есть канонический аналог, она называет другой файл и говорит,
почему она legacy.

```text
kernel-build      -> tools/build.py          # builder: cargo + linker; `stage` writes the ESP
kernel-run        -> run.sh                  # Linux/QEMU launcher (build.sh = toolchain guard)
kernel-e2e        -> tools/e2e.py            # in-guest E2E driver (Linux/CI, no pwsh)
kernel-e2e-legacy -> tools/e2e_*.ps1         # Windows-only legacy harnesses (need pwsh), same scenarios
```

## Раскладка репозитория

- `src/` — ядро (крейт `pagh`, `staticlib`, target `x86_64-unknown-none`). Подсистемы:
  `arch` (CPU + слой Linux-compat в `arch/x86_64/linux/`), `drivers`, `fs` (ext2 + WAL),
  `memory` (PMM/VMM/heap), `net` (собственный стек TCP/IP, без smoltcp), `pkg` (apt),
  `shell`, `task`, `vfs`, `sync`, `security`, `debug`, плюс корневые модули (`boot.rs`,
  `log.rs`, `provision.rs`, `test.rs`, `selftest_lx.rs`).
- `host-tests/` — proptest-крейт, **excluded from the kernel workspace** (bare-metal vs host
  targets). Чистые исходники ядра подключаются напрямую через `#[path]` — тесты исполняют
  те же файлы, которые компилирует ядро.
- Зависимости идут с crates.io (vendored-копии в дереве нет). Крейты сжатия/TLS запинены
  точно (`miniz_oxide`, `ruzstd`, `xz4rust`, `embedded-tls`) с `default-features = false`
  — не «обновляйте» и не включайте фичи обратно; no_std-сборка сломается.
  `sha2`/`aes`/`polyval` собираются soft-бэкендами (`.cargo/config.toml`): ядро
  soft-float и не сохраняет XMM, поэтому x86 SIMD в ядре недопустим (и target с
  выключенным SSE его не кодирует).
  - Рукопожатие без `Certificate`/`CertificateVerify` отклоняется и без локального патча
    `embedded-tls`: userspace-клиент требует отдельный флаг успешной аутентификации
    каждого соединения (`crates/pagh-http/src/tls.rs`). Reference `https_get`
    проверяет сдвиг `VERIFIED_HANDSHAKES` (`src/net/tls.rs`).

## Жёсткие инварианты (их нарушение выглядит как «аппаратный» баг)

1. **Контракты asm-ABI несущие.** `SavedRegs` (`arch/x86_64/linux/regs.rs`) повторяет
   порядок push в `int80_stub`/`syscall_entry` (`syscall.rs`): 15 GPR, `rax` по смещению
   112 и per-task **слот user-RSP по `+120`** (читается/пишется `execve`, `clone`,
   доставкой сигналов). У `task/switch.rs::irq32_stub` своя раскладка кадра, побайтово
   проверяемая в `src/test.rs`. Никогда не переставляйте и не добавляйте Rust-смещение без
   обновления asm.
2. **Compat ⇒ вход через `syscall`.** Linux Compat_Processes входят в сисколлы только через
   `syscall_entry`; на этом пути сохранённые `rcx` = user RIP, `r11` = user RFLAGS, а слот
   `+120` = user RSP. Код, полагающийся на это (execve, clone, сигналы), корректен *именно
   поэтому*; compat-процесс, входящий через `int 0x80`, это сломает — не добавляйте такой.
3. **Один CPU, спинлоки маскируют IF.** Спинлок ядра выключает прерывания, пока удерживается,
   поэтому обработчик IRQ, берущий тот же лок, не может задеадлочить — но не-IRQ-контекст
   никогда не должен брать лок дважды (нереентерабельность). Реестр compat дополнительно
   охраняется счётчиком глубины реентерабельности (`compat_lock_held`); путь page fault его
   проверяет.
4. **Никогда не держите `COMPAT_STATES` (реестр compat) через блокирующую работу** — извлеките
   нужное под локом, отпустите, сделайте блокирующий I/O, перехватите лок для коммита
   (паттерн — в `io_sys.rs`).
5. **`ticks()` продвигается только с включёнными прерываниями.** Настоящий сисколл входит с
   замаскированным IF (SFMASK / interrupt gate), и `linux_dispatch` размаскирует его на время
   обработчика — но только когда вызывающий передаёт ненулевой `reentry_allowed`, что делают
   две входные заглушки и не должен делать boot-time selftest (прямой вызов в
   не-планируемом boot-потоке). `hlt`-сон с замаскированным IF спит вечно.
6. **`create_user_process`/пути spawn идут под `without_interrupts`** — тик таймера,
   наблюдающий недостроенный CR3, портит планирование.
7. **Порядок загрузки в `boot.rs` хрупок**: `enable_sse()` первым (x86-interrupt prologues
   испускают `movaps`; Limine передаёт управление с OSFXSR=0), ext2 монтируется до включения
   прерываний, перечислению virtio нужна куча.
8. **`panic = "abort"`**: panic где угодно убивает машину. In-QEMU selftests (`src/test.rs`)
   используют `assert_kernel!` (печать + продолжение) и обязаны восстанавливать всё
   состояние, которое трогают (PMM, кучу, IF, VFS). Проверки `selftest_lx` печатают
   `LXSELFTEST <name> PASS/FAIL` и возвращаются.
9. **Фича-гейты**: `default = ["network_packages"]` разрешает launcher userspace `ppkg`;
   пакетные/TLS-модули ядра требуют явный `kernel_pkg_reference`. Harness'ы `lx_selftest` /
   `lx_livetest` / `lx_bigindex` / `lx_tlsbig` должны оставаться скомпилированными-out (и не
   менять загрузку), когда не включены. TLS fail-closed: рукопожатие прерывается, если
   цепочка не валидируется против закоммиченного CA-бандла, SAN не авторизует хост, clock
   gate не проходит или подпись `CertificateVerify` не сходится. `apt` также проверяет то,
   что ставит: `InRelease`/`Release.gpg` против запиненного keyring'а Debian, затем дайджест
   **и** размер `Packages` из подписанного `Release`, затем дайджест **и** размер каждого
   `.deb` из подписанного индекса; что остаётся непроверенным (распространение отзыва,
   replay целой старой тройки на suite'ах без `Valid-Until`, команда `pkg` без индекса),
   названо в `SECURITY.md`.
10. **Unsafe policy**: every `unsafe {` in `src/security/`,
    `arch/x86_64/linux/mod.rs`, `memory/vmm.rs`, `net/tls.rs`, `pkg/apt.rs`
    needs a `SAFETY:` comment within the previous 6 lines
    (`tools/check_safety.py` enforces; the rest of the kernel follows the
    same style voluntarily — keep it).
11. **Учётные данные — состояние слоя сисколлов, никогда не политика VFS.**
    `CompatState::creds` (`src/task/compat.rs`) — единственный владелец шести ids процесса;
    стартует как `Creds::ROOT`, наследуется `fork`/`clone`, а успешный `execve` применяет
    `S_ISUID`/`S_ISGID` (`Creds::exec_setid`, как `bprm_fill_uid()` в Linux): `euid`/`egid`
    и соответствующие saved id берутся у владельца образа, real id и дополнительные
    группы не меняются, неудачный exec ids не трогает. Чистые решения живут в
    `src/arch/x86_64/linux/cred.rs` (host-свойства P56/P61). Инварианты:
    * `VfsNode` несёт только метаданные (`mode`/`owner`/`set_mode`/`set_owner`). Никогда не
      добавляйте проверку учётных данных внутрь реализации `VfsNode` — boot provisioning,
      установщик пакетов и shell вызывают VFS напрямую и должны работать без идентичности.
    * root обходит **чтение и запись**, но никогда **исполнение**: режим без бита `0o111` не
      исполняем даже для root. Не «исправляйте» исполняемый `0644`, спецкейсом для root.
    * новый сисколл следует трёхправному контракту `abi.rs` (константа nr, ветка dispatch,
      `SUPPORTED_SYSCALLS` + независимый литерал `EXPECTED`). Путевые сисколлы используют
      `check_node_access`/`check_dir_mutation`; изменения ids идут через метод перехода
      `Creds`, никогда не по полям в обработчике.
    Контракт и точный список пробелов: `docs/security-model.md`.
12. **`inputd` — единственный диспетчер физического ввода.** Производители (PS/2 IRQ1/IRQ12,
    USB HID) только кладут элемент в кольцо `src/drivers/input_ring.rs`; доставляет его ровно
    поток `inputd` (`src/drivers/inputd.rs`), который зовёт `ps2_kbd::deliver_physical` и
    раскладывает байт в `/dev/input/event0`, shell-кольцо и сборщик `ps2_mouse`. Поэтому
    dedup-правило `vtinput` (и проверка «клиент уже владеет клавиатурой») живёт в одном месте и
    в одном потоке: IRQ-контекст не зовёт потребителей, иначе символ приходит дважды — двойное
    эхо, два элемента истории, повтор команды. Дренаж сериализован спинлоком (маскирует `IF`):
    элемент доставляется один раз и в порядке поступления, переполнение кольца (256) отвергает
    **новый** элемент и считается в `dropped` (вытеснение старого разорвало бы пару
    make/break). Boot-меню идёт до потоков и с выключенными прерываниями, поэтому дренирует
    очередь синхронно после `xhci::poll()`. Один CPU — один `inputd`; SMP не заявляется, и
    per-CPU очередей здесь быть не должно. Host-свойство — P66.
13. **`FS.base` пишется на каждой активации задачи: значение compat-состояния или 0.**
    `activate_task` (`src/task/scheduler.rs`) обязан выставлять регистр при **каждом**
    переключении. Пропуск (прежнее поведение: «пишем только когда у задачи есть compat-состояние»)
    оставляет задаче без compat-состояния — kernel-потоку, нативной ring-3 задаче, потоку после
    `finish_compat_exit` — 32-ТиБ `FS.base` предыдущей compat-задачи, и первое обращение musl к
    errno/TLS через `%fs:0` уходит в чужое (или уже снятое) адресное пространство: на реальном
    железе это `[EXC #14] addr=FS.base+0` с `RIP=__errno_location`. Idle пропускается: ring-3
    кода и `%fs`-относительных инструкций в ядре нет.
14. **Двойной клик синтезирует клиент, а не PDP/1.** Протокол несёт отдельные press/release;
    `pagh-ui::client` (`rust-apps/pagh-ui/src/client.rs`) склеивает пару: второй press **левой**
    кнопки не позже `DOUBLE_CLICK_INTERVAL` (400 мс) после первого и не дальше
    `DOUBLE_CLICK_SLOP` (4 px по каждой оси) — это `Click::Double`, а третий press начинает
    новую пару (тройного клика нет). Сервер о двойном клике не знает, поэтому приложение,
    которое его не обрабатывает, честно видит два обычных клика; менять числа или переносить
    синтез в протокол — ломать оба клиента (`pagh-files`, `pagh-terminal`) и золотые кадры.
15. **Обычный запуск desktop — только через `--launch-target`.** Композитор не угадывает
    приложение: без цели PDP/1 `launch` (type 13) отвечает `ERR_UNSUPPORTED`, а подсказка
    называет `--launch-target APP=PROGRAM[|ARG…]`. Обычный носитель несёт `/mnt/etc/autorun`
    (`tools/mkimage.py --autorun` ставит рецепт `rust-apps/pagh-desktop/desktop-autorun`) с
    реальными целями `files=`/`terminal=`. Демо-клиент `pagh-desktop-demo` и флаги
    `--spawn-demo`/`--demo-window` — **только тестовые** (`tools/e2e.py desktop --legacy-demo`)
    и в рецепт не попадают: демо-фолбэк не является обычным путём запуска.
16. **TinyGL: один `Context` на процесс и плотный буфер.** `rust-apps/tinygl` держит upstream
    `gl_ctx` глобальным, поэтому второй живой `Context` — `FbError::ContextAlreadyLive`, а не
    «второй контекст». Поверхность принимается только плотной: `width % 4 == 0`,
    `pixels.len() == width * height` (то есть `stride == width * 4`; TinyGL не выражает
    паддинг), сторона `1..=4096` (`MAX_SURFACE_DIM` совпадает с пределом композитора), а
    `resize` разрешён лишь в площадь не больше исходной ёмкости буфера — рост требует нового
    `Surface`/`Context`. Ошибки валидации — наши `FbError` **до** входа в C: upstream на
    невалидном входе уходит в `gl_fatal_error` = `exit(1)` или C-`assert`. Static-pie-гейт —
    `INTERP` пуст (`tinygl-probe --check-interp`).

## Философия тестирования

- **Чистая логика → host property tests.** Модуль должен оставаться `core`(+`alloc`)-only,
  чтобы его можно было `#[path]`-подключить в `host-tests/src/lib.rs` и покрыть файлом
  свойств `properties/pNN.rs`. Если изменение трогает такой модуль (`abi`, `errno`,
  `validate`, `io`, `wire`, `deb`, `tar`, `apt_index`, `signal_frame`, `cred`, …),
  расширьте/поправьте свойство; список `supported_set_is_exact` в `#[cfg(test)]` внутри
  `abi.rs` должен совпадать с `is_supported`.
- **Состояние ядра → in-QEMU selftests** (`src/test.rs`, запуск через shell-команду
  `selftest`; неразрушающие, детерминированные XorShift-сиды). `selftest 2` прогоняет набор
  дважды за загрузку и печатает вердикт `SELFTEST IDEMPOTENCY: …` плюс ledger каждого прохода
  `[selftest] PMM hygiene: free frames … -> …`: рутина, удерживающая PMM-кадры (или любое
  другое состояние ядра), делает проходы расходящимися — так нашли ELF-fuzz-рутину,
  вычерпывавшую весь пул.
- **Linux-compat end-to-end → `selftest_lx`** (фича-гейтед harness'ы) плюс гостевой драйвер
  `tools/e2e.py` (режимы `selftest`, `local-mirror`, `live-update`, `bigindex`, `shell` и
  остальные — актуальный список и флаги в `tools/README.md`):
  локальный mini-repo, живой `ppkg update`, bigindex-репро, многомегабайтный TLS-поток через
  `lx_tlsbig`. Harness'ы `tools/e2e_*.ps1` — Windows-only legacy-эквиваленты тех же
  сценариев, см. *Canonical entry points*; новая работа идёт в `tools/e2e.py` (Linux и CI
  могут его запускать).
- Регрессионный фикс без теста не сделан. Новый чистый модуль без свойства — подозрителен.

## Соглашения

- Doc-комментарии несут дизайн: ABI-контракты, теги требований (R-номера), SAFETY-заметки.
  Сохраняйте плотность соседнего кода; меняя поведение, меняйте комментарий в том же коммите.
- Обновляйте README подсистемы (и списки ограничений корневого `README.md`), когда меняется
  поведение — устаревшие доки здесь считаются багами.
- Коммиты: `area: imperative summary` (`kernel:`, `linux:`, `net:`, `fs:`, `fix:`, `docs:`,
  `ci:`), тело объясняет *почему* и *что сломается без этого*.
- Работайте в feature-ветках → PR; мержите только с зелёным CI. Stacked PR допустимы
  (ответвляйтесь от более ранней feature-ветки, затем ретаргетьте, когда она смержится).
- **Сразу после слияния PR удаляйте его ветку (remote и local) и ретаргетьте любые stacked
  PR на `main`.** Оставшаяся смерженная ветка — ловушка: следующий stacked PR всё ещё
  по умолчанию берёт её как base, и слияние уходит в ветку вместо `main` — main молча
  теряет работу, пока ветка выглядит готовой (именно так PR #27 изначально обошёл `main`).
- Поверхность shell/регрессий — serial-лог: диагностика использует маркеры `[WATCHDOG]`,
  `[DIAG]`, `LXSELFTEST`, `[EXC #N]`, `[BOOTID]` — E2E-ассерты грепают их; не переименовывайте
  их необдуманно. `[BOOTID]` — доказательство boot identity (`tools/e2e.py` патчит его
  placeholder внутри staged ELF и требует тег прогона обратно на serial — см.
  `tools/e2e_boot_integrity.md`); удаление или переформатирование молча делает каждый
  E2E-вердикт неопровержимым.

## Версионирование

Semver `MAJOR.MINOR.PATCH` — именно в этом стандартном порядке (major, *затем* minor,
*затем* patch). Единственный источник — `Cargo.toml [package].version`; она попадает в
`/mnt/etc/pagh-release` и motd через `env!("CARGO_PKG_VERSION")` (`provision.rs`), поэтому
устаревшая версия видна пользователю при загрузке.

**Ветки и релизные каналы.** `main` — стабильная ветка; `dev` — экспериментальная
интеграционная и несёт версию *следующего* релиза. Feature- и fix-PR целятся в `dev` (CI
зелёный до слияния); стабилизация релиза сливает `dev` в `main` через `--no-ff`, без
изменений кода помимо релизных метаданных. Release candidates приходят только из `dev` и
только как `vX.Y.Z-rc.N` (канала `-pre.N` нет); стабильные релизы тегируются `vX.Y.Z` из
`main`, а старые голые числовые теги репозитория остаются историей. **Demo-канал — третий и
нестабильный: demo-релиз (тег содержит `-demo`, как `2.24.0-demo`, ИЛИ образ, собранный из
ветки `integration/demo`) ОБЯЗАН быть помечен GitHub Pre-release (`prerelease: true`) и
никогда не Latest/production-ready — Latest остаётся только за stable `vX.Y.Z` из `main`.**
`.github/workflows/release.yml` demo-теги не публикует (его format guard принимает только
`vX.Y.Z` и `vX.Y.Z-rc.N`), поэтому demo-релиз создаётся вручную, и `--prerelease` в
`gh release create` — обязательный шаг; чек-лист — в `RELEASING.md`. Hotfix ограничен
critical/high verified security finding или регрессией, блокирующей релиз, в выпущенной
версии: ответвляется от `main`, тегируется сразу в stable **без** RC и сливается обратно в
`dev` через `--no-ff`. Строка версии `main` ниже описывает только stable-релиз — `dev` её
никогда не переписывает (dev-онли bump заявляет свою версию в `currently reads` ниже).
`.github/workflows/release.yml` отвергает stable-тег, недостижимый из `main`; тег `-rc.N`,
недостижимый из `dev` или уже находящийся на `main`; любой другой суффикс; и тег, чья
базовая версия расходится с `Cargo.toml`. К релизу прикладываются релизное ядро
(`pagh-vTAG.elf`, с `.sha256`) и архив исходников с контрольной суммой. Полная модель — в
`BRANCHING.md`, операционный чек-лист — в `RELEASING.md`.

- **MAJOR** — образные поломки: изменения on-disk/boot-формата, удалённые семейства
  сисколлов, несовместимые ожидания userland. Редко; последним был 2.0.0 (собственный стек
  TCP/IP + e1000 вместо smoltcp + virtio-net).
- **MINOR** — новые видимые пользователю фичи или изменения поведения, даже полностью
  обратно совместимые. Прецедент: `release 1.1.0: the tick-rate change is a feature
  (behavior change), so minor bump, not patch`. Bump идёт в том же PR (или финальном
  коммите stacked-серии), который выпускает фичу, — не когда-нибудь потом. (tags
  2.3.0 → 2.4.0 → 2.4.1 → 2.4.2 → 2.5.0, each with a GitHub release); `Cargo.toml` —
  источник истины. Версия поднимается один раз для готовящегося релиза: если `dev`
  уже несёт следующий неопубликованный MINOR, новые фичи входят в него без нового
  bump. Номер следующего MINOR открывается после выпуска текущего либо по явному
  решению мейнтейнера вынести работу в отдельный релиз. Ещё не смерженная ветка
  не должна описываться как уже выпущенный релиз.
- **PATCH** — фиксы, диагностика, доки, тулинг, обновления зависимостей без
  изменения поведения. Docs-only коммиты (этот файл, README'шки) версию не бампают.

**Текущие версии и недавняя история.** **Версия для `dev` в этой ветке currently reads 2.26.0** —
в разработке. Самосборка ядра в офлайн-госте: `python3 tools/e2e.py rustc --kernel`.
Подготовка образа, ограничения и замеры — `tools/README.md` § rustc.

**`main` reads 2.25.0** — stable-релиз `v2.25.0` (PR #208) с гибридным IPC.
Перенос `ppkg` и HTTP/TLS в userspace вошёл в тот же релиз
(`rust-apps/ppkg`, `crates/pagh-pkg-core`,
`crates/pagh-http`). Обычное ядро запускает `/mnt/usr/bin/ppkg` в ring 3;
reference-конвейер ядра доступен только через `kernel_pkg_reference` для старых
`lx_*`-харнессов. Boot staging несёт ELF отдельным Limine-модулем; provisioning
устанавливает его только при отсутствии исполняемого файла. Подробности и команды
приёмки — `docs/ppkg-userspace.md`.
Релиз также включает read-only FAT32/exFAT/ISO9660, опциональные `pagh-sh` и
`pagh-coreutils`, пайплайны в загрузочной консоли и Linux syscall `fork`,
`close_range`, UDP `sendmmsg`. QEMU-приёмка OpenCode проверяет установку 2.7.0
по HTTPS и запуск после перезагрузки, а для 2.6.6 — мышь и восстановление сессии
SQLite. Workflow публикует ядро и отдельный production ELF `ppkg` одного тега.
**Предыдущий stable-релиз `v2.24.0`** (2026-11-20). `dev` был слит в `main`
через `--no-ff` (PR #146) на 2.24.0, после чего копил следующий релиз, пока bump не сделан в PR,
который его выпускает. `main` до этого читал 2.22.9 — hotfix раунда 4: read-only out-указатель
сисколла больше не вешает CPU, FPU/SSE изолированы между
процессами, установщик не разворачивает чужие pre-existing symlink'и, `SFMASK` как в
Linux, fd-таблица ограничена на всех путях. До него 2.22.8 — перевод комментариев и
документации на русский; 2.22.7 — USB-клавиатура/мышь на реальном xHCI (boot-протокол,
neutral-записи PORTSC, hub-тайминги, исправленный wrap кольца передач), плюс закрытые на
`dev` три x86-находки раунда 3; до него 2.22.6 закрыл класс machine-kill на CPU-исключениях ring 3,
неограниченную аллокацию `fcntl(F_DUPFD)` и самодеадлок epoll/signalfd, плюс обход
installer spelling-split;
до него раунд 2: 2.22.4 закрыл use-after-free владения fork-COW кадрами,
2.22.5 — обход confinement установщика через hardlink-алиас; ещё раньше
2026-11-13 audit-пакеты: 2.22.0 закрыл пути ring3-to-ring0, 2.22.1 ограничил установщик
пакетов, 2.22.2 ужесточил VFS/ext2, 2.22.3 закрыл класс user-buffer TOCTOU.

**`dev`** (2.24.0) — desktop-вариант B: kernel-примитивы userspace-композитора.
`/dev/fb0` — Limine scanout: `open`/`mmap(MAP_SHARED)` забирают экран (kernel
console flush останавливается, serial-логи идут), `FBIOGET_VSCREENINFO`
(0x4600)/`FBIOGET_FSCREENINFO` (0x4602) отдают точные `fb_var/fix_screeninfo`
(160/80 байт, сверено с Linux UAPI); fb-листья помечены MMIO-битом и никогда не
возвращаются в PMM. `memfd_create` + `ftruncate` (76/77) + `mmap(MAP_SHARED)`:
общие физические страницы одного файла в нескольких отображениях, `fork`
разделяет их без COW, `munmap`/exit отпускают ссылку, кадр живёт пока его держит
файл или другое отображение; `MAP_SHARED` не-memfd — честный `EINVAL`.
`/dev/input/event0` — evdev-подобный поток 24-байтных `input_event` (timeval,
EV_KEY/EV_REL/EV_SYN) из PS/2 и USB HID, blocking/`O_NONBLOCK`/`poll`/`select`,
кольцо 256 событий; ввод дублируется, поэтому shell-stdin и `/dev/stdin` не
ломаются. `sendmsg`/`recvmsg` (46/47) несут `SOL_SOCKET`/`SCM_RIGHTS`: клиент
передаёт композитору memfd (массив fd, `MSG_CMSG_CLOEXEC`, `MSG_CTRUNC`,
`EINVAL`/`ENOBUFS`/`EBADF`); получатель получает dup в свою таблицу, отправитель
свой дескриптор сохраняет. ABI и ограничения — `docs/desktop-b.md`. Проверка:
host-тесты ABI (`fb_abi`, `input_event`, `cmsg`) + шесть in-QEMU routine
`desktop-b::*` (fb ioctl/mmap/пиксель, event0 read/poll, memfd coherence,
MAP_SHARED после fork, SCM_RIGHTS fd passing, SCM_RIGHTS truncation/errors).
Пробелы: DMA-BUF/GPU, Wayland, EV_ABS/touch, fb modeset.

**`dev` после stable `v2.24.0`** (версия та же, bump не делался — эти изменения тоже состояние `dev`):
`inputd`/`netd` — диспетчер физического ввода вынесен в kernel-поток (`ps` печатает `[inputd]`,
`[netd]`); `FS.base` пишется на каждой активации задачи и равен 0 без compat-состояния;
двойной клик синтезирует клиент `pagh-ui` (400 мс / 4 px), протокол его не несёт; голое имя
программы в shell и `lxrun` ищется по `PATH` (execvp-семантика), а `mount`/`umount` остаются
честными заглушками и после появления `mount(2)`/`umount2(2)` — их зовёт root-композитор, а не
shell; рендер — предкомпонованное кольцо тени окна, widget-damage
со статическим слоем и `opt-level=3` для кода рендера терминала/Files, `row-store`-заливки;
Files подписывает устройства «Системный диск (/)»/«Диск данных (/mnt)»; вендорен TinyGL 0.4.1
(PR1 — build-probe, PR2 — FFI-core, headless: desktop-демо нет); терминальная kernel-сессия
stage 1 — `/dev/vtfb1` + `/dev/vtinput1` (offscreen-экран и ввод сессии,
`docs/terminal-session.md`), привязка окна к ней по умолчанию — открытый PR #147; USB mass
storage S1 (BOT/SCSI, `usbN`/`usbNpM`, `/dev/uevent` v2, `mount(2)`/`umount2(2)`, hot-unplug)
влит в `dev` (PR #170), UX-спека остаётся веткой, автоматического e2e и host-свойств у S1 нет.

**`dev` 2.25.0 — гибридный IPC, этап S1** (`feat/hybrid-ipc-s1`): новый `core`-only модуль
`src/ipc/` (`mod.rs`, `abi.rs`, `README.md`) без `unsafe` и без подключения к диспетчеру
сисколлов. `#[repr(C)]` `CallerCtx`/`Sqe`/`Cqe`/`MapReq`/`DmaReq`/`IrqReq`, константы
опкодов/флагов, приватный диапазон `SYS_*` с `0x5000` и чистая валидация: неизвестный
опкод/флаг — `EINVAL`, а `tag`/`caller` в `decode_sqe` обнуляются (их назначает ядро через
`bind_caller`). Host-свойство P69 (`host-tests/src/properties/p69.rs`) покрывает round trip,
размеры/выравнивание, отказ на неизвестном и отсутствие паник на произвольных байтах.

**`dev` 2.25.0 — гибридный IPC, этап S2** (`feat/hybrid-ipc-s2`): восемь номеров
`SYS_SCHEME_CREATE`…`SYS_IRQ_ACK` (`0x5000`–`0x5007`) подключены к
`arch/x86_64/linux/abi.rs` (константы `nr::`, `SUPPORTED_SYSCALLS` и независимый
`EXPECTED`-литерал) и к `dispatch_supported`: каждая ветка пока возвращает `-ENOSYS`,
поэтому запрос доходит до безопасной заглушки, а не до чужого обработчика; `wd_sys_name`
называет их `ipc_*`. Для пиннинга чужого адресного пространства добавлен
`memory::vmm::page_flags_in(pml4, virt)` — обход переданного PML4 (не активного CR3) с
эффективными флагами листа, huge pages 2 МиБ/1 ГиБ и `None` на непокрытом или
повреждённом пути; `page_flags` теперь делегирует ему. Чистая половина обхода вынесена
в `core`-only `memory/pte_walk.rs`, host-свойство P70
(`host-tests/src/properties/p70.rs`) фиксирует уровень листа, границы страницы и
`AND`-семантику флагов. Проверка состояния ветки: `python3 tools/host_tests.py` —
926 passed / 0 failed, нумерованные свойства `p01`–`p70`.

**`dev` 2.25.0 — гибридный IPC, этап S3** (`feat/hybrid-ipc-s3`): `CompatState`
публикует физический PML4 процесса в поле `pml4` (0 = не опубликовано), а
`compat::compat_pml4(pid)` — единственный способ найти адресное пространство
клиента по pid: `Tcb.cr3` живёт только в ready/stopped/pending-reap задачах и
пересобирается из RSP ядра на каждом тике. Слот заполняют ровно четыре перехода:
`run_linux_binary` (свежий PML4), `fork_current_compat` (свежий PML4 ребёнка),
`clone_current_compat` (общий PML4 потока, сверенный с активным CR3) и
`exec_linux_image` (PML4 нового образа). Публикуется только ненулевой
выровненный неядерный адрес; невыровненный или ядерный PML4 `compat_pml4`
отвергает, чтобы `capture_user` не пошёл по физическому нулю, а fork не оставил
ребёнку чужое пространство. Чистая политика — `core`-only `src/task/space.rs`,
host-свойство P71 (`host-tests/src/properties/p71.rs`); in-QEMU рутина
`ipc: CompatState publishes the client PML4 (S3)`.

**`dev` 2.25.0 — гибридный IPC, этап S4** (`feat/hybrid-ipc-s4`): `ipc::capture::capture_user`
захватывает диапазон клиента для сервера. По pid находится PML4 (`compat_pml4`), отсутствующие
ленивые страницы `brk`/анонимных `mmap` подпираются временным переключением CR3 на PML4 клиента,
права листа проверяет чистая политика `ipc::pin`, RAM-кадры пиннятся `memory::pin`
(`memory/pin_table.rs`): `pmm::free_frame` откладывает возврат кадра в битмап до последнего
`unpin_frame`, поэтому `munmap`/exit клиента во время вызова не освобождают память под сервером.
Страницы временно мапятся в окно сервера (`CompatState.ipc_window`, `IPC_WINDOW_BASE..IPC_WINDOW_END`,
аллокатор `ipc/window.rs`) с маркером `vmm::IPC_BIT`; невыровненные голова/хвост идут через
bounce-страницу и копируются обратно для записи. `CapturedRange::release` снимает отображения,
отпускает пинны и возвращает VA. `IPC_BIT` не наследуется fork/exec-клонированием, а снос
адресного пространства сервера отпускает пинн, но не освобождает кадр клиента сам. Host-свойства
P72–P74 (`host-tests/src/properties/p72.rs`–`p74.rs`); in-QEMU рутина
`ipc: capture_user pins, maps and releases a client range (S4)`. Проверка ветки:
`python3 tools/host_tests.py` — 940 passed / 0 failed.

**`dev` 2.25.0 — гибридный IPC, этап S5a** (`feat/hybrid-ipc-s5`): объект `Scheme`
(`src/ipc/scheme.rs`) с очередями SQE/CQE и kernel-assigned tag, реестр
`SchemeId → Weak<Scheme>` (схему держит capability-fd, а не глобальная таблица),
`OpenObject::Scheme` в `FdTable` и реальный `SYS_SCHEME_CREATE(flags, out_scheme_id)`:
создаёт схему текущего процесса, кладёт fd и пишет id в пользовательский `out`
(0 — не писать), отвергая ненулевые флаги и невалидный указатель с откатом fd.
`SYS_CALL`, каналы и ожидание CQE остаются на S5b. In-QEMU рутина
`ipc: scheme registry and SYS_SCHEME_CREATE (S5a)`.

**`dev` 2.25.0 — гибридный IPC, этап S5b** (`feat/hybrid-ipc-s5b`): `SYS_CALL` стал
реальным. `scheme::submit` назначает tag/`caller` и ставит SQE в очередь; `flags == 0`
забирает SQE серверу, `recv` захватывает payload и CQE-слот клиента в адресное
пространство сервера и переписывает `args[1]` на серверный указатель;
`CALL_FLAG_RESPOND` пишет CQE в слот клиента и освобождает оба захвата. `READ` даёт
серверу запись с копией обратно при release, `WRITE` — чтение; пустая очередь `EAGAIN`,
неизвестный tag `EINVAL`. In-QEMU рутина
`ipc: SQE/CQE round trip through a scheme (S5b)`.

**`dev` 2.25.0 — гибридный IPC, этап S5c** (`feat/hybrid-ipc-s5c`): клиентская половина
`SYS_CALL`: `CALL_FLAG_SUBMIT` принимает SQE пользователя и блокируется в
`submit_and_wait` до ответа сервера (сон по тикам, без удержания локов). CQE-слот
захватывается сервером в `recv`, поэтому маппинг живёт в его адресном пространстве.
In-QEMU рутина `ipc: client SYS_CALL waits for the server response (S5c)` гоняет
клиента и поток-сервер в разных адресных пространствах.

**`dev` 2.25.0 — гибридный IPC, этап S5d** (`feat/hybrid-ipc-s5d`): namespace схем и
долгоживущий fmap. `SCHEME_CREATE_BIND` привязывает имя (`[A-Za-z0-9_-]{1,64}`) в
`name → SchemeId`; `SYS_OPENAT` маршрутизирует `<name>:<number>` в
`OpenObject::SchemeLocal { scheme, number }`, неизвестный префикс уходит в VFS.
`MMAP_PREP` + ответ `PROVIDE_MMAP` мапит кадры сервера в IPC-окно клиента
(`SHARED_BIT`; MMIO не пиннится), а `munmap` снимает PTE и отпускает только взятую
ссылку, никогда не освобождая кадр сервера. In-QEMU рутины
`ipc: namespace prefix routes NAME:NUMBER to a scheme (S5d)` и
`ipc: fmap shares server pages into the client (S5d)`.

Историческая проверка `dev` (2026-11-21, `origin/dev` = `7e8c4e07`): 850 passed / 0 failed,
нумерованные свойства `p01`–`p67`.

Предыдущая версия `dev`:

**`dev` до 2.24.0** (2.23.0) — USB-тетеринг телефона: нативный RNDIS поверх xHCI.
`drivers/usb_desc.rs` находит communication+CDC Data пару по тройкам
`EF/04/01`, `E0/01/03`, `02/02/FF` (VID:PID не используются), `drivers/xhci.rs`
получил control-OUT с data-стадией, bulk-кольца/контексты и bulk-IN разбор
батча конвертов, `drivers/usb_rndis.rs` — INITIALIZE/QUERY(MAC)/SET filter,
keepalive и ограниченные RX/TX-очереди, `net::link` выбирает e1000 или RNDIS
(позднее появление телефона подхватывается сетевым потоком). DHCP работает
поверх RNDIS; fallback — `192.168.42.21/24`, gw `192.168.42.129`. Проверено в
QEMU без e1000 на `usb-net` (`tools/e2e.py rndis`: MAC, DHCP `10.0.2.15`, ping
`10.0.2.2`, HTTP GET); реальное железо (Xiaomi 2717:ff88) проверяет
пользователь. e1000/HID не изменены. Пробелы: хабы, hot-unplug и interrupt-IN
уведомления RNDIS. Предыдущая версия `dev`:

**`dev` до 2.23.0** (2.22.9) — та же версия, что `main`: hotfix раунда 4 и перевод/чистка комментариев/доков всего дерева;
релиз 2.22.7 до этого включал USB-фиксы; три x86-находки раунда 3, недостаточно серьёзные для hotfix 2.22.6, вошли в
этот релиз (подробности и статус — в `SECURITY.md`). (1) `mprotect`-защиты были совещательными на fork-shared
страницах и частично покрытых `VmRegion`: новый программный бит листа (`RO_BIT`) фиксирует,
что маппинг запрещает запись, поэтому `cow_copy_page` копирует только при записываемом
маппинге, а запись в `mprotect(PROT_READ)` даёт SIGSEGV; `update_region_flags` делит регион,
который span покрывает лишь частично, поэтому `PROT_NONE`-страницы в частично покрытом
маппинге не переподкрепляются лениво на следующем касании. PoC аудита `prot_bypass` умирает
с SIGSEGV, shell жив; обычный COW fork/write и динамически слинкованный glibc-бинарник
(`fastfetch`) работают. (2) crafted ext2-superblock с
`s_inodes_count = s_inodes_per_group = 0xFFFFFFFF` заставлял каждый mount сканировать
`2^32` бит bitmap (28 с boot CPU) и писать фиктивный `s_free_inodes_count`;
`ext2::bounds::validate_group_counts` теперь отвергает невозможные per-group счётчики
(`FsError::Corrupt`, чистый отказ mount) до сканирования, а span сканирования дополнительно
клампится до одного блока bitmap (`clamp_group_span`) с сатурирующими итогами. (3) `execve`
освобождал заменяемое адресное пространство, пока sibling `CLONE_VM`-задача, не находившаяся
в ready queue (припаркованная SIGSTOP в `STOPPED_TASKS`), всё ещё на нём работала — UAF
таблиц страниц в ожидании `SIGCONT`; `scheduler::cr3_referenced_by` теперь смотрит во все три
реестра живых задач (ready, stopped, pending reap) и для `drop_exclusive_user_space`, и для
exit reaper, с чистой host-тестируемой политикой (`src/task/as_refs.rs`), in-QEMU selftest
планировщика и строкой лога `freed=false`, называющей реестр, удержавший пространство.
Сырой `clone`-репро аудита так и не создал второй поток, поэтому импакт находки остаётся
статическим (UAF не продемонстрирован); фикс — инвариант учёта, а не PoC-driven краш.
(4) В той же версии `dev` — исправления USB HID по реальным устройствам (R82HE keyboard
3151:502d, E-Signal LUOM G10 mouse 04d9:a09f): SET_PROTOCOL отправлялся с `wValue=1`, то
есть *report* protocol, хотя комментарий и доки говорили boot (HID 1.11 §7.2.6: boot = 0);
interrupt-IN буфер был жёстко 8/4 байта, поэтому 7-байтный report-protocol отчёт мыши
вызывал babble и эндпоинт отключался до перезагрузки. Теперь SET_PROTOCOL(0) уходит на
каждый boot-интерфейс с проверкой результата (`mode=boot|report`), буфер равен
`wMaxPacketSize` (clamp 8..=64), ошибка передачи восстанавливается xHCI Reset Endpoint с
переармированием (до трёх попыток), а композитное устройство разбирается целиком: все
HID-интерфейсы, привязка всех boot-клавиатур/мышей (`Slot.hid` — `Vec`, SET_PROTOCOL/SET_IDLE
на интерфейс, одна Configure Endpoint со всеми DCI). Ограничения названы: хабы не
поддерживаются, `protocol = 0`/vendor-коллекции логируются и не привязываются, устройства
только-report-protocol — best effort (клавиатура — boot-подобные 8 байт; мышь — 7-байтная
16-битная E-Signal или 8-битные оси, дельты клампятся в диапазон PS/2-пакета, wheel/pan
декодируются, но не доставляются), LED output report не реализован. (5) Затем тот же
аппарат показал более глубокую ошибку порта xHCI ниже HID-исправления, в двух итерациях:
reset каждые ~124 мс убран; PP power-cycle после 16 неудач оставлял порты `pp=0 ccs=0`; в
записи PORTSC драйвер возвращал `PED` (бит 1, write-1-to-disable) и change-биты, поэтому
подтверждение PRC/CSC отключало только что включённый порт (`post=0x6e1`). Теперь каждая
запись PORTSC идёт через neutral-маску, reset — `neutral | PR` (USB2) или `neutral | WPR`
(USB3), а политика следует `hub.c`/`xhci-hub.c` (debounce 25 мс/100 мс, бюджет 2 с;
100 мс power settle; ожидание reset 10/200/800 мс до пяти записей; 200 мс стабильного
PED+U0 до адресации; пауза ≥1 с после потерянного PED; PP только поднимается с
readback/повтором). Один порт продвигается за `poll()`, поэтому boot-меню продолжает
считать. Затем третий прогон показал отказ ввода после минуты: замыкающий Link TRB
писался со *следующим* циклом производителя и без `TRB_TOGGLE`, поэтому контроллер не шёл
по ссылке; теперь Link TRB несёт текущий цикл и toggle-бит, а `tools/e2e.py usb` печатает
через замыкание (241 отчёт) как регрессию. Версия 2.22.7 — `dev` PATCH bump; `main`
остаётся 2.22.6.

**2.22.9** = hotfix раунда 4 (main, PR-only): (1) `check_user_ptr_writable` и запись
user-out вне `with_current_compat` — `rt_sigprocmask`/`sigaltstack` с read-only `oldset`/
`old_ss` больше не дают ring-0 #PF, а kill-путь не берёт нереентерабельный
`COMPAT_STATES` повторно (аварийно отпускает удерживаемый лок и убивает процесс); (2)
`task::fpu::frame_uses_fp` исправлен (прежнее условие всегда давало false), FXSAVE/FXRSTOR
реально сохраняют XMM/x87, свежий pid получает образ сброса, мёртвый — wipe; (3)
кросс-пакетная политика установщика: pre-existing symlink разворачивается только точной
документированной парой `lib64 -> usr/lib64`, всё остальное — `UnsafePath` до записи
(атомарный preflight всего пакета); (4) `SFMASK` = TF|DF|IF|IOPL|AC|NT как в Linux; (5)
`FD_TABLE_LIMIT` принуждается на `alloc`/`pipe`/`set`, `pipe()` → `EMFILE`, `dup2`/`dup3`
на `newfd >= 1024` → `EBADF`. Host-тесты на момент релиза: 561/0 (историческое число
2.22.9; актуальное состояние `dev` — в блоке выше).

**2.22.8** = перевод комментариев и документации на русский по всему дереву, без
изменений поведения. Переведена проза `//!`/`///`/`//` в `src/vfs`, `src/fs`,
`src/arch`, `src/task`, `src/memory`, `src/shell`, `src/net`, `src/pkg`, `src/drivers`
(USB переведён в 2.22.7), `src/boot.rs`, `src/provision.rs`, `src/test.rs`,
`src/selftest_lx.rs`; корневые README/AGENTS/CHANGELOG/SECURITY/BRANCHING/RELEASING и
`docs/**` — тоже. Удалён task/round/field/photo-нарратив, audit-ID сведены к
`SECURITY.md`, длинные эссе сжаты; `R…`/`P…`/`§`/`REQ`/тест-ссылки, код,
идентификаторы, строки, пути и `SAFETY`-маркеры сохранены. Добавлен
`docs/COMMENT_STYLE.md`. Функциональных изменений нет: host-tests 556/0 (на момент 2.22.8),
USB e2e, selftest и CI зелёные.

Сжатая история предыдущих релизов (подробности — `CHANGELOG.md`): 2.22.6 — четыре high
раунда 3 (ring-3 исключения, `F_DUPFD` cap, epoll/signalfd deadlock, installer spelling);
2.22.5 — hardlink-алиас установщика; 2.22.4 — владение fork-COW кадрами; 2.22.3 —
user-buffer TOCTOU и cap payload'а `sendto`/`recvfrom`; 2.22.2 — crafted ext2 и права
обхода путей; 2.22.1 — confinement установщика `.deb`; 2.22.0 — изоляция ring 3;
2.21.0 — console scrollback; 2.20.0 — `/proc/<pid>/maps` с настоящими file identity;
2.19.0 — девять shell-команд и per-thread procfs; 2.18.13 — поля Supported Protocol;
2.18.12 — остановленный xHCI (DMA-владение, bus mastering, TSC-дедлайны); 2.18.11 —
один порт за `poll()`; 2.18.10 — extended capabilities до 64 KiB; 2.18.9 — retry с
Disable Slot; 2.18.8 — Supported Protocol и adopt включённых портов; 2.18.7 — стабильный
PED+U0; 2.18.6 — диагностика reset; 2.18.5 — ожидание PED; 2.18.4 — EP0 max packet,
warm reset USB3; 2.18.3 — поиск контроллера и debounce; 2.18.2 — четыре дефекта
энумерации; 2.18.1 — disk-меню и правило владения; 2.18.0 — измеряемый LAPIC, GPT,
logfile; 2.17.2 — huge page в обходчике; 2.17.1 — отказ `map_mmio`; 2.17.0 — batch
реального железа; 2.16.1 — fastfetch/persistent-диск; 2.16.0 — signalfd, process groups,
job control, procfs slice 5, NVMe; 2.15.0 — Linux-compat batch; 2.14.0 — shell `df`/`ps`;
2.13.0 — `/proc/*/fd` и настоящий loadavg; 2.12.0 — `/proc/mounts`; 2.11.0 — procfs
slice 4; 2.10.0 — procfs slice 3; 2.9.x — правда о памяти и `/proc/stat`; 2.8.0 — модель
безопасности; 2.7.x — antialiased-шрифт и QA-фиксы; 2.6.0 — Fira Code и программный
курсор; 2.5.0 — procfs, сигналы, apt trust chain; 2.3.0 — fail-closed TLS; 2.2.0 — cap
кучи и версионно-агностичный Limine; 2.1.0 — COW fork/demand paging и POSIX-сигналы.

- **Каденция релизов (запрос человека, 2.15.0)**: не тегируйте каждый коммит. Накапливайте
  **15 коммитов на релиз**; первый коммит пакета несёт bump версии, последний — тег и GitHub
  release. Версию пакета выбирайте по изменению с наибольшим влиянием: любой образный/ABI
  break → MAJOR, любая видимая фича → MINOR, иначе PATCH. Низковлиятельные
  коммиты только с документацией и тестами едут в следующий MINOR/PATCH вместо отдельного релиза. CI всё равно
  работает на каждом коммите.
- **Теги**: тегируйте релизный коммит голой строкой версии (`2.1.0`, в существующем стиле
  тегов) и пушьте тег. Теги никогда не должны опережать `Cargo.toml` — старый тег `2.0.4`
  стоял на коммите, где версия крейта ещё была 2.0.3; именно этот дрейф раздел и
  предотвращает.
- **Bump обязан включать запись `pagh` в `Cargo.lock`.** CI собирает через
  `cargo build --locked`, поэтому bump без обновления lock-файла валит kernel job примерно
  за 20 с. Локальный `cargo build` обновляет lock — коммитьте его в ТОМ ЖЕ коммите, что и
  `Cargo.toml`.
- CI пока не форсит bump; это обязанность ревьюеров и агентов.

## Известные открытые пробелы (good first issues, всё задокументировано в коде)

- procfs покрывает срезы 1–5 (issue #11, контракт `docs/procfs.md`):
  `/proc/{cpuinfo,meminfo,uptime,stat,version,filesystems,loadavg,mounts}`,
  `/proc/<pid>/{cmdline,stat,status,maps,cgroup,mountinfo,limits}`,
  `/proc/self/{exe,cmdline,status,maps,stat,statm,mounts,cgroup,mountinfo,limits}` и
  read-only `/proc/sys/kernel/{ostype,osrelease,hostname}` рендерятся из живого состояния
  ядра (CPUID, счётчики PMM, тиковые часы, учёт user/system/idle тиков планировщика и живые
  счётчики задач, снимок `CompatState` целевого процесса). `/proc/self/fd` и
  `/proc/<pid>/fd` выставляют таблицу fd как числовые symlink'и; `/proc/<pid>/fdinfo/<n>`
  сообщает реальные `pos`/`flags`/`mnt_id`/`ino` открытого дескриптора (0 для объектов без
  VFS mount/inode), а `/proc/<pid>/limits` рендерит 16 строк Linux rlimit из таблицы
  override цели и значений по умолчанию ядра. Отложено: `/proc/<pid>/task/*`,
  необязательные поля mountinfo и метаданные statfs.
- Сигналы (issue #12): `kill(2)` (nr 62), адресация process group (`kill(0|-1|-pgid)`),
  планирование `SIGSTOP`/`SIGCONT`, `wait4(WUNTRACED|WCONTINUED)` и доставка по тику
  таймера задаче без сисколлов реализованы. SIGCHLD ставится родителю в очередь на
  exit/stop/continue ребёнка (2.15.0). Настоящие process groups теперь есть в `CompatState`
  (`pgid`, `setpgid`/`getpgid`/`getpgrp`/`setsid`, `kill(0)`/`kill(-pgid)` адресуют группу)
  с 2.16.0. Terminal job control пришёл вместе с ними: каждая консольная сессия
  (boot-консоль и каждое терминальное окно) — свой управляющий терминал с собственной
  foreground process group (`drivers::tty`, чистые правила и `struct winsize` в
  `arch/x86_64/linux/tty.rs`, host-свойство `tty_job`), `TIOCGPGRP`/`TIOCSPGRP` отвечают
  как `tcgetpgrp`/`tcsetpgrp`, фоновое чтение получает `SIGTTIN`, а (при `TOSTOP`) фоновая
  запись — `SIGTTOU`, `TIOCGWINSZ`/`TIOCSWINSZ` + `SIGWINCH` двигают размер окна, и `^Z`
  останавливает foreground GROUP. `TOSTOP` по умолчанию ВЫКЛЮЧЕН, как в Linux (иначе
  фоновый композитор desktop'а парковался на фоновой записи); порядок `^C`/`^Z`/`fg`/`bg`
  и таблица jobs — на сессию. Остающиеся отклонения названы в модуле, а не
  подразумеваются: нет `setsid`/`TIOCSCTTY` и PTY (правило сессии `tcsetpgrp`
  аппроксимируется консольной сессией), фоновый доступ возвращает `EINTR` вместо
  перезапуска после `SIGCONT`, а полного `termios` нет — действуют `ICANON`/`ECHO`/`ISIG`/
  `TOSTOP`.
- Устройства ввода: PS/2-клавиатура/мышь (IRQ1/IRQ12) и USB HID через xHCI-контроллер,
  которым ядро управляет само (`drivers::xhci`, `drivers::usb_hid`, опрос из потока `usb` и
  напрямую из boot-меню). Весь путь проверен в QEMU с эмулированными контроллером и
  клавиатурой: детект портов, Enable Slot, Address Device, дескрипторы, SET_CONFIGURATION,
  boot protocol, interrupt-IN отчёты и печатаемый текст, доходящий и до shell, и до
  boot-меню. Четыре реальных бага стояли между «код написан» и «код работает», все
  исправлены в 2.18.2. **Не проверено: реальное железо** (следующий полевой тест его
  прогонит); не реализованы хабы (только корневые порты) и изохронные передачи.
  USB mass storage S1 (BOT/SCSI, `usbN`/`usbNpM`, `/dev/uevent` v2,
  `mount(2)`/`umount2(2)`, hot-unplug) влит в `dev` (PR #170). Phase 2 добавляет
  FAT32/exFAT/ISO9660 read-only: USB mount требует `MS_RDONLY`, мутации дают `EROFS`.
  Есть автоматический `tools/e2e.py usb-storage` с generated FAT32 и ring-3 пробой
  `tools/usb_probe.c`, чистые mount/block/exFAT/FAT32/ISO9660 host-тесты. Транспорт:
  BOT, блок 512 байт, LBA32, LUN 0; запись новых ФС, физический ISO-привод,
  4K/LBA64/LUN>0/UAS/хабы/EHCI и проверка реальных устройств остаются вне этапа.
  USB-RNDIS (тетеринг
  телефона) добавлен в 2.23.0: он использует тот же xHCI-контроллер, поддерживает
  INITIALIZE/QUERY/SET/keepalive и bulk-пару, но не опрашивает interrupt-IN
  уведомления и не разбирает hot-unplug; реальное железо не проверено.
- Драйвер NVMe опрашиваемый (без IRQ), с многостраничными PRP-списками и четырьмя
  командами в полёте; FLUSH (opcode 0x00) выдаётся на границах WAL-транзакций. Пока не
  хватает: драйвер подключает только первый активный namespace (разделы нарезаются
  `drivers::partition` в `nvme0pN`), одна пара I/O-очередей (admin-команды
  сериализуются), нет timeout recovery (таймаут завершения помечает устройство failed до
  перезагрузки), нет SMART/self-test и shutdown notification, а невыровненные записи —
  read-modify-write на LBA, а не батчем.
  (Бывший пробел «embedded-tls встаёт на больших потоках» закрыт: многомегабайтная
  TLS-загрузка проходит end to end — `lx_tlsbig`, issue #19, — а живой `ppkg update` идёт
  по HTTPS.)
- Учётные данные процессов и права файловой системы реализованы (контракт
  `docs/security-model.md`): per-process real/effective/saved uid+gid в `CompatState`,
  семейство `set*id`, проверки owner/group/other на `open`, `execve`, мутациях каталогов,
  `chmod`/`chown` и `kill`, write-back ext2 `i_mode`/`i_uid`/`i_gid`, дополнительные
  группы (до 32, nr 115/116) и setuid/setgid-on-exec (`S_ISUID`/`S_ISGID` ставят
  `euid`/`egid` и соответствующие saved id по владельцу образа; real id и группы
  сохраняются). Вход и пароли появились частично: `/etc/passwd` + `/etc/group` +
  `/etc/shadow` (`0600 root:root`, `$6$` SHA-512-crypt, fail-closed проверка),
  `su`/`login` с паролем цели, `passwd`, `whoami` и опция `/etc/pagh-session` для
  не-root сессии. Чего всё ещё нет и что названо в `docs/security-model.md`:
  `getty`/PAM и per-user сессий (`su` из root-сессии пароля не спрашивает, как в Linux;
  shell-встроенные команды остаются ring 0), `login.defs`, блокировок после N неудачных
  попыток, `wheel`-гейта для `su`, аудита попыток входа, ACL/`fsuid`, наборов
  capabilities/seccomp/LSM, `MS_NOSUID`/`ptrace`/`dumpable` для setuid-модели; синтетические
  узлы (`/dev`, `/proc`) не могут сохранить владельца и держат исторический per-process
  override для `stat` (ramfs `/tmp` с фазы 2 хранит `mode`/`owner` на узле); SMEP —
  единственная аппаратная митигация (SMAP/KPTI отсутствуют). `access(2)` проверяет real
  ids; `stat` сообщает реальные метаданные inode.
- **Отложено, а не в `dev`**: USB mass storage app UX
  (S2–S5: композитор читает `/dev/uevent`, Files показывает устройства и зовёт
  `mount(2)`/`umount2(2)`) и чтение флешки через Files вместо RAM-диска. Read-only
  USB mount и ring-3 чтение через системный путь уже доступны;
  привязка терминального окна к kernel-сессии по умолчанию (открытый PR #147 — до него окно
  запускает собственный shell-потомок через pipe'ы, `--mirror-vt` остаётся диагностикой);
  PTY/полный job control и per-window `^Z`/`fg`/`bg` (управляющий терминал один, его
  держит boot-shell — `docs/terminal-session.md` §6); TinyGL desktop-демо и GL-клиент
  композитора (в дереве только headless FFI-core `rust-apps/tinygl`); SMP (один CPU, один
  `inputd`, один планировщик). Эти границы названы в подсистемных README, а не спрятаны.
