//! Shared Debian package algorithms for the userspace package manager.
//!
//! The modules below compile the original `src/pkg` files directly. Kernel,
//! userspace and host property tests therefore use the same parsers, verification
//! policy, decompression bounds and installation plan. Transport, clocks and
//! filesystem effects belong to the caller.
//!
//! Production builds expose only the committed Debian keyring. The deterministic
//! local-repository keyring requires the explicit `test-repo` Cargo feature; it
//! is never enabled merely by compiling tests.

#![no_std]

extern crate alloc;

// `deb` reports two inflate failures through the kernel's `crate::warn!` macro.
// Match the host-tests shim: preserve format checking without introducing an I/O
// dependency into the pure library. The caller receives the same DebError.
macro_rules! pkg_warn {
    ($($arg:tt)*) => {{ let _ = core::format_args!($($arg)*); }};
}
pub(crate) use pkg_warn as warn;

#[path = "../../../src/pkg/apt_index.rs"]
pub mod apt_index;
#[path = "../../../src/pkg/apt_resolve.rs"]
pub mod apt_resolve;
#[path = "../../../src/pkg/deb.rs"]
pub mod deb;
#[path = "../../../src/pkg/install.rs"]
pub mod install;
#[path = "../../../src/pkg/mirror.rs"]
pub mod mirror;
#[path = "../../../src/pkg/openpgp.rs"]
pub mod openpgp;
#[path = "../../../src/pkg/openpgp_crypto.rs"]
pub mod openpgp_crypto;
#[path = "../../../src/pkg/openpgp_keys.rs"]
pub mod openpgp_keys;
#[path = "../../../src/pkg/openpgp_packet.rs"]
pub mod openpgp_packet;
#[cfg(feature = "test-repo")]
#[path = "../../../src/pkg/openpgp_test_keys.rs"]
pub mod openpgp_test_keys;
#[path = "../../../src/pkg/release_file.rs"]
pub mod release_file;
#[path = "../../../src/pkg/tar.rs"]
pub mod tar;
