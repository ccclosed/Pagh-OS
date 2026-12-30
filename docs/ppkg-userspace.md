# ppkg в userspace

`ppkg` — статический Linux/musl ELF (`rust-apps/ppkg`), запускаемый shell через
обычный путь ring-3 процессов. В процессе выполняются HTTP/TLS, проверка
репозитория, индексы, разрешение зависимостей, декомпрессия и установка файлов.
Ядро предоставляет TCP/UDP, VFS, учётные данные, память и планировщик.

`crates/pagh-pkg-core` компилирует те же чистые исходники `src/pkg`, которые
исполняет существующий host property harness. `crates/pagh-http` использует
те же X.509/SAN/chain/CertificateVerify алгоритмы и CA-бандл из `src/net`.
Копий парсеров и криптографических алгоритмов нет. Размещение исходников
сохраняет совместимость host-тестов; обычное ядро эти модули не компилирует.

В обычной сборке `pkg`/HTTP/TLS-модули закрыты `kernel_pkg_reference`, а
компрессоры и криптографические зависимости optional. Старые `lx_selftest`,
`lx_livetest`, `lx_bigindex`, `lx_apt_bench`, `lx_tlsbig` явно включают reference
реализацию для своих исторических регрессий. Shell всегда запускает userspace
`ppkg`; скрытого возврата к kernel-реализации при ошибке нет. Старый `pkg`
с установкой произвольного неподписанного `.deb` больше не является рабочим
путём обычного shell.

## Сборка и доставка

```sh
rustup target add x86_64-unknown-linux-musl
python3 tools/build-ppkg.py
python3 tools/build.py stage --release
```

Сборщик проверяет архитектуру ELF и отсутствие `PT_INTERP`. Он использует
rust-lld и self-contained musl runtime запиненного Rust, включая сборку на
ARM64. Обычный stage и mkimage включают ELF как отдельный Limine-модуль
`/ppkg`. Provisioning копирует его в `/mnt/usr/bin/ppkg` только если этого
файла ещё нет; существующий установленный бинарник не перезаписывается.
Это доставка приложения с носителя: ядро не парсит архив пакета при загрузке.

Внутри Pagh:

```text
ppkg setmirror https://deb.debian.org /debian
ppkg update
ppkg show nano
ppkg install nano
```

Состояние находится в `/mnt/var/lib/ppkg`; `--root PATH` задаёт отдельный корень
для host-проверок. Сохраняются конфигурация, оригинальные подписанные metadata
с точным сжатым индексом и список успешно установленных имён. Каждый новый
процесс заново проверяет подпись, дату Release и дайджест/размер индекса перед
его использованием. Неудачный `update` удаляет старый snapshot. Блокировка
`transaction.lock` через `O_EXCL` исключает одновременную установку. После
аварийного завершения оставшийся lock требует проверки, что владелец завершён,
и ручного удаления; автоматического удаления чужой блокировки нет.

## Доверие и файловые операции

* TLS проверяет chain/SAN/clock/CertificateVerify. Флаг успешной аутентификации
  отдельный для каждого соединения; отсутствие Certificate/CertificateVerify
  не допускает передачи HTTP-запроса. Энтропия приходит через `getrandom(2)`.
* Только HTTP 404 на InRelease разрешает fallback к Release + Release.gpg.
  Ошибка TLS, транспорта или подписи не вызывает fallback.
* Подпись metadata, затем SHA-256 и размер Packages, затем SHA-256 и размер
  каждого `.deb` проверяются до декомпрессии соответствующего объекта.
* Извлечение двухпроходное: сначала весь tar валидируется и строится план,
  затем streaming-запись файлов. Обход компонентов использует dirfd и
  `O_NOFOLLOW`; сохраняется точный allowlist `lib64 -> usr/lib64`.
  Симлинки и хардлинки создаются настоящими ссылками, неполные файлы удаляются.
  Служебная tar-запись каталога `./` не меняет корень и игнорируется; выходы
  через `..` и корневые regular files по-прежнему отвергаются.
* Тестовый keyring существует только с явной Cargo-фичей `test-repo`.
  `build-ppkg.py --test-repo` пишет отдельный `ppkg-test`; обычный staging его
  не выбирает.

Сохраняются ограничения прежнего менеджера: упрощённый резолвер, отсутствие
maintainer scripts и полноценной dpkg-базы, отсутствие транзакционного отката
всего набора файлов. До обновления формата список installed хранит имена.
Сетевой клиент требует Content-Length, не поддерживает chunked/redirects и
ограничивает объект 32 MiB. Полный индекс декодируется потоком с прежним cap.

## Проверки

```sh
cargo test --manifest-path rust-apps/ppkg/Cargo.toml --target <host>
cargo test --manifest-path crates/pagh-http/Cargo.toml --target <host>
cargo build --manifest-path rust-apps/ppkg/Cargo.toml --target <host> --features test-repo
python3 tools/test_ppkg_userspace.py --binary <test-ppkg> --production-binary <production-ppkg>
python3 tools/e2e.py ppkg-userspace --require-boot-proof
python3 tools/e2e.py ppkg-userspace --live --kernel-selftest --timeout 1200
```

`tools/test_ppkg_userspace.py` запускает отдельный процесс на каждую команду и проверяет
сохранение состояния, подписанное мини-зеркало, неподписанные/чужие metadata,
подменённый индекс и `.deb`, инвалидирование старого индекса и отказ production
бинарника от тестового ключа. Installer-тесты проверяют реальные inode ссылок,
preflight, замену родителя симлинком и удаление неполной записи.
`tools/host_tests.py` включает userspace-проверки в существующий CI-гейт.
`tests/test_ppkg_harness.py` фиксирует ожидание завершения команды: начальное
приглашение и эхо ввода не считаются возвратом в shell после `ppkg update`.
При запуске Cargo из корня ядра следует также передать
`--config 'unstable.build-std=["std","panic_abort"]'` для host-таргета;
скрипт делает это сам. QEMU-режим использует production-ядро с отдельным
тестовым ELF, подписанное локальное зеркало и новый временный диск.
В приватное зеркало добавляется скомпилированная `tools/ppkg_probe.c`; установка
и запуск этого пакета проверяют настоящие ring-3 `*at`, no-follow, symlink/hardlink,
inode, mode/stat/fsync и отказ hardlink на чужой файл после сброса uid.
Та же проба проверяет UDP `recvmsg`, которым musl получает DNS-ответы: scatter
по двум iovec, `MSG_TRUNC`, ограниченную длину адреса отправителя и
`MSG_DONTWAIT` на блокирующем сокете. Ответ приходит от локального UDP echo
сервера харнесса. Обычный production ELF использует системный resolver musl;
DNS-клиент ядра для него не нужен.

Проверка дерева 2.25.0 от 2026-12-17: все шесть обязательных гейтов проходят,
включая 959 основных host-тестов, отдельные тесты файловых систем, 25 HTTP/TLS,
15 package-core, 8 installer и separate-process проверки production/test ELF.
В таблице обычного release-ядра символов пакетного конвейера,
HTTP/TLS, декомпрессоров и curve crypto нет. Историческая сборка
`cargo check --locked --features lx_selftest` также проходит.

Production-прогон QEMU на обычном ядре: `ppkg update` по Debian HTTPS проверил
68829 пакетов; отдельные процессы выполнили `show busybox-static`, установку
(18 файлов) и запуск BusyBox с выводом `ppkg-userspace-live-ok`. После этого
kernel-selftest завершился: `140 routines, 0 failed checks, 1 skipped`.
BOOTID подтвердил загрузку staged ELF; пакетные операции прошли без исключений.
Отдельный локальный QEMU-прогон на том же обычном ядре также прошёл:
подписанный mini-repo, три пакета (`hello-pagh`, `links-pagh`, `ppkg-probe`),
запуск установленных ELF, файловая ABI-проба и UDP `recvmsg`. BOOTID подтверждён,
исключений при пакетных операциях нет.

`install --progress=ansi|cr|plain` использует прежнюю чистую модель и emitters
из `src/shell/ppkg_progress.rs`; часы и stdout принадлежат userspace-драйверу.
Вывод ограничен 10 FPS, закрывается при ошибке; по умолчанию TTY выбирает CR,
перенаправленный stdout — plain. `--quiet` подавляет прогресс установки.
