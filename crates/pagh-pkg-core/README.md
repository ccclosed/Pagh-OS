# pagh-pkg-core

`no_std` + `alloc` library for the userspace `ppkg`. All package algorithms are
included directly from `../../src/pkg` using `#[path]`; the original files remain
the source used by the kernel and host property tests.

Public modules: `apt_index`, `apt_resolve`, `deb`, `tar`, `install`, `mirror`,
`openpgp`, `openpgp_crypto`, `openpgp_packet`, `openpgp_keys`, `release_file`.
The library provides no network, clock, filesystem or global allocator. Callers
pass downloaded bytes, verification time, trust anchors and archive metadata to
the existing APIs, then execute the resulting install plan through their own
filesystem adapter. Compression limits and verification policy are unchanged.
Inflate diagnostics are discarded through the same formatting shim as the host
tests; decompression failures are still returned as `DebError`.

Default features are empty. Production callers use
`openpgp_keys::DEBIAN_KEYRING`. Only an explicit `test-repo` feature exposes
`openpgp_test_keys`, including `TEST_TRUST_ANCHORS`; neither `cfg(test)` nor any
kernel harness feature enables it. Applications must forward this feature only
for local repository harness builds.

The crate has its own workspace and exactly pins the kernel's compression and
verification dependencies with their `no_std` feature sets. For host checks, run
Cargo from outside the repository and pass an absolute `--manifest-path` to this
crate, so the kernel's ancestor `.cargo/config.toml` does not select its custom
target or `build-std`. Run `cargo test` both with default features and with
`--features test-repo`; existing unit tests in the included modules run against
the same source. The wider property suite remains in `host-tests`.
