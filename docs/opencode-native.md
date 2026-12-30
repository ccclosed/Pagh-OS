# Нативный OpenCode в Pagh: установка и границы bring-up

Проверяется настоящий Linux ELF внутри Pagh/QEMU, не похожий экран, не ANSI-запись
с хоста и не видеопоток из Linux. API-ключи, HOME и настройки OpenCode с хоста
автоматически не копируются. Установка и CLI-справка **не доказывают** работу TUI,
background service или запроса к модели.

Текущая цель — команда из [официальной V2-документации](https://opencode.ai/docs/)
(сверено 2026-12-30):

```sh
curl -fsSL https://opencode.ai/v2/install | bash
```

## Исправленные причины отказов

| Слой | Причина | Исправление и регрессия |
|---|---|---|
| glibc DNS | `recvfrom` требовал PRESENT для всего ленивого 64-КиБ буфера; `FIONREAD` на UDP возвращал `ENOTTY` | Ограниченный размер, `populate_user_out`, writable-проверка до чтения и повторно перед копией; недеструктивный размер первой датаграммы и корректный `poll`, включая пустой пакет. In-QEMU `userbuf::UDP recvfrom lazy 64 KiB, sockaddr, FIONREAD and poll` |
| Shell | `|` не соединял внешние процессы | Чистый парсер и отдельные fd-таблицы на существующих `PipeEndpoint`; все стадии запущены до ожидания, общая foreground-группа, сбор статусов всех стадий. Host `properties/pipeline.rs`, гостевой `e2e_pipeline.script` |
| `readdir` установщика | `getdents64` отвергал ленивый output или не помещал очередную целую запись | Пакет до `min(count, 64 KiB)`, публикация вне `COMPAT_STATES`, курсор только после успешной копии; тесты на малый буфер, EOF и повтор после `EFAULT` |
| Большой архив в `/tmp` | Данные файла и временные буферы I/O конкурировали за фиксированную непрерывную кучу | `RamPage` владеет PMM-кадром; до 512 МиБ данных суммарно и резерв PMM 32 МиБ, `ENOSPC` без abort. In-QEMU проверяет split-page I/O, нулевой хвост, truncate, лимит и unlink/последний close |
| x86-64 ABI | В трёхаргументном `fchmodat(268)` проверялся несуществующий flags из `r10` | `fchmodat` и `faccessat(269)` игнорируют четвёртый регистр; `faccessat2(439)` проверяет настоящий flags. Host ABI и in-QEMU dispatcher-регрессии |
| Teardown | Kernel thread наследовал временный user CR3, а готовая exit-задача могла возобновиться после удаления compat/TLS | Новый kernel thread получает kernel PML4; `request_exit` атомарно снимает готовую/остановленную задачу и передаёт reaper её собственный CR3. Регрессия spawn под временным CR3 |
| Selftest | Scratch-листья снимались, а промежуточные PT/PD/PDPT оставались в корне ядра; отдельный valid-ELF тест не отпускал образ | Приватные scratch PML4 и teardown после восстановления исходного CR3; valid ELF освобождается владельцем. `selftest 2` требует нулевой потери кадров в каждом проходе, а не допускает «прогрев» |

Ключевые файлы: `src/arch/x86_64/linux/{mod,inet_sock,io_sys,abi}.rs`,
`src/net/{mod,udp}.rs`, `src/shell/{pipeline,mod,commands,jobs}.rs`,
`src/task/{fd,process,scheduler}.rs`, `src/vfs/ramfs.rs`, `src/test.rs`.
README соответствующих подсистем описывают контракты и ограничения.

### Владение PML4 и потоки IPC selftest

- Kernel thread стартует на `vmm::kernel_pml4_phys()`, даже если вызывающий временно
  активировал пользовательский CR3. Высшая половина общая и не освобождается тестом.
- В S5c/S5d сервер входит в принадлежащий тесту PML4 только на обработку запроса,
  с выключенными прерываниями. До sleep/return возвращает kernel CR3; только затем
  снимает свою явную ссылку и публикует `SERVER_DONE`. Родитель ждёт также reap
  kernel-стека, убирает compat-состояние и освобождает PML4 один раз.
- `with_scratch_user_space` принадлежит самой selftest-задаче; при её sleep/stop
  планировщик сохраняет этот CR3. Дочерние kernel-потоки не получают его в наследство.
  Перед teardown helper восстанавливает прежний CR3 без окна для тика и проверяет
  отсутствие ready/stopped/pending-reap ссылок через `drop_exclusive_user_space`.
- Изолированы signal tick, stop/continue, оба tty-теста, netdata, оба VMM-теста,
  COW leaf release и ELF mapped-frames rollback. Это именно очистка владельцем,
  не ручное освобождение общих таблиц и не исключение кадров из PMM-учёта.

## Проверки 2026-12-30

Общий release ELF проверенного набора:
`1cac6fccc3a2b1357941cf6b640e10e73ea39216f4401de2bbf707d64f2539af`.
Артефакты — `.cache/curl-e2e/samp30-20261230-182822-*` (локальные, git-ignored).
Все VM выполнены последовательно с KVM, CPU `host,-avx,-avx2,-xsave`.
Итог: **все пять прогонов PASS**; сводка —
`.cache/curl-e2e/samp30-20261230-182822-summary.json`.
Во всех пяти JSON совпадает исходный SHA ELF, `boot.verified=true`, ожидаемый
BOOTID напечатан гостем. Staged ELF отличается только персональным BOOTID;
его SHA и исходный SHA сохранены в `boot_patch` каждого JSON.

| Прогон | RAM | Время | Подтверждённый BOOTID |
|---|---|---|---|
| `selftest2` | 3072M | 43,9 с | `PAGH-BOOTID-1cac6fccc3a24043` |
| `https` | 2048M | 77,2 с | `PAGH-BOOTID-1cac6fccc3a24161` |
| `pipes` | 2048M | 84,2 с | `PAGH-BOOTID-1cac6fccc3a25052` |
| `strict1` | 4096M | 216,1 с | `PAGH-BOOTID-1cac6fccc3a25635` |
| `reboot` | 4096M | 63,7 с | `PAGH-BOOTID-1cac6fccc3a26673` |

- Debug/release build+link, `cargo fmt --all -- --check`, `git diff --check`,
  `check_safety.py` и `check_agents_md.py` — exit 0.
- Host: `.cache/curl-e2e/review-host.log` — 971 основных + 21 интеграционный тест,
  **992 passed / 0 failed**. После этого менялись selftest/обвязка shell и
  документация, не подключённые к host-крейту модули; без необходимости набор
  не повторялся.
- `selftest2` — PASS: оба прохода `634092 → 634092`, delta=0, по 148 routines,
  0 failed / 1 skipped, `diverged=false`, нет `[PMM] DOUBLE FREE`. Единственный skip —
  NVMe PRP-list (диск подключён как virtio). Преднамеренный ring-3 fault на
  `0x13370000` учтён отдельно; других CPU exceptions нет.
- `https` — PASS: Debian curl 8.14.1/libcurl 8.14.1, DNS `10.0.2.3`, CA-проверка,
  HTTP/2 200, настоящий Bash вывел справку установщика, обе стадии exit=0,
  следующая команда shell выполнена. `-k`/подстановка IP не использовались.
- `pipes` — PASS: `seq 1 50000|cat|wc -l` вывел `50000`, Bash прочёл stdin,
  ранний выход `head` дал писателю Broken pipe, stderr не попал в `wc`,
  неверные/отсутствующие стадии не заблокировали следующую команду shell.
- `strict1` — PASS: **живой установщик выбрал OpenCode 2.7.0**; curl (pid 8)
  и Bash (pid 9) завершились с exit=0. В HOME гостя появился `opencode`
  размером 274725040 байт, mode `0755`; настоящий `--version | cat` вывел
  `opencode v2.7.0`, обе стадии exit=0, следующая команда shell выполнена.
- `reboot` — PASS: заново запущена VM с **тем же** `strict1.img`
  (`disk_source=strict1`, `disk_copied=false`), без новой копии base и без
  добавления CLI с хоста. Установленный ELF снова вывел `opencode v2.7.0`
  и полную `--help`; все четыре стадии exit=0, следующая команда shell выполнена.

Отдельный read-only осмотр через `debugfs` подтвердил: в `full-base.img` CLI
отсутствует, а на установленном диске — regular inode 1353, mode `0755`,
размер 274725040 байт. Образ при осмотре не изменялся.

Во всех пяти логах нет double free или panic. CPU exception есть только в
преднамеренной selftest-регрессии, описанной выше. После набора процессов
suite/e2e/QEMU не осталось.

### Оставшиеся предупреждения

Обе сборки прошли, но не являются warning-free: Cargo сообщил по **150 warnings**
в debug/release (`resume-final4-build-debug.log` / `resume-final4-build-release.log`).
Это не отчёт о полном устранении предупреждений компилятора.

PASS не означает пустой warn-лог. В `strict1` есть 61 сообщение `[WATCHDOG]`
при read/wait4/futex и других syscall, в `reboot` — 2; процессы после них
завершились. Неподдержанные syscall возвращают `ENOSYS`: `strict1` — номера
157/192/195/196/435/436/441, `reboot` — 157/435/436/441. В HTTPS-прогоне —
307/435 и один WATCHDOG. В selftest есть преднамеренный неизвестный nr=1000.
Есть также `EINVAL diag`, отказ `open(O_CREAT)` для `/dev/stderr` и сообщение
об отсутствии xHCI в этой конфигурации QEMU. Эти ограничения не скрываются
и не объявляются исправленными данным прогоном.

Установщик напечатал `No config file found for sh` и предложил вручную добавить
каталог CLI в PATH. Автонастройка kernel-shell PATH не реализована; в проверках
использован абсолютный путь
`lxrun /mnt/home/user/.opencode/bin/opencode --version | cat`
(для справки — тот же путь с `--help | cat`). Успех bare `opencode` после
установки не проверен.

### Точные serial-фрагменты до/после

Репро старого ядра (`.cache/curl-e2e/baseline.log`):

```text
[INFO] [dns-trace] pid=10 nr=16 fd=5 kind=inet-udp count=35184403020012 result=Err(ENOTTY)
[INFO] [dns-trace] pid=10 nr=45 fd=5 kind=inet-udp count=65536 result=Err(EFAULT)
```

Там же вывод потоков склеен; исходная строка, без исправления текста:

```text
[INFO] [linux] Compat_Process pid=10 exit* Could not resolve host: opencode.ai
```

Отдельные **неуспешные** промежуточные прогоны (не засчитываются как PASS):
`.cache/curl-e2e/archive1.log` и `archive2.log` соответственно:

```text
gzip: stdin: Cannot allocate memory
chmod: changing permissions of '/mnt/oc': Invalid argument
```

На свежем ELF (`samp30-20261230-182822-https.log`):

```text
*  SSL certificate verify ok.
OpenCode Installer
[INFO] [pipeline] pid=11 exit=0
[INFO] [pipeline] pid=12 exit=0
curl-shell-alive
```

Это отдельные строки одного лога; между ними есть другой вывод. HTTP-строка в
escaped-форме (включая конечный пробел/CRLF): `"< HTTP/2 200 \r\n"`.
PMM раньше (`samp30-20261230-150244-selftest2.log`):

```text
SELFTEST IDEMPOTENCY: passes=2 first=148 routines/0 failed/1 skipped/14 frames last=148 routines/0 failed/1 skipped/0 frames diverged=false
```

Теперь (`samp30-20261230-182822-selftest2.log`):

```text
SELFTEST IDEMPOTENCY: passes=2 first=148 routines/0 failed/1 skipped/0 frames last=148 routines/0 failed/1 skipped/0 frames diverged=false
```

Старое `diverged=false` само по себе не было доказательством: независимая проверка
отвергала ненулевой первый delta. Теперь и kernel-вердикт не допускает его как
базовый «прогрев».

Установка (`samp30-20261230-182822-strict1.log`; отдельные исходные строки,
между ними есть другой вывод):

```text
[INFO] [pipeline] pid=8 exit=0
[INFO] [pipeline] pid=9 exit=0
-rwxr-xr-x   1     0     0 274725040 opencode
opencode v2.7.0
[INFO] [pipeline] pid=64 exit=0
[INFO] [pipeline] pid=65 exit=0
opencode-install-shell-alive
```

Повторная загрузка (`samp30-20261230-182822-reboot.log`; также отдельные строки):

```text
opencode v2.7.0
[INFO] [pipeline] pid=8 exit=0
[INFO] [pipeline] pid=9 exit=0
DESCRIPTION
  OpenCode command line interface
[INFO] [pipeline] pid=16 exit=0
[INFO] [pipeline] pid=17 exit=0
resume30-reboot-alive
```

## Воспроизведение на отдельном диске

Нужен test-only ext2 с Debian curl/libcurl, glibc, Bash, coreutils, GNU tar/gzip,
grep/sed, CA-бандлом и рабочим `/etc/resolv.conf` (`10.0.2.3` для QEMU slirp).
До установочного теста в HOME гостя не должно быть установленного OpenCode.
Образ не входит в Git; пользовательский `disk.img` не используется. Рекомендуется
4 ГиБ RAM для установки/CLI: образ ELF пока читается/мапится eager, а Bun резервирует
большие anonymous VA-диапазоны.

Сначала шесть гейтов из `AGENTS.md` и строгий `selftest 2`; затем по очереди
`tools/e2e_curl_install.script`, `tools/e2e_pipeline.script`,
`tools/e2e_opencode_install.script`. Каждому сценарию — свежая копия base-образа,
свои ESP/serial/JSON и **одна VM одновременно**. Пример установочного сценария:

```sh
python3 tools/e2e.py shell --disk /path/to/disposable-install.img \
  --script tools/e2e_opencode_install.script --memory 4096M \
  --accel kvm --cpu host,-avx,-avx2,-xsave --require-boot-proof \
  --stage-dir .cache/opencode-install-esp \
  --serial-log .cache/opencode-install.serial.log \
  --json .cache/opencode-install.json
```

Повторная загрузка берёт **тот же** успешно установленный диск, без новой копии
и без инъекции CLI с хоста, проверяет `--version`, `--help` и следующую команду
shell. SHA-256 исходного release ELF должен совпадать во всех прогонах; BOOTID
каждого прогона обязан быть связан с этим SHA и подтверждён гостевым serial.
Живой URL не фиксирует версию CLI: фактически установленную версию нужно брать
из вывода конкретного прогона, не подставлять из старого лога.

## Исторический bring-up (не доказательство текущего полного сценария)

Ранний тест вручную установленного `@opencode/cli-linux-x64-baseline-musl@2.6.6`
(270443944 байта, `PT_INTERP=/lib/ld-musl-x86_64.so.1`, musl + libstdc++/libgcc)
доходил до потоков Bun и печатал `opencode v2.6.6` в Pagh. Для него исправлены
настоящий `madvise(MADV_DONTNEED)` private anonymous страниц и `CLONE_FILES`
(общая fd-таблица, exec отделяет её до close-on-exec).
Общий бюджет ELF остаётся 320 МиБ с проверкой суммы `PT_LOAD` до аллокаций;
спецветки по имени программы и снятия защит нет. Этот старый тест с другим ELF
ядра не подменяет свежую сетевую установку.

## Границы сетевой проверки 2.7.0

Интерактивный главный экран и `Ctrl+P`, корректный raw mode/resize/выход без
повреждения терминала, background service, реальное provider I/O, полноценная
сессия с моделью, работа на физическом железе и установка в произвольной среде
с меньшим объёмом RAM. Наличие `tools/opencode_e2e.py` само по себе не означает,
что его интерактивная приёмка прошла. Ни `--version`, ни `--help` не закрывают
эти пункты. Секреты и конфигурация хоста в гостя не переносились.

---

## Отдельная проверка TUI на OpenCode 2.6.6

Pagh запускает оригинальный `@opencode/cli-linux-x64-baseline-musl@2.6.6`
и его фоновый сервер. В QEMU проверены ввод в TUI, меню команд, выход
в оболочку и восстановление сессии после перезапуска виртуальной машины.

### Запуск теста

```sh
python3 tools/e2e.py opencode --fetch
```

По умолчанию QEMU использует KVM и 4 ГиБ памяти. Кроме обычных зависимостей
[гостевых тестов](../tools/README.md), нужны `mtools`, `debugfs`, GNU tar,
NumPy и Pillow. `--fetch` загружает CLI, musl, libstdc++ и libgcc в
`.cache/oc-native/`. Для повторного запуска с этими архивами достаточно
`python3 tools/e2e.py opencode`. Каталог можно задать через `--runtime-dir`.

### Что проверяет тест

1. Драйвер сверяет SHA-256 архивов и установленных файлов, создаёт отдельный
   диск ext2 с журналом и загружает Pagh с FAT32 ESP. Обе загрузки должны
   подтвердить [BOOTID](../tools/e2e_boot_integrity.md).
2. В оболочке запускает `opencode` и открывает меню через `Ctrl+P`. При первом
   запуске через QMP наводит мышь на `Switch model`, нажимает и отпускает левую
   кнопку. Проверяет, что на экране появился выбор модели (`mouse-models.png`).
   Через `Esc` возвращается к вводу, набирает уникальную строку и отправляет её через `Enter`.
   Текст на экране сверяет по пикселям `screendump` QEMU и шрифту Pagh.
3. Через `Ctrl+D` возвращается в оболочку, проверяет `pwd` и запоминает
   идентификатор сессии. После перезапуска QEMU с тем же диском запускает
   `opencode -c` и сверяет сообщение на экране и идентификатор сессии при выходе.
4. После остановки QEMU извлекает `opencode.db` и, если есть, `opencode.db-wal`.
   На копии проверяет `PRAGMA integrity_check` и наличие ровно одного
   пользовательского сообщения с введённым текстом в этой сессии.

В JSON-отчёте `metrics.screenshots` указывает каталог снимков, `metrics.session_id`
и `metrics.marker` — сессию и строку для сверки. Ответ модели проверяется отдельно.
