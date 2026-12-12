//! Обработка Debian-пакетов (компоненты дизайна 8–10).

/// Эффектный фронтенд пакетного менеджера `apt`: по имени `update`/`install`/
pub mod apt;
/// Чистый парсер индекса `Packages` + lookup-индекс (сторона чтения `apt install`).
pub mod apt_index;
/// Чистый резолвер зависимостей поверх [`apt_index`] (сторона планирования
pub mod apt_resolve;
pub mod deb;
pub mod install;
/// Эффектный ext2-инсталлятор (`Package_Installer`, компонент 10). Kernel-only:
pub mod install_fs;
/// Чистый разбор host-аргумента `apt setmirror` (обработка префикса URL-схемы).
pub mod mirror;
pub mod tar;

/// Чистая политика OpenPGP-верификации метаданных репозитория (issue #32):
pub mod openpgp;
/// Чистая OpenPGP-криптография, используемая [`openpgp`]: правило дайджеста
/// v4-подписи, проверка RSA PKCS#1 v1.5 / EdDSA / ECDSA над этим дайджестом и
/// локальный SHA-1 только для v4-фингерпринтов (`sha1`-крейт не вендорится).
pub mod openpgp_crypto;
/// Чистый слой OpenPGP-пакетов: ASCII armor (CRC24), framing пакетов, публичные
/// Только `core` + `alloc`, panic-free и bounded — `#[path]`-включается
pub mod openpgp_packet;

/// СГЕНЕРИРОВАННЫЙ Debian-keyring (`tools/gen_debian_keyring.py`): доверенные
pub mod openpgp_keys;

/// Чистый парсер тела Debian `Release`/`InRelease` (issue #32): поля, которые
pub mod release_file;

/// СГЕНЕРИРОВАННЫЙ E2E *test* trust anchor (`tools/gen_openpgp_testkey.py`):
/// локального тестового зеркала — `lx_selftest` (apt E2E-проверки) и `lx_bigindex`
/// так что обычное ядро — и live-mirror harness `lx_livetest`, который должен
#[cfg(any(
    feature = "lx_selftest",
    feature = "lx_bigindex",
    feature = "lx_bigindex_inram",
    feature = "lx_apt_bench"
))]
pub mod openpgp_test_keys;
