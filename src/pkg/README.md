# `src/pkg/` — apt-style пакетный менеджер

Обычный `ppkg` исполняется в userspace (`rust-apps/ppkg`). Чистые файлы этой
папки подключаются через `#[path]` в `crates/pagh-pkg-core` и host-tests.
Ядро компилирует `src/pkg/mod.rs` только с явной фичей `kernel_pkg_reference`,
которую включают исторические `lx_*`-харнессы. Описанный ниже kernel-фронтенд
остаётся reference-реализацией; shell всегда запускает `/mnt/usr/bin/ppkg`.
Состояние нового менеджера, доставка и проверочные команды описаны в
[`docs/ppkg-userspace.md`](../../docs/ppkg-userspace.md).
Служебная tar-запись корневого каталога (`./`, только `Directory`) игнорируется
без изменения корня и не считается небезопасным членом. Пустой путь, корневой
regular file и выход через `..` по-прежнему получают `skipped_unsafe`.

Получение и установка Debian `.deb`-пакетов по HTTP/HTTPS: apt-фронтенд (update/install/show/
list/setmirror), парсер индекса `Packages`, резолвер зависимостей, парсер `ar`/`.deb`
с gzip/xz/zstd декомпрессией, tar reader/writer, эффектный ext2-инсталлятор.

Разделение: чистые модули (`core`+`alloc`, хост-тестируемые через `#[path]` в `host-tests`)
и kernel-only (`apt.rs`, `install_fs.rs`).

## Файлы

| Файл | Роль |
|---|---|
| `mod.rs` | Корень; документирует split pure/kernel |
| `apt.rs` | Kernel-only фронтенд `ppkg` (модуль исторически `apt`): `update`/`install`/`show`/`list`/`setmirror`, фазовые `ppkg: timings`, two-pass streaming-установка, персистентный кэш индекса |
| `apt_index.rs` | Чистый парсер Debian-индекса (RFC822-станзы) + компактный arena-backed `PackageIndex` |
| `apt_resolve.rs` | Чистый резолвер зависимостей → план установки dependency-first |
| `deb.rs` | Чистый парсер `ar`/`.deb`, классификация сжатия, gzip/xz/zstd декомпрессоры (буферные и streaming) |
| `tar.rs` | Чистый POSIX/ustar/GNU/pax tar reader/writer, zero-copy, валидация checksum: `TarType::{Regular,Directory,Symlink,Hardlink,Other}`, GNU `'L'`/`'K'`, ustar `prefix`, pax `path=`/`linkpath=` |
| `install.rs` | Чистая нормализация путей и модель инсталлятора |
| `install_fs.rs` | Kernel-only ext2-инсталлятор (`install_data_tar`) через `VfsNode`: реальные симлинки и хардлинки (issue #18), создание недостающих родителей |
| `mirror.rs` | Чистый парсер аргумента `ppkg setmirror` |
| `openpgp.rs` | Чистая политика OpenPGP-верификации (issue #32): выбор доверенного ключа, subkey binding, expiry/revocation/key-flags, точки входа `verify_detached` (`Release.gpg`) и `verify_clearsigned` (`InRelease`), `check_pinned_key` |
| `openpgp_packet.rs` | Чистый слой пакетов: armor (CRC24), framing (old/new, definite lengths), public key/subkey, signature packet, keyring-блок, clearsign-разбор и канонизация |
| `openpgp_crypto.rs` | Чистая криптография верификатора: правило v4-хеша, RSA PKCS#1 v1.5 / EdDSA / ECDSA по дайджесту, локальная SHA-1 (только для v4-фингерпринтов) |
| `openpgp_keys.rs` | **Сгенерированный** (`tools/gen_debian_keyring.py`) пиннутый Debian-keyring: байтовые блоки ключей + фингерпринты, алгоритм, размер, окно валидности, подключи |
| `openpgp_test_keys.rs` | **Сгенерированный** (`tools/gen_openpgp_testkey.py`) E2E-якорь: детерминированный тестовый Ed25519-ключ + три ключа Debian; компилируется только под `lx_selftest`/`lx_bigindex` |
| `release_file.rs` | Чистый парсер тела `Release`/`InRelease`: поля `Suite`/`Codename`/`Date`/`Valid-Until`/`Acquire-By-Hash` и секция `SHA256:` (только она — `MD5Sum:`/`SHA1:` не должны выглядеть как SHA-256) |

## Ключевые символы

- `apt`: `AptConfig { host, base, suite, component, arch, port, tls }` (дефолт: `deb.debian.org`,
  команда — `ppkg`), `install_observed(name, &mut dyn InstallObserver)` — установка с
  progress-колбэками (фазы download/verify/unpack, unpack-байты), `install(name)` — без них,
  `/debian`, `stable`, `main`, `amd64`, порт 443, tls), `set_mirror()`, `update() -> usize`,
  `install(name) -> Vec<String>`, `show()`, `list()`, `has_index()`, `index_footprint()`;
  `AptOpError::{NetworkDisabled, NoNetwork, NoIndex, NotFound, Download, Parse, IndexTooLarge, Install}`.
- `apt_index`: `parse_packages(&[u8])`, `parse_depends()`, `StanzaParser` (инкрементальный `push`),
  `PackageIndexBuilder`, `PackageIndex::{get, get_provider, contains, names, footprint}`;
  читаются 8 ключей станзы (Package, Version, Architecture, Filename, Depends, Pre-Depends,
  Provides, Size).
- `apt_resolve`: `resolve_install(index, target, already_installed) -> Vec<String>` —
  итеративный worklist post-order DFS (рекурсивная версия переполняла kernel-стек).
- `deb`: `parse_ar`, `locate_members`, `compression_of`, `decompress_data`,
  `decompress_bytes_capped`, `decompress_stream(data, c, max, sink)`.
- `tar`: `read_tar(buf) -> Vec<TarEntry>`, `write_tar(entries)`; `TarType::{Regular, Directory, Symlink, Other}`.
- `install_fs`: `install_data_tar(entries, root) -> usize`; `InstallError::{NoSpace, Vfs, UnsafePath}`
  (`UnsafePath` — пакет отвергнут целиком до записи, F-x86n-1);
- `install`: `plan_install(entries) -> InstallPlan` — чистый планировщик (файлы, симлинки, порядок хардлинков, `deferred`/`unresolved`, `unsafe_members`, счётчики пропусков).
- `tar`: ещё `write_tar_members(members, TarFormat)` + `TarMember` (фикстуры со ссылками и длинными именами), `effective_path(entry)` (склейка ustar `prefix`).

## Как работает

### Состояние apt (`apt.rs`)
Три глобала под спинлоками: `CONFIG` (зеркало), `INDEX` (распарсенный `PackageIndex`,
**RAM-only (плюс компактный W3-кэш на ext2 под `/mnt/var/cache/pagh/apt/`,
ключ = SHA-256 проверенного signed Release + suite/component/arch + версия формата;
любая несостыковка — fallback на сетевой путь) — пересобирается каждым `ppkg update`),
`INSTALLED` (сессионный список имён, не настоящий dpkg db). Локи удерживают только
снимок `Arc` или короткую публикацию: обход `resolve_install`, копирование записей/имён,
работа с кэшем и освобождение старого индекса идут вне IF-маскирующего лока. `CONFIG` и
`INDEX` — неизменяемые `Arc`-снимки; setter конфигурации строит новую версию вне лока и
сверяет исходный снимок при коротком swap. `INSTALLED` копируется один раз для резолвера,
успешные пакеты транзакции добавляются вне лока и публикуются одним swap; при конкурентной
публикации наборы сливаются с повтором, а частичный успех до ошибки сохраняется.

### ppkg update (цепочка доверия, issue #32)
Сначала подписанные метаданные: `dists/{suite}/InRelease` (clearsigned) проверяется по
пиннутому keyring'у; фоллбэк на `Release.gpg`+`Release` — **только** при 404 на `InRelease`
(битая подпись фатальна, фоллбэка нет). Затем поля Release (suite/codename, architectures,
`Date`, `Valid-Until`) и **только те варианты `Packages`, которые перечислены в подписанной
секции `SHA256:`**, с объявленными digest'ом и размером: `{base}/dists/{suite}/{component}/binary-{arch}/Packages.gz`
→ `.xz` → несжатый. Тело сверяется с подписанным SHA-256 **и размером ДО** декомпрессии;
несовпадение фатально (без перебора вариантов), ошибка декодирования — по-прежнему
фоллбэк. Декомпрессия инкрементальная (`decompress_stream`, чанки 8 KiB), каждый чанк — в
`StanzaParser::push_view` → `PackageIndexBuilder` (arena-интернинг, без owned `PkgRecord`).
Поток ограничен `MAX_INDEX_STREAM_BYTES` (512 MiB) → чистый `IndexTooLarge` вместо
OOM-аборта. Публикация индекса — только после полной проверки; любой отказ **очищает**
`INDEX` (никакого «оставить прошлый индекс»); swap и освобождение прежнего большого
снимка выполняются отдельно, вне лока.

При `lx_selftest` apt пишет диагностические строки `PPKG_IF_CHECK` на границах update/install:
`if` — фактический RFLAGS.IF, `ticks` — счётчик планировщика, `ticks_advanced` — сдвинулся ли
он за этап, `status=PASS` — IF был включён на обеих границах. Основные grep-маркеры:
`PPKG_IF_CHECK cmd=update stage=update_total` и
`PPKG_IF_CHECK cmd=install stage=resolve_install_copy`; внутренние метки отдельно покрывают
декодирование/построение индекса, кэш и уничтожение старого индекса.

### ppkg install
`ppkg setmirror` выбирает зеркало; release/suite задаётся программно (по умолчанию `stable`) (по умолчанию `stable`); `ppkg setmirror`
по-прежнему меняет только хост и базовый путь.
`resolve_install` → на каждый пакет: из **той же** записи индекса берутся `Filename`,
`SHA256` и `Size`; запись без пригодного `SHA256` отвергается (`DigestUnavailable`), затем
fetch `{base}/{filename}` → сверка SHA-256 **и размера ДО** `parse_ar`/распаковки
(несовпадение → `DigestMismatch`, пакет не парсится и не пишется) → `parse_ar` →
`locate_members` → `decompress_data` (data.tar целиком, cap 64 MiB) → `read_tar` →
`install_data_tar(entries, "/mnt")` → `sync()` vfs-ноды → запись в `INSTALLED`.
Упрощения резолвера (задокументированы): версии игнорируются, Pre-Depends слиты с Depends,
отсутствующие транзитивные депы молча пропускаются, первый годный альтернативный вариант,
виртуалы через Provides.

### Инсталляция в ext2 (issue #18)
Порядок и выбор членов архива решает **чистый** `install::plan_install` (host-свойства
`tar_links`), а `install_data_tar` его исполняет:
- регулярные файлы — как раньше: нормализация пути (`..`-выход за корень → `SkipUnsafe`),
  создание недостающих родителей **строго внутри install-root** (конфайнмент F-x86n-1: резолвер
  идёт lstat-style от узла `/mnt`, не проходит сквозь симлинки, созданные самим пакетом, не
  следует абсолютным целям и не выпускает `..` за корень; из pre-existing ссылок разворачивается
  ТОЛЬКО точная документированная провижиненная пара `lib64 → usr/lib64` — F-r4-vfs-1),
  удаление+пересоздание
  существующей записи (ext2 `write_file` только растит `i_size`);
- **симлинки создаются как симлинки** (`VfsNode::create_symlink`), цель хранится дословно;
  висячая цель — норма (альтернативы/`ld-linux`);
- **хардлинки — как хардлинки** (`VfsNode::link`, общий inode, `st_nlink == 2`), цель берётся из
  ФС без следования по конечной ссылке; цели, которых ещё нет, повторяются фикспойнтом, а
  неразрешимые пропускаются с одним warn — **копией не становится ничто**;
- **член, лежащий под симлинком самого пакета** (или хардлинк с такой целью), отвергает весь
  пакет атомарно до первой записи: `install::plan_install` собирает `unsafe_members`,
  `install_data_tar` возвращает `InstallError::UnsafePath` (F-x86n-1, `./y -> /etc` +
  `./y/autorun` больше не пишет `/mnt/etc/autorun`);
- **хардлинк на симлинк-член архива запрещён** (F-r2-vfs-1, round-2): `link(2)` не следует
  конечному компоненту, поэтому такой член — второе имя inode симлинка, невидимое для
  paths-based `own_links`. Планировщик строит замыкание алиасов (включая алиасы алиасов и
  цели с `..`) и отвергает пакет целиком (`UnsafePath`); effectful-резолвер не создаёт
  второе имя для симлинка архива и не проходит сквозь симлинк с `nlink > 1`;
- **расхождение archive- и resolved-спеллинга симлинка** (F-r3-vfs-1, round-3): если предок
  члена — *существующая* относительная ссылка внутри корня, планируемый симлинк создаётся по
  resolved-пути, а `own_links` исторически хранил только archive-путь. Пакет мог затем
  записать члена через «свой» линк по resolved-спеллингу (`./usr/share/doc/libgcc-s1/evil`
  создаётся в `gcc-14-base/evil`, а член `gcc-14-base/evil/autorun` попадает в него). Теперь
  `install_data_tar` делает preflight по существующему дереву: если resolved-спеллинг
  планируемого симлинка отличается от архивного и какой-то член лежит под resolved-путём —
  пакет отвергается целиком (`UnsafePath`) до первой записи; effectful-слой дополнительно
  регистрирует **оба** спеллинга и inode созданной ссылки, и резолвер не идёт сквозь inode,
  созданный этой установкой. Обычная установка (включая `lib64 -> usr/lib64` для *regular*
  членов) не меняется;
- **кросс-пакетная политика pre-existing ссылок** (F-r4-vfs-1, round-4): `own_links`
  описывают только ссылки текущего пакета, поэтому ссылка, оставленная предыдущим пакетом,
  для следующего — «pre-existing». Резолвер разворачивает её только при точном совпадении
  пары (путь, цель) с документированным allowlist (`lib64 -> usr/lib64`); любая другая цель
  даёт `InstallError::UnsafePath` до записи, а `refuse_preexisting_redirectors` проверяет
  родительские цепочки всех членов (и целей hardlink'ов) до первого inode, чтобы отказ
  остался атомарным. Так пакет A с `x/evil -> ../etc` + пакет B с `x/evil/autorun` больше
  не пишут `/mnt/etc/autorun`. Цена политики названа честно: пакет, который кладёт член
  под *чужой* существующей ссылкой (например Debian-алиасом документации
  `/usr/share/doc/libgcc-s1 -> gcc-14-base`), будет отвергнут — публиковать такой файл
  нужно по реальному пути; список провижиненных ссылок — точный и закрытый;
- существующий каталог на пути члена — пропуск с warn (рекурсивного удаления нет);
- `VfsError::IoError` от ext2 = out-of-space → частичный файл удаляется, `InstallError::NoSpace`.

### Декомпрессия
gzip — RFC 1952 вручную + `miniz_oxide`; xz — `xz4rust` (словарь cap 64 MiB); zstd —
`ruzstd::StreamingDecoder`. Все декодеры абортятся на non-progress и превышении cap.

## Константы

| Константа | Значение |
|---|---|
| `MAX_DECOMPRESSED` | 64 MiB (на member) |
| `MAX_INDEX_STREAM_BYTES` | 512 MiB |
| `STREAM_CHUNK` | 8 KiB (небольшой — живёт на kernel-thread стеке) |
| Полный Debian-индекс | ~150 MiB декомпрессированного, десятки минут под QEMU |

## Зависимости

- **От:** `net::tls::https_get`, `net::http_fetch::{http_get, fetch_deb}`, `vfs`,
  `sync::spinlock`, крейты `miniz_oxide`, `xz4rust`, `ruzstd`.
- **На неё:** `shell/commands/packages.rs` (`cmd_apt_*`), `provision.rs`, `selftest_lx.rs`.

## Безопасность

- HTTPS аутентифицирует зеркало fail-closed: цепочка до committed CA-бандла (`ca_bundle.rs`),
  SAN-авторизация хоста, validity + clock gate (незаданный RTC — отказ) и подпись TLS 1.3
  `CertificateVerify`; любой отказ обрывает handshake, а не деградирует до HTTP. Рукопожатие
  без `Certificate`/`CertificateVerify` тоже отказ: `https_get` требует, чтобы гейт
  `net::tls::VERIFIED_HANDSHAKES` сдвинулся за handshake. Доверие
  ограничено четырьмя пиннутыми корнями (ISRG Root X1/X2, GTS R1/R4), поэтому HTTPS-зеркало вне
  этой выдачи отвергается (`ChainError::NoAnchor`) — лечится только осознанной перегенерацией
  бандла `tools/gen_ca_bundle.py`. На этом слое не проверяется только отзыв (CRL/OCSP);
  подписи метаданных Debian (OpenPGP) и digest'ы пакетов проверяет сам `apt` — см. «Цепочка
  доверия» ниже. HTTP-зеркала (`ppkg setmirror http://…`) неаутентифицированы по построению,
  но целостность их метаданных даёт та же подписанная цепочка. Fail-closed сборка:
  `cargo build --no-default-features` — тогда `ppkg update/install` возвращают `NetworkDisabled`.
- Живой `ppkg update` идёт по HTTPS ЦЕЛИКОМ, включая ~13 МБ `Packages.gz` (issue #19: сообщённой
  стойки TLS-транспорта на много-МБ потоках на текущем TCP-стеке нет; пин — харнесс `lx_tlsbig`,
  диагностика — строки `Package_Fetcher(tls): stage=done|stall …`). Живой харнесс `lx_livetest`
  отказывается стартовать на cleartext-конфиге, поэтому PASS не может быть «случайно по HTTP».
- Индекс RAM-only: полный Debian ≈ 150 MiB декомпрессированного — потолок по памяти,
  при превышении чистый отказ.
- **Негативные E2E-кейсы (issue #32, t23).** Локальное зеркало `tools/mini_repo.py` содержит шесть
  suite'ов: `stable` (корректный и подписанный тестовым якорем), `tampered-index` (подпись валидна,
  но отдаваемый `Packages` заменён на файл **той же длины** с другим SHA-256), `tampered-deb`
  (метаданные корректны, `.deb` тоже равной длины, но не тот), `unsigned` (подписей нет),
  `untrusted` (подписан непроверенным ключом) и `stale` (корректный, но более старый triplet —
  принимается; это демонстрация известного пробела, NOTE, а не PASS security-свойства).
  Ин-гостевые проверки живут в `selftest_lx.rs`
  (`run_apt_verify_checks`, feature `lx_selftest`) и печатают `LXSELFTEST apt_verify <case> PASS/FAIL`;
  общий `LXSELFTEST apt_e2e PASS` выдаётся ТОЛЬКО если все они прошли, поэтому один прогон
  `python3 tools/e2e.py local-mirror` доказывает и позитив, и все отказы. Тестовый якорь
  (`src/pkg/openpgp_test_keys.rs`, генерируется `tools/gen_openpgp_testkey.py`) компилируется только
  под `lx_selftest`/`lx_bigindex`/`lx_bigindex_inram` — в обычной сборке тестовый ключ
  недоверенный по построению.
- **Цепочка доверия apt (issue #32, реализовано).** Подпись `InRelease`/`Release.gpg` по
  пиннутому keyring'у → SHA-256 **и** размер `Packages` из подписанного Release (до
  декомпрессии) → SHA-256 **и** размер каждого `.deb` из подписанного индекса (до
  распаковки). Любое несовпадение — жёсткий отказ с одной строкой
  `ppkg: verify FAIL stage=… cause=…` и без обходных путей; зеркало без подписей отвергается
  явно (`AptOpError::Unsigned`). Отличия от `gpgv`: подпись просроченного ключа отвергается,
  частичные длины пакетов не собираются. Остаточные пробелы (нет распространения отзывов,
  replay старого триплета на suite без `Valid-Until`, ручной `pkg`-путь) — в `SECURITY.md`.
- **OpenPGP-верификатор (issue #32, первый шаг серии).** Реализованы и покрыты host-свойствами
  P51–P53 (`host-tests/src/properties/p5{1,2,3}.rs`) чистые модули `openpgp{,_packet,_crypto}.rs`:
  разбор armor/пакетов, проверка `Release.gpg` (detached) и `InRelease` (clearsigned) по
  пиннутому keyring'у, обработка subkey/expiry/revocation/key-flags. Доверие — только к трём
  ключам, закреплённым по v4-фингерпринту в `src/pkg/openpgp_keys.rs` (генерируется
  `tools/gen_debian_keyring.py` из зафиксированного по sha256 `debian-archive-keyring`; рантайм
  ключи не качает). P53 проверяет РЕАЛЬНЫЕ подписи GnuPG внутри закоммиченных блоков (RSA-4096
  SHA-512 self-sig + subkey binding, Ed25519 SHA-256 с легаси OID 1.3.6.1.4.1.11591.15.1).
  Два осознанных отличия от `gpgv`: подпись просроченного ключа отвергается (gpgv её принимает),
  и частичные длины пакетов не собираются, а отвергаются. К `apt.rs` это подключено:
  `ppkg update` проверяет `InRelease`/`Release.gpg` до разбора индекса, сверяет SHA-256 **и
  размер** `Packages` из подписанного Release и каждого `.deb` из подписанного индекса, а
  негативные кейсы прогоняет `run_apt_verify_checks` (см. выше).
