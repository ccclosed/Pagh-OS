# `host-tests/` — хост-тесты чистых модулей ядра

Отдельный хост-крейт (`pagh-host-tests`), **исключён из workspace** ядра
(`[workspace].exclude` в корневом `Cargo.toml`): ядро `no_std` bare-metal и не может
хост-компилироваться. Тесты — proptest-свойства P1–P67 (плюс именованные модули вроде
`tty_job`, `kill_target`, `ext2_links`, `procfs_*`, `xhci_hub`, `scm_cmsg`, `fb_abi`,
`input_event`, `usb_rndis`, `cow_ownership`, `page_fault`/`exception_trap`) над чистой
логикой ядра. Номер свойства — не константа: P57–P67 добавлены после 2.22.x, и при
одновременном мерже двух фич номер переезжает на следующий свободный (так P67 стал
свойством терминальной сессии, а P66 осталось за очередью `inputd`).

## Как включается код ядра

`host-tests/src/lib.rs` включает kernel-модули **напрямую** через
`#[path = "../../src/..."]`: `errno`, `stat`, `validate`, `io`, `abi`, `cred`, `kill`, `tty`,
`regs`, `trap_frame`, `signal_frame`, `rand_clock`, `stack`, `elf_classify`, `http`, `wire`,
`dns`, `deb`, `tar`, `install`, `apt_index`, `apt_resolve`, `mirror`, `diag`, `mem`, `dirent`,
`timeconv`, `fd_alloc`, `x509`, `hostname`, `tls_verify`, `tls_chain`, `ca_bundle`, `tls_auth`,
`seed`, `link_walk`, `format_policy`, `nvme_prp`, `ext2/symlink`, `ext2/bounds`, `openpgp{,_crypto,_packet,_keys}`,
`release_file`, `procfs_format`, `usb_desc`, `usb_hid_report`, `usb_rndis_proto`, `xhci_hub`,
`session_route`, `fb_surface`, `fb_abi`, `input_event`, `input_ring`, `vt_abi`, `vt_keys`,
`vtfb_abi`, `cmsg`, `sock_wait`, `sock_shutdown`, `netstats`, `net_if_abi`, `compat_guard`,
`mount_choice`, `scrollback`, `as_refs`, `memory/cow`, `memory/pat`, `shell/{shadow,identity_db,
lxpath,getopt,ppkg_progress}` — тесты исполняют точный исходник ядра (нет копий и дрейфа).
Полный и авторитетный список — `#[path = "../../src/…"]`-инклюды в `host-tests/src/lib.rs`
(эта строка — карта, а не источник истины). Плюс no-op `warn!`-шим и `extern crate alloc`.
Эти модули обязаны быть только `core`+`alloc`.

## Структура

| Путь | Роль |
|---|---|
| `Cargo.toml` | Зависимости зеркалят ядро: `miniz_oxide =0.8.9`, `ruzstd =0.8.3` (без default features — иначе тянет `twox-hash`, которого нет в графе ядра), `xz4rust =0.2.1`; dev-dep `proptest = "1"` |
| `.cargo/config.toml` | Переопределяет `build.target` (хардкод `x86_64-pc-windows-msvc`) и расширяет `build-std` — cargo КОНКАТЕНИРУЕТ наследуемые массивы, очистить `-Zbuild-std` из корневого конфига нельзя |
| `src/lib.rs` | Ядро харнесса: `#[path]`-инклюды, список тест-модулей `p01`–`p67` (плюс именованные `tty_job`, `kill_target`, `ext2_links`, `link_walk_paths`, `nvme_io`, `at_random`, `signal_stop`, `procfs_*`, `xhci_hub`, `scm_cmsg`, `cow_ownership`, …), `det_rng`, `chain_der`, `p29_fixtures`, `bigindex` |
| `src/properties/p01.rs` … `p67.rs` | по файлу на свойство (`ls host-tests/src/properties/p*.rs`): DMA share/unshare, консервация PMM, контекст-фреймы, ext2 sizing/roundtrip, классификация ELF, парсинг HTTP/DNS/deb/tar, apt index/resolve, dirent, конверсия времени, fd-аллокация, xz/zstd (P29), сигнальный ABI (P42), DER-ридер + X.509-время (P43), парсер сертификатов (P44), hostname/SAN (P45), подписи сертификатов (P46), цепочка + clock gate (P47), CA-бандл (P48), server-auth + `CertificateVerify` (P49), OpenPGP-верификация метаданных репозитория (P51–P55), креды и POSIX-права (P56), hardening-находки аудита 2026-11-13 (P57), фаза 1 «группы отдельно от root» (P58), пробуждение блокирующего AF_UNIX read (P59), `shutdown(2)` (P60), setuid/setgid-on-exec и login-креды (P61), `/etc/shadow` + `$6$` SHA-512-crypt (P62), non-root фаза 2: sticky-каталоги (P63) и сетевой admission-гейт (P64), блокирующая доставка AF_UNIX (P65), очередь `inputd` (P66), терминальная kernel-сессия — маршрут/поверхность/ABI `vtfb` (P67). |
| `src/properties/det_rng.rs`, `chain_der.rs` | Общие хелперы: детерминированный RNG (вынесен из P46) и сборка синтетических DER-цепочек (вынесена из P47) |
| `src/properties/p44_fixture_root.rs`, `p44_fixture_leaf.rs` | `@generated` фикстуры сертификатов для P44 |
| `src/properties/p29_fixtures.rs` | ~226 KB `@generated` const-массивов байтов. НЕ редактировать руками |
| `src/bigindex.rs` | 60k-станзовый apt-index репро (диагностика краша #14) |
| `proptest-regressions/` | Персистентные regression-кейсы proptest (`p15`, `p17`, `p44`, `p47`, `p49`, `p51`, `p52`, `p58`, `p60`, `p63`, `ext2_links`, `link_walk_paths`, `nvme_io`, `pat_wc_flags`, `procfs_maps`, `procfs_pid`) |

## Запуск

```sh
make test                    # = python3 tools/host_tests.py
cd host-tests && cargo test  # напрямую
```

CI-джоба `host-tests` гоняет на `nightly-2026-07-12`.

## Грабли

- `host-tests/.cargo/config.toml` хардкодит `x86_64-pc-windows-msvc`; на Linux/WSL явный
  `--target <host>` от `tools/host_tests.py` его перекрывает — «голый» `cargo test` в чекауте
  непортабелен.
- `p29_fixtures.rs` регенерируется `gen_fixtures.py` (нужен Python 3.14 — `compression.zstd`);
  генератор авторитетен, т.к. компрессоры питона не совпадают с декомпрессорами под тестом.
- `#[path]`-инклюды: рефактор ядра может сломать хост-сборку (обратно — безопасно).
- `ruzstd` держать с `default-features = false`.
