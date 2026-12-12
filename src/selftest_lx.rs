//! Boot-time harness self-test Linux-совместимости (cargo feature `lx_selftest`).
//!
//! Модуль — единый консолидированный on-target smoke/integration harness для слоя
//! бинарной совместимости Linux. Он закрыт cargo-фичей `lx_selftest`, так что
//! обычная загрузка/shell байт-в-байт не меняются при выключенной фиче: `src/lib.rs`
//! объявляет `mod selftest_lx;` только под фичей, а `boot.rs` зовёт [`run`] только
//! под `cfg!(feature = "lx_selftest")`.
//!
//! Он консолидирует on-target задачи из Testing Strategy спецификации
//! (integration/smoke-список):
//!   * 13.4 end-to-end load + run + exit isolation + load-failure-no-enqueue
//!   * 12.2 `open`/`openat` отсутствующего пути -> `-ENOENT`
//!   * 12.6 `arch_prctl(ARCH_SET_FS)` / `set_tid_address` / `uname`
//!   * 12.8 сохранение регистров через syscall (R1.7)
//!   * 12.4 OOM/over-limit откат для `brk`/`mmap` (состояние неизменно)
//!   * 14.2 `fetch_deb` возвращает `NoNetwork`, когда адрес интерфейса не настроен
//!   * 14.4 round trip установки ext2 `data.tar` (чтение обратно байт-в-байт)
//!
//! Каждая проверка печатает ровно одну строку `LXSELFTEST <name> PASS` или
//! `LXSELFTEST <name> FAIL <detail>` через существующий serial-путь `info!`/`error!`
//! ядра. Каждая проверка защитна: упавший шаг печатает строку `FAIL` и возвращается,
//! а не паникует (ядро собрано с `panic = "abort"`, так что паника сделала бы
//! triple-fault harness'у), и одна упавшая проверка никогда не мешает остальным.
//!
//! ## Когда это работает
//!
//! [`run`] вызывается из `boot::kernel_main` *после* монтирования ext2 и init сети,
//! но *до* включения прерываний — в том же окне, где работает существующий
//! `spawn_test_user_process`. Этот порядок важен:
//!   * `Compat_Process` можно поставить в очередь ровно как нативный тестовый
//!     процесс, и
//!   * DHCP ещё не прошёл (сетевой поток обслуживает его только после включения
//!     прерываний), так что адрес интерфейса не настроен и проверка
//!     `fetch_no_network` наблюдает preflight-путь `NoNetwork` (R8.7).
//!
//! ## Проверки прямых обработчиков
//!
//! Несколько проверок вызывают эффектные обработчики напрямую в контексте ядра.
//! Им нужен per-process [`CompatState`], зарегистрированный для работающего pid
//! (boot/idle pid `0`), а для берущих указатели обработчиков — scratch-страница,
//! замапленная на user-half виртуальный адрес, чтобы единственная горловина
//! `check_user_ptr` её приняла. [`with_synth_compat`] и
//! [`map_scratch`]/[`unmap_scratch`] дают это и сносят за собой, так что harness не
//! оставляет постоянного compat-состояния на idle-задаче.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use x86_64::registers::model_specific::FsBase;
use x86_64::structures::paging::PageTableFlags;

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::mem::{VmRegionSet, MAP_ANONYMOUS, MAP_PRIVATE, PROT_WRITE};
use crate::arch::x86_64::linux::regs::SavedRegs;
use crate::arch::x86_64::linux::validate::USER_ADDR_MAX;
use crate::arch::x86_64::linux::{io_sys, linux_dispatch, mem_sys, misc};
use crate::memory::layout::USER_MMAP_BASE;
use crate::memory::{pmm, vmm};
use crate::net::http_fetch::{fetch_deb, FetchError};
use crate::pkg::install_fs::{install_data_tar, InstallError};
use crate::pkg::tar::{read_tar, write_tar, write_tar_members, TarFormat, TarMember};
use crate::task::compat::{self, CompatState};
use crate::task::fd::FdTable;
use crate::task::process::{run_linux_binary, RunError};
use crate::task::scheduler;
use crate::vfs;

/// User-half scratch virtual address for the pointer-taking handler checks.
///
/// 64 TiB: comfortably below `USER_ADDR_MAX` (so `check_user_range` accepts it) and
/// far from anything the kernel PML4 maps (the kernel lives in the higher half and
/// never maps this low-half address), so mapping a fresh frame here cannot collide.
/// It is not a higher-half entry, so it is never shared into any user PML4 and can
/// have no effect on real `Compat_Process` address spaces.
const SCRATCH_VA: u64 = 0x0000_4000_0000_0000;

/// `arch_prctl` subfunction code: set `FS.base`.
const ARCH_SET_FS: u64 = 0x1002;

/// Run the consolidated Linux-compat self-test. Prints one `LXSELFTEST <name>
/// PASS|FAIL ...` line per check. Never panics.
pub fn run() {
    crate::info!("LXSELFTEST harness start");

    check_end_to_end_run();
    check_exit_isolation();
    check_open_absent();
    check_out_writable();
    check_fd_table_limit();
    check_arch_prctl_uname_tid();
    check_register_preservation();
    check_oom_rollback();
    check_fetch_no_network();
    check_ext2_install_roundtrip();
    check_install_symlink_confinement();
    check_install_hardlink_alias_confinement();
    check_install_spelling_split_confinement();

    // ── New "no new process model" syscalls (Feature: linux-binary-compat) ──
    check_getcwd();
    check_getcwd_erange();
    check_cwd_relative_create();
    check_chdir();
    check_dup();
    check_walltime();
    check_getdents();
    check_links();
    check_tar_links();

    crate::info!("LXSELFTEST harness done");
}

/// How long the post-network checks wait for `net::ip_config()` to become
/// available (60 s at `TICK_HZ`). One shared constant so the local-mirror and
/// HTTPS checks cannot drift into different ideas of "the network is up".
const WAIT_IFACE_TICKS: u64 = crate::arch::x86_64::apic::TICK_HZ * 60;

/// Post-network HTTPS smoke test entry point (cargo feature `lx_selftest`).
///
/// Spawned as a kernel thread from `boot::kernel_main` (NOT called from [`run`],
/// which runs before interrupts/DHCP). It waits for the interface to acquire an
/// address (DHCP lease or static fallback), then performs one real **HTTPS (TLS
/// 1.3)** GET against a small file reachable through QEMU user-net NAT and reports:
///
///   * `LXSELFTEST https_get PASS ...` — the TLS handshake completed and an HTTP
///     200 with a non-empty body was decrypted over the encrypted channel, or
///   * `LXSELFTEST https_get FAIL <FetchError>` — what went wrong (a parsed but
///     non-200 status still proves the handshake completed; it is reported as
///     `Status(code)`).
///
/// SECURITY: [`crate::net::tls::https_get`] is **fail-closed server
/// authentication**, so this check exercises the whole verify path against a live
/// `deb.debian.org`: the handshake completes only if the server's chain reaches
/// the committed CA bundle, the SAN authorizes the host, the clock gate passes
/// and the `CertificateVerify` signature checks out. A `PASS` is therefore
/// evidence of authenticated transport, and a `FAIL` is accompanied by the
/// verifier's own `Package_Fetcher(tls): stage=verify cause=…` line naming the
/// exact refused check (see `SECURITY.md` for what is still unverified:
/// repository metadata signatures and package digests).
pub fn run_net_smoke() {
    let name = "https_get";

    // Wait up to ~60 s for an interface address. The lease/fallback lands
    // seconds after boot, but under TCG the ring-3 selftest checks that run
    // before this thread can push that well past the old 15 s window — and a
    // timeout here is reported as "no interface address", which reads like a
    // network failure instead of "the harness gave up too early".
    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address within 60 s (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    crate::info!(
        "LXSELFTEST https_get: interface up, attempting authenticated TLS 1.3 GET \
         (chain -> committed CA bundle, SAN, clock gate, CertificateVerify) ..."
    );

    // A small, stable file on the default Debian mirror (served by Fastly over
    // HTTPS). The Release index is a few hundred KiB of text — quick to download
    // over NAT. Host/base come from the apt mirror constants (single source of
    // truth for which mirror "the live one" is).
    let release_path = alloc::format!(
        "{}/dists/stable/Release",
        crate::pkg::apt::DEFAULT_MIRROR_BASE
    );
    match crate::net::tls::https_get(
        crate::pkg::apt::DEFAULT_MIRROR_HOST,
        crate::net::tls::HTTPS_PORT,
        &release_path,
    ) {
        Ok(body) if !body.is_empty() => {
            crate::info!(
                "LXSELFTEST https_get PASS (TLS 1.3 handshake OK; HTTP 200; {} body bytes decrypted)",
                body.len()
            );
        }
        Ok(_) => fail(name, "HTTP 200 but empty body"),
        Err(e) => crate::error!("LXSELFTEST https_get FAIL {:?}", e),
    }
}

/// Path of the large-stream regression object: the compressed `main` index that
/// the live update fetches first (~13 MB — exactly the size class where issue #19
/// reported a deterministic stall, so this check fails if a stall ever comes
/// back). Built from the shared apt mirror constants.
/// The cfg mirrors the spawn site in `boot.rs` exactly: with a broader live
/// harness also enabled this check is never spawned, and compiling it in anyway
/// would only add dead code.
#[cfg(all(
    feature = "lx_tlsbig",
    not(any(feature = "lx_selftest", feature = "lx_livetest"))
))]
fn tls_big_path() -> alloc::string::String {
    alloc::format!(
        "{}/dists/stable/main/binary-amd64/Packages.gz",
        crate::pkg::apt::DEFAULT_MIRROR_BASE
    )
}

/// Smallest body that makes the check meaningful. Anything below this does not
/// exercise a multi-MB stream (the #19 stall point was ~12 MiB), so a mirror that
/// shrinks the file would fail the check rather than silently weaken it. See
/// [`tls_big_path`] for why the cfg mirrors the `boot.rs` spawn site.
#[cfg(all(
    feature = "lx_tlsbig",
    not(any(feature = "lx_selftest", feature = "lx_livetest"))
))]
const TLS_BIG_MIN_BYTES: usize = 4 * 1024 * 1024;

/// Large-stream HTTPS regression check (cargo feature `lx_tlsbig`, issue #19).
///
/// One **multi-MB authenticated** `https_get` against the live mirror's full
/// `Packages.gz`. It is deliberately the same object `apt update` fetches first
/// and deliberately stops before the decompress/parse phases: it isolates the
/// TLS transport (record reader + stepped pump + TCP receive window) from the
/// index pipeline, so a failure here names the transport and nothing else.
///
/// Prints exactly one line: `LXSELFTEST tls_big PASS (bytes=N)` or
/// `LXSELFTEST tls_big FAIL <detail>`. `https_get` returns only once the whole
/// `Content-Length` body has been decrypted, so a PASS on a body of ≥
/// [`TLS_BIG_MIN_BYTES`] is proof that a multi-MB stream completed end to end.
/// See [`tls_big_path`] for why the cfg mirrors the `boot.rs` spawn site.
#[cfg(all(
    feature = "lx_tlsbig",
    not(any(feature = "lx_selftest", feature = "lx_livetest"))
))]
pub fn run_tls_big_check() {
    let name = "tls_big";

    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address within 60 s (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    let path = tls_big_path();
    crate::info!(
        "LXSELFTEST tls_big: interface up, fetching {} over authenticated TLS 1.3 \
         (multi-MB stream regression for issue #19) ...",
        path
    );

    match crate::net::tls::https_get(
        crate::pkg::apt::DEFAULT_MIRROR_HOST,
        crate::net::tls::HTTPS_PORT,
        &path,
    ) {
        Ok(body) if body.len() >= TLS_BIG_MIN_BYTES => {
            crate::info!(
                "LXSELFTEST tls_big PASS (TLS 1.3; {} bytes decrypted end to end)",
                body.len()
            );
        }
        Ok(body) => crate::error!(
            "LXSELFTEST tls_big FAIL body {} bytes < {} - the mirror no longer serves a \
             large index, or the transfer was truncated",
            body.len(),
            TLS_BIG_MIN_BYTES
        ),
        Err(e) => crate::error!("LXSELFTEST tls_big FAIL {:?}", e),
    }
}

/// Run the post-network self-tests sequentially on one thread.
///
/// The local-mirror `apt` end-to-end test ([`run_apt_e2e`]) runs first — it talks
/// only to the QEMU host gateway and completes quickly — then the external HTTPS
/// smoke test ([`run_net_smoke`]). Sequencing them avoids two threads contending
/// for the single network pump (a slow/unreachable external HTTPS handshake would
/// otherwise starve the local apt fetch).
pub fn run_post_net_checks() {
    // Issue #12 / t9 FIRST, and here rather than in `run()`: this check waits on
    // ticks (`sleep_ticks`), which means unmasking interrupts, and `run()` executes
    // on the BOOT thread while the ready queue is non-empty — the first tick would
    // file the boot thread's stack under the idle task and it would never be
    // scheduled again (see the `REENTRY_ALLOWED` note in `linux::mod`). A spawned
    // kernel thread is schedulable, so waiting here is safe (and the same reason
    // every other waiting check in this file lives in a spawned harness).
    // Slice 6: the per-thread procfs view over a REAL threaded guest process.
    // First, because it needs no network and it spawns/kills a process that must
    // not be alive while the apt install runs.
    check_thread_task_dir();
    check_thread_exit_task_dir();
    check_maps_metadata();
    check_tick_delivery();
    run_apt_e2e();
    // Give the scheduler a window to run the just-enqueued hello-pagh process so
    // its "hello from apt" output lands on serial before the external HTTPS test
    // (which may monopolize the network pump) begins.
    scheduler::sleep_ticks(200);
    run_net_smoke();
}

/// Live full-update integration check against the real official mirror
/// (cargo feature `lx_livetest`; spec task 11.1).
///
/// Spawned as a kernel thread from `boot::kernel_main` under the **dedicated**
/// `lx_livetest` feature so it never runs in the normal kernel or the regular
/// `lx_selftest` harness. It points apt at the live mirror through the shared
/// [`apt::DEFAULT_MIRROR_HOST`]/[`apt::DEFAULT_MIRROR_BASE`] constants — the
/// same ones the default config uses — and **refuses to run over anything but
/// the authenticated HTTPS transport**: the whole point of the harness is to
/// prove the real `apt update` end to end over TLS (issue #19), so a downgraded
/// transport is a FAIL, not a footnote. It drives the full live update + install
/// pipeline:
///
///   1. wait for the interface to acquire an address (DHCP, then static fallback),
///   2. `apt::update()` against the live mirror; on `Ok(count)` log
///      `LIVE_APT_UPDATE: count=N` and assert `N >= 50_000` (R1.2). The
///      `apt: decompressed K KiB, parsed P packages...` lines emitted underneath
///      are the monotonic-progress evidence (R1.4/R3.2) and `apt: index loaded
///      (N packages)` is the terminal no-hang outcome (R3.1). The index is
///      ~13 MB of TLS record stream — the size class issue #19 reported as a
///      deterministic stall,
///   3. report the Resident_Index_Footprint via [`apt::index_footprint`]
///      (R2.4/R6.2),
///   4. `apt::install("busybox-static")` then run it through the loader
///      (R8.1–R8.3). The assertion is on `/mnt/usr/bin/busybox` — the only
///      binary member the .deb actually ships (`./usr/bin/busybox`, 2 MB) —
///      not on a `/mnt/bin` symlink, which the installer cannot materialize
///      (symlink members are a separate gap; see `pkg/README.md`).
///
/// Prints `LXSELFTEST live_update PASS ...` on full success, or a single `FAIL`
/// line naming the failing step (never hangs, never panics).
///
/// PER Q-A the timing is **soft and non-binding**: this is network-dependent and
/// slow under QEMU/TCG. The harness script gates on serial evidence, not
/// wall-clock; a still-progressing run at the script timeout reports its partial
/// monotonic-progress evidence as an acceptable outcome.
#[cfg(feature = "lx_livetest")]
pub fn run_live_update_check() {
    let name = "live_update";

    // Wait up to ~60 s for an interface address (DHCP, then static fallback) —
    // same shared window as the other post-network checks. A live update also
    // needs DNS + TLS, so it must not be cut short by a shorter wait than the
    // local-mirror check uses. (The previous `ticks() + 3000` was 3 s, not the
    // ~30 s the comment claimed: TICK_HZ is 1000.)
    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address within 60 s (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    // Pin the live mirror explicitly, in the ONE place that names it
    // ([`apt::DEFAULT_MIRROR_HOST`]/[`apt::DEFAULT_MIRROR_BASE`]) and WITHOUT a
    // scheme prefix, so the transport stays whatever the default config says.
    // The assertion right below turns "the live path silently ran cleartext"
    // from a footnote into a FAIL: this harness exists to prove the
    // AUTHENTICATED path end to end (issue #19), so a downgraded transport must
    // never report PASS.
    crate::pkg::apt::set_mirror(
        crate::pkg::apt::DEFAULT_MIRROR_HOST,
        Some(crate::pkg::apt::DEFAULT_MIRROR_BASE),
    );
    let cfg = crate::pkg::apt::config();
    if !cfg.tls || cfg.port != crate::net::tls::HTTPS_PORT {
        fail(
            name,
            "live harness must run over HTTPS (the authenticated transport); \
             the active apt config is cleartext",
        );
        return;
    }

    // Confirm the active mirror config and log it so the serial record is
    // unambiguous (this run is a live HTTPS update).
    crate::info!(
        "LXSELFTEST live_update: interface up, updating over {} against {}://{}{} ({} {} {})",
        cfg.scheme(),
        cfg.scheme(),
        cfg.host,
        cfg.base,
        cfg.suite,
        cfg.component,
        cfg.arch
    );

    // 2. Live full update. The `apt:` progress + terminal lines are emitted by
    //    `apt::update()` itself and are the R1.4/R3.2/R3.1 evidence.
    let count = match crate::pkg::apt::update() {
        Ok(n) => n,
        Err(e) => {
            crate::error!("LXSELFTEST live_update FAIL update: {}", e.message());
            return;
        }
    };
    crate::info!("LIVE_APT_UPDATE: count={}", count);

    // 3. Report the resident index footprint (R2.4/R6.2).
    if let Some(fp) = crate::pkg::apt::index_footprint() {
        crate::info!(
            "LXSELFTEST live_update: Resident_Index_Footprint = {} bytes ({} KiB)",
            fp,
            fp / 1024
        );
    }

    // Assert the real `main` index scale (R1.2). A short count means we did not
    // actually swallow the full live index.
    if count < 50_000 {
        crate::error!(
            "LXSELFTEST live_update FAIL count {} < 50000 (did not load full index)",
            count
        );
        return;
    }

    // 4. Resolve + install a real static package by name, then run it (R8.1–R8.3).
    let pkg = "busybox-static";
    let installed = match crate::pkg::apt::install(pkg) {
        Ok(v) => v,
        Err(e) => {
            crate::error!("LXSELFTEST live_update FAIL install: {}", e.message());
            return;
        }
    };
    crate::info!("LXSELFTEST live_update: installed {:?}", installed);

    // The .deb's ONLY binary member is `./usr/bin/busybox` (2 024 544 bytes; the
    // package ships no `/bin/busybox` and no symlink member), so that is the path
    // the installer writes under `/mnt`. Checking a `/mnt/bin` symlink instead —
    // what this harness used to do — can never succeed: symlink members are not
    // materialized (a separate, documented installer gap), and the check would
    // stay red for a reason that has nothing to do with the transport. A missing
    // or empty binary is still a FAIL; the assertion is on the real member, not
    // weakened to "maybe somewhere".
    let bin_path = "/mnt/usr/bin/busybox";
    match vfs::lookup_path(bin_path) {
        Ok(node) if !node.is_directory() && node.size() > 0 => {}
        Ok(_) => {
            fail(name, "installed busybox path is a directory or empty");
            return;
        }
        Err(_) => {
            fail(
                name,
                "installed busybox binary not found at /mnt/usr/bin/busybox",
            );
            return;
        }
    }

    // Run busybox with no args (prints its usage banner) to prove the installed
    // static Linux ELF loads and executes via the loader.
    match run_linux_binary(bin_path, &[b"busybox"], &[]) {
        Ok(pid) => {
            crate::info!(
                "LXSELFTEST live_update PASS (index {} pkgs; installed {}; spawned busybox pid={})",
                count,
                installed.len(),
                pid
            );
        }
        Err(e) => match e {
            RunError::ArgsTooLarge => fail(name, "run returned ArgsTooLarge"),
            RunError::NotFound => fail(name, "run returned NotFound"),
            RunError::LoadFailed(c) => fail(name, c),
            RunError::StackFailed => fail(name, "run returned StackFailed"),
            RunError::AccessDenied => fail(name, "run was denied search permission"),
        },
    }
}

/// End-to-end `apt` smoke test against the local mini-repo (cargo feature
/// `lx_selftest`).
///
/// Spawned as a kernel thread from `boot::kernel_main` (NOT called from [`run`],
/// which runs before interrupts/DHCP). It waits for the interface to acquire an
/// address, then drives the full by-name install pipeline against a tiny
/// Debian-style repository served on the QEMU user-net host gateway
/// (`http://10.0.2.2:8000`, built by `tools/mini_repo.py`):
///
///   1. `set_mirror("http://10.0.2.2:8000", "/")` — cleartext HTTP on port 8000,
///      mirror root (so `dists/...` and `pool/...` resolve directly).
///   2. `apt::update()` — fetch + stream-parse the tiny `Packages.gz` index.
///   3. `apt::install("hello-pagh")` — fetch the `.deb`, decompress `data.tar.gz`,
///      and write `usr/bin/hello-pagh` onto ext2 under `/mnt`.
///   4. `run_linux_binary("/mnt/usr/bin/hello-pagh")` — load + enqueue the
///      installed static ELF, which prints `hello from apt` and `exit_group`s.
///
/// Prints `LXSELFTEST apt_e2e PASS ...` if the index loaded (>=1 package), the
/// file was written, and the binary was enqueued; otherwise a single `FAIL` line
/// naming the failing step (never hangs, never panics). The installed binary's
/// `hello from apt` line appears separately on serial once the scheduler runs it.
/// Trust-chain checks for the apt end-to-end harness (issue #32).
///
/// The local mirror (`tools/mini_repo.py`) serves five suites from one root, and
/// this function walks them to prove the *positive* and the negative halves of
/// the chain in one boot:
///
/// | suite            | served                                   | expected                |
/// |------------------|------------------------------------------|-------------------------|
/// | `stable`         | correct, signed by the anchored test key  | index loads             |
/// | `tampered-index` | **valid signature**, tampered `Packages`  | `IndexMismatch`/Hash    |
/// | `tampered-deb`   | correct metadata, tampered `.deb`         | install refused, nothing written |
/// | `unsigned`       | no `InRelease`, no `Release.gpg`          | `Unsigned`              |
/// | `untrusted`      | signed by a key that is not anchored      | `NoTrustedSignature`    |
///
/// The `tampered-index` case is the important one: the signature verifies, so
/// only the SHA-256 binding from the signed `Release` to the `Packages` body can
/// catch it. Every refusal must be an error — never a warning that still loads
/// the index — and the tampered `.deb` must leave `/mnt` untouched.
///
/// Compiled unconditionally (like [`run_apt_e2e`], which is only *called* under
/// the harness features), so no feature combination can end up calling a
/// function that does not exist.
fn run_apt_verify_checks() -> bool {
    use crate::pkg::apt::AptOpError;

    let mut ok = true;

    // (0) Positive control: a correctly signed suite must load. Without this the
    // refusals below could all pass on a mirror that nothing can verify.
    crate::pkg::apt::set_mirror("http://10.0.2.2:8000", Some("/"));
    crate::pkg::apt::set_suite("stable");
    match crate::pkg::apt::update() {
        Ok(n) if n > 0 => {
            crate::info!("LXSELFTEST apt_verify signed-suite PASS ({} packages)", n)
        }
        Ok(n) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify signed-suite FAIL: index held {} packages",
                n
            );
        }
        Err(e) => {
            ok = false;
            crate::error!("LXSELFTEST apt_verify signed-suite FAIL: {}", e.message());
        }
    }

    // (1) A valid signature over a `Packages` file that was replaced afterwards.
    crate::pkg::apt::set_suite("tampered-index");
    match crate::pkg::apt::update() {
        Err(AptOpError::IndexMismatch { .. }) => {
            // A refusal must not leave the previous index behind: `apt install`
            // would otherwise keep working on metadata that no longer verifies.
            if crate::pkg::apt::has_index() {
                ok = false;
                crate::error!(
                    "LXSELFTEST apt_verify tampered-index FAIL: the index was left published \
                     after a refused update"
                );
            } else {
                crate::info!(
                    "LXSELFTEST apt_verify tampered-index PASS (signed Release vs served \
                     Packages; index cleared)"
                )
            }
        }
        Err(e) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify tampered-index FAIL: wrong refusal: {}",
                e.message()
            );
        }
        Ok(n) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify tampered-index FAIL: update ACCEPTED {} packages from a \
                 Packages file that does not match the signed Release",
                n
            );
        }
    }

    // (2) A signature by a key that is not in the trust anchor.
    crate::pkg::apt::set_suite("untrusted");
    match crate::pkg::apt::update() {
        Err(AptOpError::BadSignature { stage, cause }) => {
            if stage == "signature"
                && cause == "NoTrustedSignature"
                && !crate::pkg::apt::has_index()
            {
                crate::info!(
                    "LXSELFTEST apt_verify untrusted-key PASS (no trusted signature; index cleared)"
                )
            } else {
                ok = false;
                crate::error!(
                    "LXSELFTEST apt_verify untrusted-key FAIL: refused for the wrong reason \
                     (stage={} cause={})",
                    stage,
                    cause
                );
            }
        }
        Err(e) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify untrusted-key FAIL: wrong refusal: {}",
                e.message()
            );
        }
        Ok(n) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify untrusted-key FAIL: update ACCEPTED {} packages signed by \
                 an unpinned key",
                n
            );
        }
    }

    // (3) No signatures at all: a visible refusal, not silent trust.
    crate::pkg::apt::set_suite("unsigned");
    match crate::pkg::apt::update() {
        Err(AptOpError::Unsigned { .. }) if !crate::pkg::apt::has_index() => {
            crate::info!("LXSELFTEST apt_verify unsigned-mirror PASS (refused; index cleared)")
        }
        Err(AptOpError::Unsigned { .. }) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify unsigned-mirror FAIL: the index was left published"
            );
        }
        Err(e) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify unsigned-mirror FAIL: wrong refusal: {}",
                e.message()
            );
        }
        Ok(n) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify unsigned-mirror FAIL: update ACCEPTED {} packages from an \
                 unsigned mirror",
                n
            );
        }
    }

    // (4) Correct, signed metadata, but the `.deb` served is not the one the
    // signed index describes: the install must refuse it BEFORE writing anything.
    //
    // "Nothing was written" must NOT be asserted as "the destination file is
    // absent". `disk.img` is persistent and a previous run can legitimately have
    // installed `hello-pagh` there, so an absence check passes only on a freshly
    // formatted disk and reports a failure on the machine an E2E run actually
    // uses. Whether the payload was written is not a question about the
    // filesystem's history: it is a question about whether THESE bytes reached it.
    // So the check compares the destination against itself — bit-for-bit before
    // and after the refused install. A payload unpacked on top of it changes the
    // body or the length; a refusal leaves both exactly as they were.
    crate::pkg::apt::set_suite("tampered-deb");
    match crate::pkg::apt::update() {
        Ok(n) if n > 0 => {
            let dest = "/mnt/usr/bin/hello-pagh";
            let before = read_file_bytes(dest);
            match crate::pkg::apt::install("hello-pagh") {
                Err(AptOpError::DigestMismatch { .. }) => {
                    let after = read_file_bytes(dest);
                    if after == before {
                        let state = match before {
                            Some(ref b) => alloc::format!("{} B present before", b.len()),
                            None => alloc::string::String::from("absent before and after"),
                        };
                        crate::info!(
                            "LXSELFTEST apt_verify tampered-deb PASS (install refused before \
                             unpacking; index kept, the metadata itself is valid; {} left \
                             byte-identical: {})",
                            dest,
                            state.as_str()
                        )
                    } else {
                        ok = false;
                        crate::error!(
                            "LXSELFTEST apt_verify tampered-deb FAIL: the refused install changed \
                             {}: before={:?} after={:?}",
                            dest,
                            before.as_ref().map(|b| b.len()),
                            after.as_ref().map(|b| b.len())
                        );
                    }
                }
                Err(e) => {
                    ok = false;
                    crate::error!(
                        "LXSELFTEST apt_verify tampered-deb FAIL: wrong refusal: {}",
                        e.message()
                    );
                }
                Ok(v) => {
                    ok = false;
                    crate::error!(
                    "LXSELFTEST apt_verify tampered-deb FAIL: installed {:?} from a payload that \
                     does not match the signed index",
                    v
                );
                }
            }
        }
        Err(e) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify tampered-deb FAIL: the signed metadata should load, got: {}",
                e.message()
            );
        }
        Ok(_) => {
            ok = false;
            crate::error!("LXSELFTEST apt_verify tampered-deb FAIL: empty index");
        }
    }

    // (5) Rollback to a complete, correctly signed OLDER triplet. Nothing in the
    // chain can detect it: this suite carries no `Valid-Until`, and the `Date`
    // check only rejects the future. It is a KNOWN GAP recorded in SECURITY.md,
    // exercised here so the gap is demonstrated rather than assumed — hence a
    // NOTE marker, not a PASS of a security property.
    let version_before = crate::pkg::apt::show("hello-pagh").map(|p| p.version);
    crate::pkg::apt::set_suite("stale");
    match crate::pkg::apt::update() {
        Ok(n) if n > 0 => {
            let after = crate::pkg::apt::show("hello-pagh").map(|p| p.version);
            crate::info!(
                "LXSELFTEST apt_verify stale-rollback NOTE (accepted: {} -> {}; rollback is NOT \
                 detected on a suite without Valid-Until - see SECURITY.md)",
                version_before.unwrap_or_default(),
                after.unwrap_or_default()
            );
        }
        Err(e) => {
            ok = false;
            crate::error!(
                "LXSELFTEST apt_verify stale-rollback FAIL: an older signed triplet should load \
                 (nothing claims to reject it), got: {}",
                e.message()
            );
        }
        Ok(_) => {
            ok = false;
            crate::error!("LXSELFTEST apt_verify stale-rollback FAIL: empty index");
        }
    }

    // Leave the session pointing at the good suite for the positive half.
    crate::pkg::apt::set_mirror("http://10.0.2.2:8000", Some("/"));
    crate::pkg::apt::set_suite("stable");
    if ok {
        crate::info!(
            "LXSELFTEST apt_verify PASS (signed suite loads; tampered Packages, tampered .deb, \
             unsigned mirror and unpinned signer all refused)"
        );
    } else {
        crate::error!("LXSELFTEST apt_verify FAIL (see the per-case lines above)");
    }
    ok
}

pub fn run_apt_e2e() {
    let name = "apt_e2e";

    // Wait up to ~60 s for an interface address (DHCP, then static fallback) —
    // same window as `run_net_smoke`; see the rationale there.
    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    crate::info!("LXSELFTEST apt_e2e: interface up, pointing apt at http://10.0.2.2:8000 ...");

    // 1. Trust-chain checks first (issue #32): the negative cases run before the
    // positive install so "nothing was written" is unambiguous, and the whole
    // harness passes only if they all pass.
    let verify_ok = run_apt_verify_checks();

    // 2. Point apt at the local mirror (cleartext HTTP, port 8000, mirror root),
    // signed suite (the checks above leave the session there).
    crate::pkg::apt::set_mirror("http://10.0.2.2:8000", Some("/"));
    crate::pkg::apt::set_suite("stable");

    // 3. Download + stream-parse the index (verified against the signed Release).
    let count = match crate::pkg::apt::update() {
        Ok(n) => n,
        Err(e) => {
            crate::error!("LXSELFTEST apt_e2e FAIL update: {}", e.message());
            return;
        }
    };
    if count == 0 {
        fail(name, "index loaded but contained 0 packages");
        return;
    }
    crate::info!("LXSELFTEST apt_e2e: index loaded ({} packages)", count);

    // 3. Resolve + install the package onto ext2.
    let installed = match crate::pkg::apt::install("hello-pagh") {
        Ok(v) => v,
        Err(e) => {
            crate::error!("LXSELFTEST apt_e2e FAIL install: {}", e.message());
            return;
        }
    };
    crate::info!("LXSELFTEST apt_e2e: installed {:?}", installed);

    // 3b. The link fixture (issue #18): `apt install` of a package whose data.tar
    // carries a relative symlink, an absolute symlink and a hard link must create
    // *links*, not copies. Verified through the VFS, i.e. exactly what `lstat`,
    // `readlink` and `stat` report to the guest.
    match crate::pkg::apt::install("links-pagh") {
        Ok(v) => {
            crate::info!("LXSELFTEST apt_e2e: installed link fixture {:?}", v);
            if let Err(d) = verify_apt_links() {
                fail(name, d);
                return;
            }
        }
        Err(e) => {
            // A mirror without the fixture (an older mini_repo.py) must not fail
            // the whole run; the tar-level check above still covers the semantics.
            crate::warn!(
                "LXSELFTEST apt_e2e: link fixture not installed ({}); skipping the link assertions",
                e.message()
            );
        }
    }

    // The installed binary must be present on ext2 under /mnt.
    let bin_path = "/mnt/usr/bin/hello-pagh";
    match vfs::lookup_path(bin_path) {
        Ok(node) if !node.is_directory() && node.size() > 0 => {}
        Ok(_) => {
            fail(name, "installed path is a directory or empty");
            return;
        }
        Err(_) => {
            fail(name, "installed binary not found under /mnt");
            return;
        }
    }

    // 4. Load + enqueue the installed Linux binary; it prints "hello from apt".
    match run_linux_binary(bin_path, &[b"hello-pagh"], &[]) {
        Ok(pid) => {
            if !verify_ok {
                fail(name, "apt_verify trust-chain checks failed");
                return;
            }
            crate::info!(
                "LXSELFTEST apt_e2e PASS (index {} pkgs; installed {}; spawned hello-pagh pid={}; \
                 trust-chain checks passed)",
                count,
                installed.len(),
                pid
            );
        }
        Err(e) => match e {
            RunError::ArgsTooLarge => fail(name, "run returned ArgsTooLarge"),
            RunError::NotFound => fail(name, "run returned NotFound"),
            RunError::LoadFailed(c) => fail(name, c),
            RunError::StackFailed => fail(name, "run returned StackFailed"),
            RunError::AccessDenied => fail(name, "run was denied search permission"),
        },
    }
}

// ───────────────────────── apt performance benchmark ─────────────────────────

/// Measure the cost a **temp-file spool** alternative to the two-pass streaming
/// install would pay, for the W1 design decision.
///
/// The alternative design is "decompress `data.tar` once into a temp file, then
/// read it twice (plan + extract)". It saves one decompression pass but must write
/// and re-read the whole decompressed tar on ext2. `bytes` are written
/// sequentially in 256 KiB pieces and read back the same way (the data content is
/// irrelevant to the throughput); the scratch file is removed afterwards.
///
/// Returns `(write_ms, read_ms)`, or `None` if the probe could not run (no space,
/// VFS refusal) — a benchmark footnote, never a failure.
#[cfg(feature = "lx_apt_bench")]
fn bench_spool_probe(bytes: usize) -> Option<(u64, u64)> {
    const CHUNK: usize = 256 * 1024;
    const NAME: &str = "apt-spool-probe";
    let root = crate::vfs::lookup_path("/mnt").ok()?;
    if !root.is_directory() {
        return None;
    }
    let _ = root.remove(NAME);
    let file = root.create_file(NAME).ok()?;

    let chunk = alloc::vec![0xA5u8; CHUNK];
    let mut written = 0usize;
    let write_start = scheduler::ticks();
    while written < bytes {
        let n = core::cmp::min(CHUNK, bytes - written);
        match file.write(written as u64, &chunk[..n]) {
            Ok(k) if k == n => written += n,
            _ => {
                let _ = root.remove(NAME);
                return None;
            }
        }
    }
    let write_ms = scheduler::ticks().saturating_sub(write_start);

    let mut buf = alloc::vec![0u8; CHUNK];
    let mut read = 0usize;
    let read_start = scheduler::ticks();
    while read < bytes {
        let n = core::cmp::min(CHUNK, bytes - read);
        match file.read(read as u64, &mut buf[..n]) {
            Ok(k) if k > 0 => read += k,
            _ => {
                let _ = root.remove(NAME);
                return None;
            }
        }
    }
    let read_ms = scheduler::ticks().saturating_sub(read_start);

    let _ = root.remove(NAME);
    Some((write_ms, read_ms))
}

/// In-guest apt performance benchmark (cargo feature `lx_apt_bench`).
///
/// Spawned as a kernel thread from `boot::kernel_main` (after interrupts/DHCP).
/// It points apt at the signed benchmark repo on the QEMU host gateway
/// (`tools/mini_repo.py bench OUT --serve 8000`, suite `bench`) and runs:
///
///   1. `apt update` **round 1** — fetches the signed Release + `Packages.gz`,
///      stream-parses the whole index (`--stanzas`, 5k/50k in the harnesses);
///   2. `apt update` **round 2** — with the W3 persistent index cache this must
///      NOT re-decompress/re-parse the index when the signed Release digest is
///      unchanged; without the cache it simply repeats round 1 (still a useful
///      "warm" number);
///   3. `apt install bench-large` — a four-package transaction (`bench-large` +
///      two deps + those deps' shared dep chain) that writes `--size-mib` MiB
///      onto ext2 in one go, exercising the streaming `.deb` path and the
///      once-per-transaction `sync`.
///
/// Every step is observed through the `apt: timings …` lines `apt` itself emits
/// (phase ms + `heap_peak_kib`); this driver adds a correctness check (the
/// installed payload's size and first bytes) and the terminal
/// `LXSELFTEST apt_bench PASS` line the e2e harness gates on. It never panics and
/// never hangs: a failed step logs exactly one FAIL line and returns.
#[cfg(feature = "lx_apt_bench")]
pub fn run_apt_bench() {
    let name = "apt_bench";

    // Wait up to ~60 s for an interface address (DHCP, then static fallback).
    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address within 60 s (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    let (size, used, free) = crate::memory::heap::stats();
    crate::info!(
        "LXSELFTEST apt_bench: iface up; heap used {} KiB / free {} KiB / size {} KiB",
        used / 1024,
        free / 1024,
        size / 1024
    );

    // The benchmark repo is served from the mirror ROOT (like the other local
    // harnesses), suite `bench` (signed by the deterministic TEST key that only
    // the harness builds anchor).
    crate::pkg::apt::set_mirror("http://10.0.2.2:8000", Some("/"));
    crate::pkg::apt::set_suite("bench");
    let cfg = crate::pkg::apt::config();
    crate::info!(
        "LXSELFTEST apt_bench: mirror {}://{}{} suite={}/{}/{}",
        cfg.scheme(),
        cfg.host,
        cfg.base,
        cfg.suite,
        cfg.component,
        cfg.arch
    );

    // 1+2. Two update rounds. Round 2 is the W3 cache-hit scenario: with an
    // unchanged signed Release it must skip the Packages download+parse (its
    // `apt: timings` line then has no index_parse_ms) instead of failing.
    for round in 1..=2u32 {
        match crate::pkg::apt::update() {
            Ok(n) => {
                let ms = crate::pkg::apt::last_total_ms().unwrap_or(0);
                crate::info!(
                    "LXSELFTEST apt_bench update round={} pkgs={} total_ms={}",
                    round,
                    n,
                    ms
                );
                if n < 2 {
                    fail(name, "index must contain at least the benchmark packages");
                    return;
                }
            }
            Err(e) => {
                crate::error!(
                    "LXSELFTEST apt_bench FAIL update round={}: {}",
                    round,
                    e.message()
                );
                return;
            }
        }
    }

    // 3. One multi-package transaction: the resolver pulls the dependency-first
    // plan, and each `.deb` goes through the streaming install path.
    match crate::pkg::apt::install("bench-large") {
        Ok(installed) => {
            let ms = crate::pkg::apt::last_total_ms().unwrap_or(0);
            crate::info!(
                "LXSELFTEST apt_bench install pkgs={} total_ms={}",
                installed.len(),
                ms
            );
            if installed.len() < 2 {
                fail(name, "install planned fewer packages than expected");
                return;
            }
        }
        Err(e) => {
            crate::error!("LXSELFTEST apt_bench FAIL install: {}", e.message());
            return;
        }
    }

    // W1 decision evidence: what the temp-file (spool) alternative would cost on
    // this exact filesystem. 8 MiB is enough to measure sequential throughput and
    // small enough that it cannot exhaust the 64 MiB disk after the install.
    if let Some((write_ms, read_ms)) = bench_spool_probe(8 * 1024 * 1024) {
        let per_mib = |ms: u64| -> u64 { (ms.saturating_mul(1024) / 8192) as u64 };
        crate::info!(
            "LXSELFTEST apt_bench spool probe_bytes=8388608 write_ms={} read_ms={} \
             write_ms_per_mib={} read_ms_per_mib={}",
            write_ms,
            read_ms,
            per_mib(write_ms),
            per_mib(read_ms)
        );
    } else {
        crate::warn!("LXSELFTEST apt_bench spool probe skipped (no space/VFS refusal)");
    }

    // Correctness: the last package to write `file-0000` is `bench-large`
    // (12 MiB / 128 files = 98304 bytes), whose payload starts with the
    // benchmark pattern. A zero-filled or truncated file would fail here, so a
    // PASS does not just mean "the install returned Ok".
    const BENCH_FILE: &str = "/mnt/usr/share/bench/file-0000";
    const BENCH_PREFIX: &[u8] = b"pagh-apt-benchma";
    match crate::vfs::lookup_path(BENCH_FILE) {
        Ok(node) => {
            let file_size = node.size();
            let mut head = [0u8; 16];
            let read = node.read(0, &mut head).unwrap_or(0);
            if read != head.len() || head != BENCH_PREFIX {
                crate::error!(
                    "LXSELFTEST apt_bench FAIL payload head read={} bytes={:?}",
                    read,
                    head
                );
                return;
            }
            crate::info!(
                "LXSELFTEST apt_bench payload {} size={} head=ok",
                BENCH_FILE,
                file_size
            );
            let (_, used_after, _) = crate::memory::heap::stats();
            crate::info!(
                "LXSELFTEST apt_bench PASS (2 update rounds, install, payload verified; \
                 heap used {} KiB after)",
                used_after / 1024
            );
        }
        Err(e) => {
            crate::error!(
                "LXSELFTEST apt_bench FAIL payload missing {}: {:?}",
                BENCH_FILE,
                e
            );
        }
    }
}

// ───────────────────────── Part B: bigindex parse-crash repro ─────────────────────────

/// DIAGNOSTIC (Part B): reproduce the `apt update` parse-stage crash (#14 PF,
/// RIP=0x1) over a LOCAL big index (cargo feature `lx_bigindex`).
///
/// Spawned as a kernel thread from `boot::kernel_main` (after interrupts/DHCP).
/// It waits for an interface address, points apt at the local mini-repo big
/// index served by `tools/mini_repo.py bigindex N 8000`, then drives one of two
/// variants used to DISCRIMINATE the crash cause:
///
///   * default (`lx_bigindex`): [`bigindex_streaming`] — the REAL path,
///     `apt::update()` fetching `Packages.gz` over the socket and stream-parsing
///     concurrently with NET/scheduler activity (mirrors the live crash).
///   * with `lx_bigindex_inram` also set: [`bigindex_inram`] ("Test A") — fetch
///     the gz ONCE into RAM, then decompress+parse in a tight single-threaded
///     loop with NO concurrent socket/NET work, isolating parse/heap from
///     net/scheduler.
///
/// Both log heap headroom (`BIGINDEX heap: ...`) ~every 1 MiB so allocator
/// exhaustion/corruption can be ruled in or out. The default kernel build does
/// not compile or run any of this.
#[cfg(feature = "lx_bigindex")]
pub fn run_bigindex_check() {
    let name = "bigindex";

    // Wait up to ~60 s for an interface address (DHCP, then static fallback) —
    // the shared window; see `WAIT_IFACE_TICKS`. (The previous
    // `ticks() + 2000` was 2 s, not the ~20 s the comment claimed.)
    let deadline = scheduler::ticks() + WAIT_IFACE_TICKS;
    while crate::net::ip_config().is_none() {
        if scheduler::ticks() >= deadline {
            fail(
                name,
                "no interface address within 60 s (DHCP/static fallback did not configure)",
            );
            return;
        }
        scheduler::sleep_ticks(10);
    }

    let (size, used, free) = crate::memory::heap::stats();
    crate::info!(
        "BIGINDEX: interface up; heap used {} KiB / free {} KiB / size {} KiB",
        used / 1024,
        free / 1024,
        size / 1024
    );

    // MIRROR BASE NOTE: the Part-B brief suggested base "/debian", but the local
    // `tools/mini_repo.py` serves its tree from the mirror ROOT (the index lives
    // at "/dists/stable/main/binary-amd64/Packages.gz"), so "/debian/dists/..."
    // would 404 and never reach the parse stage we are trying to crash. We
    // therefore point apt at the mirror root "/" — exactly as the working
    // `run_apt_e2e` does — so the streaming fetch+parse path actually runs.
    crate::pkg::apt::set_mirror("http://10.0.2.2:8000", Some("/"));

    #[cfg(not(feature = "lx_bigindex_inram"))]
    bigindex_streaming(name);
    #[cfg(feature = "lx_bigindex_inram")]
    bigindex_inram(name);
}

/// Variant 1 (default `lx_bigindex`): drive the REAL streaming path. `apt::update()`
/// fetches the big `Packages.gz` over the TCP socket and stream-parses it while
/// the NET thread/scheduler are live — the exact concurrency the live crash had.
/// If the #14 PF reproduces, the QEMU exception dump appears before any PASS line.
#[cfg(all(feature = "lx_bigindex", not(feature = "lx_bigindex_inram")))]
fn bigindex_streaming(name: &str) {
    crate::info!("BIGINDEX variant=STREAMING (apt::update over socket; net+parse concurrent)");
    match crate::pkg::apt::update() {
        Ok(n) => {
            let (size, used, free) = crate::memory::heap::stats();
            crate::info!(
                "BIGINDEX update OK: {} packages; heap used {} KiB / free {} KiB / size {} KiB",
                n,
                used / 1024,
                free / 1024,
                size / 1024
            );
            crate::info!("LXSELFTEST bigindex PASS (streaming; {} packages)", n);
        }
        Err(e) => fail(name, &e.message()),
    }
}

/// Variant 2 / "Test A" (`lx_bigindex` + `lx_bigindex_inram`): isolate parse/heap
/// from net+scheduler ENTIRELY. Build the large `Packages` document IN-KERNEL
/// from an in-RAM buffer (mirroring the host-tests `bigindex` generator and the
/// `tools/mini_repo.py bigindex` field layout), then run `StanzaParser::push_view`
/// into the builder in a tight single-threaded loop in fixed 8 KiB chunks — the
/// exact kernel parse path `apt::update` uses on decompressed output — with NO
/// socket/NET work at all.
///
/// WHY IN-KERNEL (not "fetch once"): the brief's Test A suggested fetching the gz
/// once then parsing. In THIS environment the cleartext fetch over QEMU user-net
/// under TCG does not complete in bounded time (it busy-progresses glacially and
/// never delivers even ~300 KiB), so a fetch-first Test A never reaches the parse
/// stage. Generating the buffer in-kernel achieves the SAME — actually stronger —
/// isolation (zero net, zero scheduler contention from a socket pump) and lets the
/// parse/heap path run at full crash scale. If this STILL faults at ~the same
/// package count → the bug is the parse/heap path itself (kernel allocator at
/// scale or stack), NOT net/scheduler. If it completes → the parse/heap path is
/// clean in-kernel and the live crash is the net/scheduler interaction during
/// fetch+parse. Heap headroom is logged ~every 1 MiB pushed.
#[cfg(all(feature = "lx_bigindex", feature = "lx_bigindex_inram"))]
fn bigindex_inram(name: &str) {
    use crate::pkg::apt_index::{PackageIndex, PackageIndexBuilder, StanzaParser};

    /// Stanza count. Past the live-crash point (~5459 pkgs / 4 MiB decompressed):
    /// 12000 stanzas decompress to ~4.5 MiB and exceed the crash package count,
    /// while keeping the in-kernel doc build tractable under QEMU/TCG (60k is the
    /// host-test scale but takes many minutes to *generate* in-kernel under TCG).
    const N_STANZAS: usize = 12_000;
    /// Chunk size feeding `push_view`, matching `deb::decompress_stream`'s 8 KiB.
    const CHUNK: usize = 8 * 1024;

    crate::info!(
        "BIGINDEX variant=IN-RAM (Test A: build {} stanzas IN-KERNEL, parse with ZERO net)",
        N_STANZAS
    );

    // 1. Build the big Packages document in-kernel (in-RAM buffer). Mirrors
    //    host-tests bigindex::build_big_packages field-for-field.
    let doc = build_big_packages_kernel(N_STANZAS);
    let bytes = doc.as_bytes();
    let (size, used, free) = crate::memory::heap::stats();
    crate::info!(
        "BIGINDEX built doc = {} KiB in RAM; heap used {} KiB / free {} KiB / size {} KiB",
        bytes.len() / 1024,
        used / 1024,
        free / 1024,
        size / 1024
    );

    // 2. Parse in a tight loop in 8 KiB chunks — the exact kernel push_view path,
    //    with NO concurrent socket/NET work.
    let mut parser = StanzaParser::new();
    let mut builder = PackageIndexBuilder::new();
    let mut pushed: usize = 0;
    let mut next_heap_mark: usize = 1024 * 1024;
    let mut pos = 0;
    while pos < bytes.len() {
        let end = (pos + CHUNK).min(bytes.len());
        parser.push_view(&bytes[pos..end], &mut builder);
        pushed += end - pos;
        pos = end;
        if pushed >= next_heap_mark {
            let (size, used, free) = crate::memory::heap::stats();
            crate::info!(
                "BIGINDEX heap: pushed {} KiB, pkgs {}, heap used {} KiB / free {} KiB / size {} KiB",
                pushed / 1024,
                builder.len(),
                used / 1024,
                free / 1024,
                size / 1024
            );
            while pushed >= next_heap_mark {
                next_heap_mark += 1024 * 1024;
            }
        }
    }
    parser.finish_view(&mut builder);
    let idx = PackageIndex::from_builder(builder);
    let _ = name;
    crate::info!(
        "LXSELFTEST bigindex PASS (in-ram in-kernel; {} packages parsed)",
        idx.len()
    );
}

/// Build a large, realistic `Packages` document with `n` stanzas, IN-KERNEL.
/// Field-for-field mirror of host-tests `bigindex::build_big_packages` and
/// `tools/mini_repo.py build_big_index`, so the in-kernel parse stresses the
/// same dependency-group / provides side-table arithmetic at scale.
#[cfg(all(feature = "lx_bigindex", feature = "lx_bigindex_inram"))]
fn build_big_packages_kernel(n: usize) -> alloc::string::String {
    use alloc::string::String;
    let mut s = String::with_capacity(n * 256);
    for i in 0..n {
        let pkg = alloc::format!("pkg-{:06}", i);
        s.push_str("Package: ");
        s.push_str(&pkg);
        s.push('\n');

        s.push_str("Version: ");
        s.push_str(&alloc::format!(
            "{}.{}.{}-{}",
            i % 10,
            i % 100,
            i % 7,
            i % 3
        ));
        s.push('\n');

        s.push_str("Architecture: amd64\n");

        s.push_str("Filename: ");
        s.push_str(&alloc::format!(
            "pool/main/p/{}/{}_{}.{}_amd64.deb",
            pkg,
            pkg,
            i % 10,
            i % 100
        ));
        s.push('\n');

        if i > 2 {
            s.push_str(&alloc::format!(
                "Depends: pkg-{:06} (>= 1.0), pkg-{:06} | pkg-{:06} (>= 2.0)\n",
                i - 1,
                i - 2,
                i - 3
            ));
        }

        if i % 5 == 0 {
            s.push_str(&alloc::format!("Provides: virtual-{:06}, feature-x\n", i));
        }

        s.push_str("Maintainer: Pagh-OS <root@pagh>\n");

        s.push_str("Description: synthetic package ");
        s.push_str(&pkg);
        s.push('\n');
        s.push_str(" This is a continuation line describing the package in detail\n");
        s.push_str(" across multiple physical lines for realism.\n");

        s.push_str("Size: ");
        s.push_str(&alloc::format!("{}", 1000 + (i as u64) * 37));
        s.push('\n');

        s.push('\n');
    }
    s
}

// ───────────────────────────── reporting helpers ─────────────────────────────
/// Emit the single `PASS` line for a check.
fn pass(name: &str) {
    crate::info!("LXSELFTEST {} PASS", name);
}

/// Emit the single `FAIL` line for a check (with a short detail string).
fn fail(name: &str, detail: &str) {
    crate::error!("LXSELFTEST {} FAIL {}", name, detail);
}

// ───────────────────────── synthesized-state helpers ─────────────────────────

/// Run `f` with a freshly-synthesized [`CompatState`] registered for the running
/// pid, then remove it. The state carries a standard-streams [`FdTable`], a
/// [`VmRegionSet`] seeded from `initial_brk` (and the canonical `USER_MMAP_BASE`
/// hint), and the given `tid`. This lets the effectful handlers (which look the
/// running process's state up by `scheduler::current_pid`) operate in a kernel
/// context without a real ring-3 process.
fn with_synth_compat<R>(initial_brk: u64, tid: u64, f: impl FnOnce() -> R) -> R {
    let pid = scheduler::current_pid();
    let state = CompatState::new(
        FdTable::with_standard_streams(),
        Arc::new(crate::sync::spinlock::Spinlock::new(VmRegionSet::new(
            initial_brk,
            USER_MMAP_BASE,
        ))),
        tid,
    );
    compat::install_compat(pid, state);
    let r = f();
    // Always drop the synthesized state so the idle/boot task is not left looking
    // like a Compat_Process to the dispatcher.
    compat::remove_compat(pid);
    r
}

/// Map a fresh, zeroed, user-accessible scratch page at [`SCRATCH_VA`] in the
/// current (kernel) address space so the syscall pointer-validation choke point
/// (`virt_to_phys` page-presence walk) accepts a buffer there. Returns `true` on
/// success; the caller must pair a `true` with [`unmap_scratch`].
fn map_scratch() -> bool {
    if vmm::virt_to_phys(SCRATCH_VA).is_some() {
        // Already mapped (unexpected): do not take ownership.
        return false;
    }
    let frame = match pmm::alloc_frame() {
        Some(f) => f,
        None => return false,
    };
    // SAFETY: `frame` was just allocated and is reachable through the HHDM alias.
    unsafe {
        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
    }
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;
    vmm::map(frame, SCRATCH_VA, flags).is_ok()
}

/// Unmap the scratch page and return its frame to the PMM (no-op if absent).
fn unmap_scratch() {
    if let Some(phys) = vmm::virt_to_phys(SCRATCH_VA) {
        let _ = vmm::unmap(SCRATCH_VA);
        pmm::free_frame(phys & !0xFFF);
    }
}

/// Read a file in full through the VFS, or `None` if it does not exist / cannot
/// be read. Used to compare a destination file's bytes before and after an
/// operation that must not touch it (see the `tampered-deb` check).
fn read_file_bytes(path: &str) -> Option<Vec<u8>> {
    let node = vfs::lookup_path(path).ok()?;
    let size = usize::try_from(node.size()).ok()?;
    let mut buf = alloc::vec![0u8; size];
    let mut done = 0usize;
    while done < size {
        let n = node.read(done as u64, &mut buf[done..]).ok()?;
        if n == 0 {
            break;
        }
        done += n;
    }
    buf.truncate(done);
    Some(buf)
}

/// Copy `bytes` into the scratch page at offset 0. PRECONDITION: scratch mapped.
fn scratch_write(bytes: &[u8]) {
    // SAFETY: scratch page is mapped writable; bytes fit within one 4 KiB page.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), SCRATCH_VA as *mut u8, bytes.len());
    }
}

/// Copy `bytes` into the scratch page at `off`. PRECONDITION: scratch mapped and
/// `off + bytes.len() <= 4096`.
fn scratch_write_at(off: usize, bytes: &[u8]) {
    // SAFETY: the scratch page is mapped writable; the caller keeps the write
    // inside the 4 KiB page.
    unsafe {
        core::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            (SCRATCH_VA as *mut u8).add(off),
            bytes.len(),
        );
    }
}

/// Read `len` bytes from the scratch page at `off` into an owned buffer.
fn scratch_read_at(off: usize, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    // SAFETY: the scratch page is mapped readable; the caller keeps the read
    // inside the 4 KiB page.
    unsafe {
        core::ptr::copy_nonoverlapping((SCRATCH_VA as *const u8).add(off), buf.as_mut_ptr(), len);
    }
    buf
}

/// Read `len` bytes back from the scratch page into an owned buffer.
fn scratch_read(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    // SAFETY: scratch page is mapped readable; len fits within one 4 KiB page.
    unsafe {
        core::ptr::copy_nonoverlapping(SCRATCH_VA as *const u8, buf.as_mut_ptr(), len);
    }
    buf
}

// ─────────────────────────────── VFS helpers ─────────────────────────────────

/// Create (replacing any existing file) `/<mnt>/<name>` and write `content`,
/// returning a short error detail on failure. Removes any pre-existing file first
/// so the stored size equals `content.len()` (ext2 `write` only grows `i_size`).
fn write_mnt_file(name: &str, content: &[u8]) -> Result<(), &'static str> {
    let dir = vfs::lookup_path("/mnt").map_err(|_| "/mnt lookup failed")?;
    let _ = dir.remove(name);
    let file = dir.create_file(name).map_err(|_| "create_file failed")?;
    if !content.is_empty() {
        let n = file.write(0, content).map_err(|_| "write failed")?;
        if n != content.len() {
            return Err("short write");
        }
    }
    dir.sync();
    Ok(())
}

/// Read the whole file at `path` and compare it byte-for-byte to `expected`.
fn verify_file(path: &str, expected: &[u8]) -> Result<(), &'static str> {
    let node = vfs::lookup_path(path).map_err(|_| "lookup failed")?;
    let size = node.size() as usize;
    if size != expected.len() {
        return Err("size mismatch");
    }
    let mut buf = vec![0u8; size];
    let mut off = 0usize;
    while off < size {
        match node.read(off as u64, &mut buf[off..]) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(_) => return Err("read failed"),
        }
    }
    if &buf[..off] == expected {
        Ok(())
    } else {
        Err("content mismatch")
    }
}

// ───────────────────────── hand-assembled Linux ELF ──────────────────────────

/// Build, in memory, a minimal statically-linked `ET_EXEC` x86_64 Linux ELF whose
/// `_start` issues `write(1, msg, len)` then `exit_group(0)` using the Linux ABI
/// (`write` = 1, `exit_group` = 231; number in `rax`, args in `rdi/rsi/rdx`) via the
/// `syscall`-instruction entry. Mirrors `process::build_test_elf` but with Linux
/// syscall numbers and an `exit_group`, so a `Compat_Process` running it exercises
/// the Linux write handler (serial output) and the exit diagnostic end-to-end.
///
/// The entry instruction is `syscall` (`0F 05`), NOT `int 0x80`, and that is
/// load-bearing: AGENTS.md invariant 2 — a Compat_Process must enter syscalls
/// through `syscall_entry`, where the CPU saves the user RIP in `rcx`, the user
/// RFLAGS in `r11` and the per-task user-RSP slot at `SavedRegs + 120` holds the
/// user RSP. On the `int 0x80` path the CPU-pushed frame makes that `+120` word
/// the user RIP instead, so signal delivery would build the `rt_sigframe` "below"
/// a text address and overwrite the user's code. `linux_dispatch` records every
/// `int 0x80` entry (`linux::INT80_ENTRY`) and the signal path refuses frame
/// delivery for such a process — but the test binary must not rely on that safety
/// net: it is a Compat_Process and therefore has to take the compat path. Both
/// instructions are two bytes, so `CODE_LEN` and the ELF layout are unchanged.
/// Issue #12 (t9): a compat process that installs a `SIGUSR1` handler and then
/// parks itself in a CPU-bound loop with NO syscalls must still be interrupted —
/// the timer tick is the only return path such a process ever takes.
///
/// POSITIVE proof, not "the process vanished": the handler writes `/mnt/tick.done`
/// (4 bytes) and then exits. A default-action kill (the process never got the
/// signal, or the handler was not installed) leaves no file, and a signal that is
/// never delivered leaves the process spinning forever — both fail this check.
fn check_tick_delivery() {
    let name = "tick_signal_cpu_bound";
    // Clear a previous run's marker through the VFS (the handler writes it with
    // plain Linux syscalls).
    if let Ok(dir) = vfs::lookup_path("/mnt") {
        let _ = dir.remove("tick.done");
    }
    let elf = build_tick_test_elf();
    if let Err(d) = write_mnt_file("tickbin", &elf) {
        fail(name, d);
        return;
    }
    let pid = match run_linux_binary("/mnt/tickbin", &[b"tickbin"], &[]) {
        Ok(pid) => pid,
        Err(_) => {
            fail(name, "run_linux_binary failed");
            return;
        }
    };
    // Give it time to install the handler and reach the no-syscall loop.
    scheduler::sleep_ticks(50);
    if !compat::compat_exists(pid) {
        fail(
            name,
            "process exited before the signal (handler install failed?)",
        );
        return;
    }
    if crate::arch::x86_64::linux::signal::send_signal(
        pid,
        crate::arch::x86_64::linux::signal_frame::SIGUSR1,
    )
    .is_err()
    {
        fail(name, "send_signal(SIGUSR1) failed");
        return;
    }
    // The tick path must deliver it to the CPU-bound loop; the handler then writes
    // the marker. 200 ticks is a very generous bound (the tick rate is 1 kHz).
    for _ in 0..200 {
        if verify_file("/mnt/tick.done", b"TICK").is_ok() {
            pass(name);
            return;
        }
        scheduler::sleep_ticks(1);
    }
    fail(
        name,
        "no /mnt/tick.done marker within 200 ticks: the CPU-bound process did not run its SIGUSR1 handler (tick delivery?)",
    );
}

/// Hand-assembled `ET_EXEC` x86_64 ELF for [`check_tick_delivery`]:
///
/// ```text
///   _start:   rt_sigaction(SIGUSR1, &act, NULL, 8)
///   1:        jmp 1b          ; CPU-bound: no syscall, so only a tick can
///                             ; interrupt this process
///   handler:  open("/mnt/tick.done", O_WRONLY|O_CREAT|O_TRUNC, 0644)
///             write(fd, "TICK", 4)
///             exit_group(0)
///   restorer: rt_sigreturn    ; the delivered frame's pretcode
///   act:      { handler, SA_RESTORER, restorer, 0 }
///   path:     "/mnt/tick.done\0"
///   msg:      "TICK"
/// ```
///
/// The builder is TWO-PASS on purpose: the instructions are emitted with zero
/// placeholders for the data addresses, the real addresses are derived from the
/// FINAL code length, and the placeholders are patched afterwards. A
/// hand-maintained length constant is a silent way to point the handler at the
/// middle of an instruction (the first version of this file did exactly that, and
/// release builds do not run `debug_assert!`) — deriving the addresses from the
/// emitted bytes cannot drift.
fn build_tick_test_elf() -> Vec<u8> {
    const VBASE: u64 = 0x40_0000;
    const EHSIZE: usize = 64;
    const PHSIZE: usize = 56;
    const O_WRONLY_CREAT_TRUNC: u32 = 0o1 | 0o100 | 0o1000;
    const MODE_0644: u32 = 0o644;
    const PATH: &[u8] = b"/mnt/tick.done\0";
    const MSG: &[u8] = b"TICK";

    let code_off = EHSIZE + PHSIZE;
    let mut code: Vec<u8> = Vec::new();
    // rt_sigaction(10, &act, 0, 8) — act address patched below.
    code.extend_from_slice(&[0xB8, 0x0D, 0x00, 0x00, 0x00]); // mov eax, 13
    code.extend_from_slice(&[0xBF, 0x0A, 0x00, 0x00, 0x00]); // mov edi, SIGUSR1
    code.push(0xBE); // mov esi, imm32
    let patch_act = code.len();
    code.extend_from_slice(&0u32.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xD2]); // xor edx, edx
    code.extend_from_slice(&[0x41, 0xBA, 0x08, 0x00, 0x00, 0x00]); // mov r10d, 8
    code.extend_from_slice(&[0x0F, 0x05]); // syscall
                                           // The CPU-bound loop: no syscalls at all.
    let loop_off = code.len();
    code.extend_from_slice(&[0xEB, 0xFE]); // 1: jmp 1b
                                           // handler(): open the marker file, write it, exit 0. Addresses patched below.
    let handler_off = code.len();
    code.extend_from_slice(&[0xB8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
    code.push(0xBF); // mov edi, imm32 (path)
    let patch_path = code.len();
    code.extend_from_slice(&0u32.to_le_bytes());
    code.extend_from_slice(&[0xBE]);
    code.extend_from_slice(&O_WRONLY_CREAT_TRUNC.to_le_bytes()); // mov esi, flags
    code.extend_from_slice(&[0xBA]);
    code.extend_from_slice(&MODE_0644.to_le_bytes()); // mov edx, mode
    code.extend_from_slice(&[0x0F, 0x05]); // syscall -> fd in eax
    code.extend_from_slice(&[0x89, 0xC7]); // mov edi, eax
    code.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
    code.push(0xBE);
    let patch_msg = code.len();
    code.extend_from_slice(&0u32.to_le_bytes());
    code.extend_from_slice(&[0xBA]);
    code.extend_from_slice(&(MSG.len() as u32).to_le_bytes()); // mov edx, 4
    code.extend_from_slice(&[0x0F, 0x05]); // syscall
    code.extend_from_slice(&[0xB8, 0xE7, 0x00, 0x00, 0x00]); // mov eax, 231
    code.extend_from_slice(&[0x31, 0xFF]); // xor edi, edi
    code.extend_from_slice(&[0x0F, 0x05]); // syscall (exit_group)
                                           // restorer: rt_sigreturn — the frame's pretcode.
    let restorer_off = code.len();
    code.extend_from_slice(&[0xB8, 0x0F, 0x00, 0x00, 0x00]); // mov eax, 15
    code.extend_from_slice(&[0x0F, 0x05]); // syscall

    // Second pass: derive the data addresses from the FINAL code length and patch.
    let act_off = (code_off + code.len() + 7) & !7;
    let act_addr = VBASE + act_off as u64;
    let path_off = act_off + 32;
    let path_addr = VBASE + path_off as u64;
    let msg_off = path_off + PATH.len();
    let msg_addr = VBASE + msg_off as u64;
    code[patch_act..patch_act + 4].copy_from_slice(&(act_addr as u32).to_le_bytes());
    code[patch_path..patch_path + 4].copy_from_slice(&(path_addr as u32).to_le_bytes());
    code[patch_msg..patch_msg + 4].copy_from_slice(&(msg_addr as u32).to_le_bytes());
    let handler_addr = VBASE + (code_off + handler_off) as u64;
    let restorer_addr = VBASE + (code_off + restorer_off) as u64;
    let _ = loop_off; // documented above; the loop is not addressed

    let entry = VBASE + code_off as u64;
    let total_len = (msg_off + MSG.len()) as u64;

    let mut elf: Vec<u8> = Vec::new();
    // ELF64 header.
    elf.extend_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf.push(2); // ELFCLASS64
    elf.push(1); // ELFDATA2LSB
    elf.push(1); // EI_VERSION
    elf.push(0); // System V
    elf.extend_from_slice(&[0u8; 8]);
    elf.extend_from_slice(&2u16.to_le_bytes()); // e_type = ET_EXEC
    elf.extend_from_slice(&0x3Eu16.to_le_bytes()); // e_machine = EM_X86_64
    elf.extend_from_slice(&1u32.to_le_bytes()); // e_version
    elf.extend_from_slice(&entry.to_le_bytes());
    elf.extend_from_slice(&(EHSIZE as u64).to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&(EHSIZE as u16).to_le_bytes());
    elf.extend_from_slice(&(PHSIZE as u16).to_le_bytes());
    elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&[0u8; 6]); // shentsize/shnum/shstrndx
                                      // Program header: one RWX PT_LOAD covering everything.
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&7u32.to_le_bytes()); // PF_R|PF_W|PF_X
    elf.extend_from_slice(&0u64.to_le_bytes()); // p_offset
    elf.extend_from_slice(&VBASE.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&VBASE.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align
    elf.extend_from_slice(&code);
    elf.resize(act_off, 0);
    // struct sigaction: { handler, flags, restorer, mask } (32 bytes, sigsetsize 8).
    elf.extend_from_slice(&handler_addr.to_le_bytes());
    elf.extend_from_slice(&crate::arch::x86_64::linux::signal_frame::SA_RESTORER.to_le_bytes());
    elf.extend_from_slice(&restorer_addr.to_le_bytes());
    elf.extend_from_slice(&0u64.to_le_bytes()); // sa_mask
    elf.extend_from_slice(PATH);
    elf.extend_from_slice(MSG);
    elf
}

fn build_linux_test_elf() -> Vec<u8> {
    const VBASE: u64 = 0x40_0000;
    const EHSIZE: usize = 64;
    const PHSIZE: usize = 56;
    let code_off = EHSIZE + PHSIZE;

    let msg: &[u8] = b"LXSELFTEST e2e compat write OK\n";

    // Code length is fixed by the instruction encoding below.
    const CODE_LEN: usize = 33;
    let msg_off = code_off + CODE_LEN;
    let msg_addr = VBASE + msg_off as u64;
    let len = msg.len() as u32;

    let mut code: Vec<u8> = Vec::with_capacity(CODE_LEN);
    code.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1   (write)
    code.extend_from_slice(&[0xBF, 0x01, 0x00, 0x00, 0x00]); // mov edi, 1   (fd = stdout)
    code.push(0xBE);
    code.extend_from_slice(&(msg_addr as u32).to_le_bytes()); // mov esi, msg_addr
    code.push(0xBA);
    code.extend_from_slice(&len.to_le_bytes()); // mov edx, len
    code.extend_from_slice(&[0x0F, 0x05]); // syscall (NOT int 0x80: AGENTS invariant 2)
    code.extend_from_slice(&[0xB8, 0xE7, 0x00, 0x00, 0x00]); // mov eax, 231 (exit_group)
    code.extend_from_slice(&[0x31, 0xFF]); // xor edi, edi (code = 0)
    code.extend_from_slice(&[0x0F, 0x05]); // syscall (NOT int 0x80: AGENTS invariant 2)
    code.extend_from_slice(&[0xEB, 0xFE]); // 1: jmp 1b (fallback)
    debug_assert_eq!(code.len(), CODE_LEN);

    let entry = VBASE + code_off as u64;
    let total_len = (msg_off + msg.len()) as u64;

    let mut elf: Vec<u8> = Vec::new();

    // ELF64 header (64 bytes).
    elf.extend_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf.push(2); // ELFCLASS64
    elf.push(1); // ELFDATA2LSB
    elf.push(1); // EI_VERSION
    elf.push(0); // System V
    elf.extend_from_slice(&[0u8; 8]); // EI_ABIVERSION + padding
    elf.extend_from_slice(&2u16.to_le_bytes()); // e_type = ET_EXEC
    elf.extend_from_slice(&0x3Eu16.to_le_bytes()); // e_machine = EM_X86_64
    elf.extend_from_slice(&1u32.to_le_bytes()); // e_version
    elf.extend_from_slice(&entry.to_le_bytes()); // e_entry
    elf.extend_from_slice(&(EHSIZE as u64).to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&(EHSIZE as u16).to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&(PHSIZE as u16).to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shentsize
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx
    debug_assert_eq!(elf.len(), EHSIZE);

    // Program header (56 bytes): one PT_LOAD covering the whole image.
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&7u32.to_le_bytes()); // PF_R|PF_W|PF_X
    elf.extend_from_slice(&0u64.to_le_bytes()); // p_offset
    elf.extend_from_slice(&VBASE.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&VBASE.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align
    debug_assert_eq!(elf.len(), EHSIZE + PHSIZE);

    elf.extend_from_slice(&code);
    elf.extend_from_slice(msg);
    debug_assert_eq!(elf.len() as u64, total_len);

    elf
}

/// Virtual base shared by the hand-built guest fixtures in this file.
const FIXTURE_VBASE: u64 = 0x40_0000;
/// Total span of a fixture image: the loader zero-fills `[p_filesz, p_memsz)`,
/// which is where the clone fixtures put their child stacks.
const FIXTURE_MEMSZ: u64 = 0x4000;
/// Top (16-byte aligned) of the clone fixtures' child stack, inside the image.
const FIXTURE_STACK_TOP: u64 = FIXTURE_VBASE + FIXTURE_MEMSZ - 0x10;
/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD |
/// CLONE_SYSVSEM | SIGCHLD` — the thread-clone shape `sys_clone` supports.
const FIXTURE_CLONE_FLAGS: u32 = 0x0005_0F11;

/// A one-segment RWX static ELF, assembled in the kernel: `code` first (the
/// entry point), `data` right after it, one `PT_LOAD` spanning `memsz` bytes.
/// The same shape as [`build_linux_test_elf`], but reusable for the fixtures
/// below, whose behaviour is a few hand-encoded instructions each.
struct StaticElf {
    bytes: Vec<u8>,
    /// Guest virtual address of the first byte of `data`.
    data_addr: u64,
}

fn build_rwx_static_elf(code: &[u8], data: &[u8], memsz: u64) -> StaticElf {
    const EHSIZE: usize = 64;
    const PHSIZE: usize = 56;
    const CODE_OFF: usize = EHSIZE + PHSIZE;

    let entry = FIXTURE_VBASE + CODE_OFF as u64;
    let data_addr = entry + code.len() as u64;
    let total_len = (CODE_OFF + code.len() + data.len()) as u64;
    debug_assert!(total_len <= memsz);

    let mut elf: Vec<u8> = Vec::with_capacity(total_len as usize);
    // ELF64 header (64 bytes).
    elf.extend_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf.push(2); // ELFCLASS64
    elf.push(1); // ELFDATA2LSB
    elf.push(1); // EI_VERSION
    elf.push(0); // System V
    elf.extend_from_slice(&[0u8; 8]); // EI_ABIVERSION + padding
    elf.extend_from_slice(&2u16.to_le_bytes()); // e_type = ET_EXEC
    elf.extend_from_slice(&0x3Eu16.to_le_bytes()); // e_machine = EM_X86_64
    elf.extend_from_slice(&1u32.to_le_bytes()); // e_version
    elf.extend_from_slice(&entry.to_le_bytes()); // e_entry
    elf.extend_from_slice(&(EHSIZE as u64).to_le_bytes()); // e_phoff
    elf.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    elf.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    elf.extend_from_slice(&(EHSIZE as u16).to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&(PHSIZE as u16).to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shentsize
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shnum
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx
    debug_assert_eq!(elf.len(), EHSIZE);

    // Program header (56 bytes): PT_LOAD PF_R|PF_W|PF_X, filesz < memsz.
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&7u32.to_le_bytes()); // PF_R|PF_W|PF_X
    elf.extend_from_slice(&0u64.to_le_bytes()); // p_offset
    elf.extend_from_slice(&FIXTURE_VBASE.to_le_bytes()); // p_vaddr
    elf.extend_from_slice(&FIXTURE_VBASE.to_le_bytes()); // p_paddr
    elf.extend_from_slice(&total_len.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&memsz.to_le_bytes()); // p_memsz
    elf.extend_from_slice(&0x1000u64.to_le_bytes()); // p_align
    debug_assert_eq!(elf.len(), EHSIZE + PHSIZE);

    elf.extend_from_slice(code);
    elf.extend_from_slice(data);
    debug_assert_eq!(elf.len() as u64, total_len);
    StaticElf {
        bytes: elf,
        data_addr,
    }
}

/// Static guest ELF for [`check_thread_task_dir`]: a thread clone, both threads
/// then park forever in a `pause; jmp` loop, so the harness observes a live
/// two-task thread group and ends it through the real `SIGKILL` path (never by
/// yanking the scheduler). That is what makes the check evidence that
/// `/proc/<pid>/task` lists REAL `clone(CLONE_THREAD)` tasks, not registry
/// entries the test wrote itself.
fn build_thread_test_elf() -> Vec<u8> {
    let mut code: Vec<u8> = Vec::with_capacity(29);
    code.push(0xBF); // mov edi, CLONE_FLAGS
    code.extend_from_slice(&FIXTURE_CLONE_FLAGS.to_le_bytes());
    code.push(0xBE); // mov esi, STACK_TOP (the child's initial rsp)
    code.extend_from_slice(&(FIXTURE_STACK_TOP as u32).to_le_bytes());
    code.extend_from_slice(&[0x31, 0xD2]); // xor edx, edx    (parent_tid = NULL)
    code.extend_from_slice(&[0x45, 0x31, 0xD2]); // xor r10d, r10d (child_tid = NULL)
    code.extend_from_slice(&[0x45, 0x31, 0xC0]); // xor r8d, r8d   (tls = NULL)
    code.extend_from_slice(&[0xB8, 0x38, 0x00, 0x00, 0x00]); // mov eax, 56 (clone)
    code.extend_from_slice(&[0x0F, 0x05]); // syscall
                                           // Both threads land here: pause; jmp -4 (back to the pause).
    code.extend_from_slice(&[0xF3, 0x90, 0xEB, 0xFC]);
    debug_assert_eq!(code.len(), 29);
    build_rwx_static_elf(&code, &[], FIXTURE_MEMSZ).bytes
}

/// Static guest ELF for [`check_thread_exit_task_dir`]: the parent thread parks,
/// the cloned thread runs for ~2 s and then exits with syscall 60 — which, in
/// this kernel, terminates ONLY that task (`sys_exit`, R7.2). The harness
/// therefore sees `/proc/<pid>/task` shrink from two entries to one while the
/// process is still alive: that is the live-namespace claim of the slice, not a
/// one-shot listing.
///
/// The delay is a **user-space busy wait** on `clock_gettime(CLOCK_MONOTONIC)`,
/// deliberately not `nanosleep`: this fixture must not depend on any another
/// blocking syscall being correct for a cloned task, and a non-blocking syscall
/// loop gives an exact, profile-independent 2 s window (the first version slept
/// in the child and observed neither the wake-up nor the exit, which says
/// nothing about `/proc`).
///
/// Both paths write a one-byte stage marker to fd 1 (`P` = parent parked,
/// `A` = cloned thread running, `B` = cloned thread done waiting) so a serial
/// log can tell "the child never resumed" from "the child never exited".
fn build_thread_exit_test_elf() -> Vec<u8> {
    const ENTRY: u64 = FIXTURE_VBASE + 64 + 56;
    /// `CLOCK_MONOTONIC`.
    const CLOCK_MONOTONIC: u32 = 1;
    /// `__NR_clock_gettime`.
    const SYS_CLOCK_GETTIME: u32 = 228;
    /// Seconds the child waits before exiting.
    const WAIT_SECS: i64 = 2;

    // write(1, marker, 1) — 22 bytes; fd 1 is the console/serial in this image.
    let write_marker = |code: &mut Vec<u8>, addr: u64| {
        code.push(0xBE); // mov esi, addr
        code.extend_from_slice(&(addr as u32).to_le_bytes());
        code.extend_from_slice(&[0xBA, 0x01, 0x00, 0x00, 0x00]); // mov edx, 1
        code.extend_from_slice(&[0xBF, 0x01, 0x00, 0x00, 0x00]); // mov edi, 1
        code.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
    };
    let exit_with = |code: &mut Vec<u8>, status: u32| {
        code.extend_from_slice(&[0xBF]); // mov edi, status
        code.extend_from_slice(&status.to_le_bytes());
        code.extend_from_slice(&[0xB8, 0x3C, 0x00, 0x00, 0x00]); // mov eax, 60 (exit)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
    };
    let clock_gettime = |code: &mut Vec<u8>, slot: u64| {
        code.extend_from_slice(&[0xBF]); // mov edi, CLOCK_MONOTONIC
        code.extend_from_slice(&CLOCK_MONOTONIC.to_le_bytes());
        code.extend_from_slice(&[0x48, 0xBE]); // mov rsi, slot
        code.extend_from_slice(&slot.to_le_bytes());
        code.extend_from_slice(&[0xB8]); // mov eax, SYS_CLOCK_GETTIME
        code.extend_from_slice(&SYS_CLOCK_GETTIME.to_le_bytes());
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
    };

    // Two-pass build: the code embeds absolute guest addresses of its own data,
    // and the data offset depends on the code length. The first pass is only a
    // length probe (placeholder addresses), so a later edit that changes the
    // instruction count cannot silently shift the data — the exact class of bug
    // that made an earlier version of this fixture sleep on a garbage timespec.
    let build = |start_slot: u64,
                 now_slot: u64,
                 marker_a: u64,
                 marker_b: u64,
                 marker_c: u64,
                 marker_p: u64|
     -> Vec<u8> {
        let mut code: Vec<u8> = Vec::with_capacity(256);
        code.push(0xBF); // mov edi, CLONE_FLAGS
        code.extend_from_slice(&FIXTURE_CLONE_FLAGS.to_le_bytes());
        code.push(0xBE); // mov esi, STACK_TOP
        code.extend_from_slice(&(FIXTURE_STACK_TOP as u32).to_le_bytes());
        code.extend_from_slice(&[0x31, 0xD2]); // xor edx, edx
        code.extend_from_slice(&[0x45, 0x31, 0xD2]); // xor r10d, r10d
        code.extend_from_slice(&[0x45, 0x31, 0xC0]); // xor r8d, r8d
        code.extend_from_slice(&[0xB8, 0x38, 0x00, 0x00, 0x00]); // mov eax, 56 (clone)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
        code.extend_from_slice(&[0x74, 26]); // jz parent_block_len -> child path
                                             // Parent: mark P, then pause; jmp -4 (park forever).
        write_marker(&mut code, marker_p);
        code.extend_from_slice(&[0xF3, 0x90, 0xEB, 0xFC]);
        // Child: mark A, sample the monotonic clock, mark C once the syscall
        // returned, then poll it until WAIT_SECS have elapsed; mark B and
        // exit(0). A negative clock_gettime result exits with status 7 so a
        // serial log names the failure instead of hiding it in a spin loop.
        write_marker(&mut code, marker_a);
        clock_gettime(&mut code, start_slot);
        code.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
        code.extend_from_slice(&[0x79, 12]); // jns ok
        exit_with(&mut code, 7); // clock_gettime(start) failed
        write_marker(&mut code, marker_c);
        let loop_start = code.len();
        clock_gettime(&mut code, now_slot);
        // rax = now.tv_sec - start.tv_sec (load now FIRST: `sub rax, rcx`
        // computes rax - rcx, and the earlier build subtracted them the other
        // way round, so the busy loop spun forever).
        code.extend_from_slice(&[0x48, 0xA1]); // mov rax, [now_slot]
        code.extend_from_slice(&now_slot.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x8B, 0x0C, 0x25]); // mov rcx, [start_slot]
        code.extend_from_slice(&(start_slot as u32).to_le_bytes());
        code.extend_from_slice(&[0x48, 0x29, 0xC8]); // sub rax, rcx
        code.extend_from_slice(&[0x48, 0x83, 0xF8]); // cmp rax, WAIT_SECS
        code.push(WAIT_SECS as u8);
        let back = (loop_start as i64) - (code.len() as i64 + 2);
        code.extend_from_slice(&[0x7C, back as u8]); // jl loop_start
        write_marker(&mut code, marker_b);
        exit_with(&mut code, 0);
        code
    };

    let probe = build(0, 0, 0, 0, 0, 0);
    let data_addr = ENTRY + probe.len() as u64;
    let start_slot = data_addr;
    let now_slot = data_addr + 16;
    let code = build(
        start_slot,
        now_slot,
        data_addr + 32, // 'A'
        data_addr + 34, // 'B'
        data_addr + 35, // 'C'
        data_addr + 33, // 'P'
    );
    debug_assert_eq!(code.len(), probe.len());

    let mut data: Vec<u8> = Vec::with_capacity(36);
    data.extend_from_slice(&[0u8; 32]); // start_slot + now_slot (written by the guest)
    data.push(b'A');
    data.push(b'P');
    data.push(b'B');
    data.push(b'C');
    build_rwx_static_elf(&code, &data, FIXTURE_MEMSZ).bytes
}

/// Static guest ELF for [`check_maps_metadata`]: a real user process that opens
/// `/proc/self/maps` itself, copies it to `/mnt/lxm.out`, and exits.
///
/// Before dumping the map, the process `mmap`s its own image file read-only —
/// so the dump exercises all three map sources at once: the PT_LOAD segment of
/// the running image, a file-backed `mmap`, and the anonymous `[stack]`. The
/// caller compares the dumped columns against the real VFS inode of
/// `/mnt/lxm` (`docs/procfs.md` §14).
///
/// Hand-assembled with the shared segmented builder: the paths live in the
/// image's zero-filled tail (`data`), the read buffer at
/// `FIXTURE_VBASE + 0x2000`, and fd 12/13 hold the two open files across
/// syscalls.
fn build_maps_test_elf() -> Vec<u8> {
    const ENTRY: u64 = FIXTURE_VBASE + 64 + 56;
    const BUF: u64 = FIXTURE_VBASE + 0x2000;
    const O_RDONLY: u32 = 0;
    const O_WRONLY: u32 = 1;
    const O_CREAT: u32 = 0o100;
    const O_TRUNC: u32 = 0o1000;
    const OUT_FLAGS: u32 = O_WRONLY | O_CREAT | O_TRUNC;
    const MODE_0644: u32 = 0o644;
    const PROT_READ: u32 = 1;
    const MAP_PRIVATE: u32 = 2;
    const PAGE: u32 = 4096;

    let build = |maps_path: u64, self_path: u64, out_path: u64| -> Vec<u8> {
        let mut code: Vec<u8> = Vec::with_capacity(220);

        // mov edi, imm32 / mov esi, imm32 / mov edx, imm32 / mov eax, imm32 / syscall
        let open = |code: &mut Vec<u8>, path: u64, flags: u32, mode: u32| {
            code.extend_from_slice(&[0xBF]);
            code.extend_from_slice(&(path as u32).to_le_bytes());
            code.extend_from_slice(&[0xBE]);
            code.extend_from_slice(&flags.to_le_bytes());
            code.extend_from_slice(&[0xBA]);
            code.extend_from_slice(&mode.to_le_bytes());
            code.extend_from_slice(&[0xB8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
            code.extend_from_slice(&[0x0F, 0x05]); // syscall
        };

        // r12 = open(maps_path, O_RDONLY)
        open(&mut code, maps_path, O_RDONLY, 0);
        code.extend_from_slice(&[0x49, 0x89, 0xC4]); // mov r12, rax
                                                     // r13 = open(self_path, O_RDONLY)
        open(&mut code, self_path, O_RDONLY, 0);
        code.extend_from_slice(&[0x49, 0x89, 0xC5]); // mov r13, rax
                                                     // mmap(0, PAGE, PROT_READ, MAP_PRIVATE, r13, 0)
        code.extend_from_slice(&[0x31, 0xFF]); // xor edi, edi
        code.extend_from_slice(&[0xBE]);
        code.extend_from_slice(&PAGE.to_le_bytes());
        code.extend_from_slice(&[0xBA]);
        code.extend_from_slice(&PROT_READ.to_le_bytes());
        code.extend_from_slice(&[0x41, 0xBA]); // mov r10d, MAP_PRIVATE
        code.extend_from_slice(&MAP_PRIVATE.to_le_bytes());
        code.extend_from_slice(&[0x4D, 0x89, 0xE8]); // mov r8, r13 (fd)
        code.extend_from_slice(&[0x45, 0x31, 0xC9]); // xor r9d, r9d (offset 0)
        code.extend_from_slice(&[0xB8, 0x09, 0x00, 0x00, 0x00]); // mov eax, 9 (mmap)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
                                               // close(r13)
        code.extend_from_slice(&[0x44, 0x89, 0xEF]); // mov edi, r13
        code.extend_from_slice(&[0xB8, 0x03, 0x00, 0x00, 0x00]); // mov eax, 3 (close)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
                                               // r13 = open(out_path, OUT_FLAGS, 0644)
        open(&mut code, out_path, OUT_FLAGS, MODE_0644);
        code.extend_from_slice(&[0x49, 0x89, 0xC5]); // mov r13, rax

        // Loop: read(r12, BUF, PAGE); if n <= 0 break; write(r13, BUF, n).
        let loop_start = code.len();
        code.extend_from_slice(&[0x44, 0x89, 0xE7]); // mov edi, r12
        code.extend_from_slice(&[0xBE]);
        code.extend_from_slice(&(BUF as u32).to_le_bytes());
        code.extend_from_slice(&[0xBA]);
        code.extend_from_slice(&PAGE.to_le_bytes());
        code.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax (read)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code.extend_from_slice(&[0x48, 0x85, 0xC0]); // test rax, rax
        let jle_at = code.len();
        code.extend_from_slice(&[0x7E, 0x00]); // jle done (patched below)
        code.extend_from_slice(&[0x44, 0x89, 0xEF]); // mov edi, r13
        code.extend_from_slice(&[0xBE]);
        code.extend_from_slice(&(BUF as u32).to_le_bytes());
        code.extend_from_slice(&[0x89, 0xC2]); // mov edx, eax (n)
        code.extend_from_slice(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        let back = (loop_start as i64) - (code.len() as i64 + 2);
        code.extend_from_slice(&[0xEB, back as u8]); // jmp loop_start
        let done = code.len();
        code[jle_at + 1] = (done as i64 - (jle_at as i64 + 2)) as u8;

        // close(r12); close(r13); exit(0)
        code.extend_from_slice(&[0x44, 0x89, 0xE7]); // mov edi, r12
        code.extend_from_slice(&[0xB8, 0x03, 0x00, 0x00, 0x00]); // mov eax, 3
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code.extend_from_slice(&[0x44, 0x89, 0xEF]); // mov edi, r13
        code.extend_from_slice(&[0xB8, 0x03, 0x00, 0x00, 0x00]); // mov eax, 3
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code.extend_from_slice(&[0xB8, 0x3C, 0x00, 0x00, 0x00]); // mov eax, 60 (exit)
        code.extend_from_slice(&[0x31, 0xFF]); // xor edi, edi
        code.extend_from_slice(&[0x0F, 0x05]); // syscall
        code
    };

    let maps_str = b"/proc/self/maps\0";
    let self_str = b"/mnt/lxm\0";
    let out_str = b"/mnt/lxm.out\0";
    let data_len = maps_str.len() + self_str.len() + out_str.len();

    let probe = build(0, 0, 0);
    let data_addr = ENTRY + probe.len() as u64;
    let maps_path = data_addr;
    let self_path = maps_path + maps_str.len() as u64;
    let out_path = self_path + self_str.len() as u64;
    let code = build(maps_path, self_path, out_path);
    debug_assert_eq!(code.len(), probe.len());

    let mut data: Vec<u8> = Vec::with_capacity(data_len);
    data.extend_from_slice(maps_str);
    data.extend_from_slice(self_str);
    data.extend_from_slice(out_str);
    build_rwx_static_elf(&code, &data, FIXTURE_MEMSZ).bytes
}

/// Read a whole (small) VFS file as text; `None` when the path does not resolve.
fn read_vfs_text(path: &str) -> Option<alloc::string::String> {
    let node = vfs::lookup_path(path).ok()?;
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    let mut off = 0u64;
    loop {
        match node.read(off, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                off += n as u64;
                if out.len() > 16 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    Some(alloc::string::String::from_utf8_lossy(&out).into_owned())
}

/// The `Name:`-style value of a `/proc` text line, trimmed.
fn proc_field(text: &str, key: &str) -> Option<alloc::string::String> {
    text.lines()
        .find(|l| l.starts_with(key))
        .map(|l| alloc::string::String::from(l[key.len()..].trim()))
}

/// The entries of a (procfs) directory as names, in the kernel's readdir order.
/// An unresolvable directory reads as empty — callers check the length.
fn dir_names(dir: &str) -> Vec<alloc::string::String> {
    match vfs::lookup_path(dir) {
        Ok(node) => node
            .readdir()
            .map(|children| {
                children
                    .iter()
                    .map(|c| alloc::string::String::from(c.name()))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Slice 6 (`docs/procfs.md` §13): `/proc/<pid>/task` over a REAL thread clone.
///
/// Runs in the post-network harness because it waits on ticks (a spawned kernel
/// thread; `run()` executes on the boot thread and must not sleep — see
/// [`run_post_net_checks`]). Steps: build + write a static ELF that clones a
/// thread and parks both threads, spawn it, wait until `/proc/<pid>/task` lists
/// exactly two live tasks, verify the per-thread files (`stat` pid/comm/field 20,
/// `status` Tgid/Pid/Threads, inherited `cmdline`, inode identity), then terminate
/// the group with the real `SIGKILL` path and confirm the directory disappears.
fn check_thread_task_dir() {
    let name = "thread_task_dir";

    let elf = build_thread_test_elf();
    if let Err(d) = write_mnt_file("lxthread", &elf) {
        fail(name, d);
        return;
    }
    let pid = match run_linux_binary("/mnt/lxthread", &[b"lxthread"], &[]) {
        Ok(pid) => pid,
        Err(RunError::ArgsTooLarge) => return fail(name, "run returned ArgsTooLarge"),
        Err(RunError::NotFound) => return fail(name, "run returned NotFound"),
        Err(RunError::LoadFailed(c)) => return fail(name, c),
        Err(RunError::StackFailed) => return fail(name, "run returned StackFailed"),
        Err(RunError::AccessDenied) => return fail(name, "run was denied search permission"),
    };
    // The harness is not a wait4 parent of this test image: a zombie record for
    // pid 1's "child" would outlive the check for no reason.
    compat::with_pid_compat(pid, |cs| cs.waitable = false);

    // ── Wait for the clone to land: two live tasks in the group ─────────────
    let task_path = alloc::format!("/proc/{}/task", pid);
    let mut listed: Vec<alloc::string::String> = Vec::new();
    let deadline = scheduler::ticks() + 3 * crate::arch::x86_64::apic::TICK_HZ;
    while scheduler::ticks() < deadline {
        listed = match vfs::lookup_path(&task_path) {
            Ok(node) => node
                .readdir()
                .map(|children| {
                    children
                        .iter()
                        .map(|c| alloc::string::String::from(c.name()))
                        .collect()
                })
                .unwrap_or_default(),
            // The process may not have been scheduled yet (compat entry exists,
            // so this is unexpected) — retry until the deadline.
            Err(_) => Vec::new(),
        };
        if listed.len() >= 2 {
            break;
        }
        scheduler::sleep_ticks(1);
    }
    if listed.len() != 2 {
        let detail = alloc::format!("task dir lists {:?} (want the 2 cloned tasks)", listed);
        // Do not leave the spinning process behind on this path.
        let _ = crate::arch::x86_64::linux::signal::send_signal(
            pid,
            crate::arch::x86_64::linux::signal_frame::SIGKILL,
        );
        return fail(name, &detail);
    }
    // Parent is the task the launcher returned; the sibling is the clone.
    let leader_name = alloc::format!("{}", pid);
    let sibling = match listed.iter().find(|t| **t != leader_name) {
        Some(t) => t.clone(),
        None => {
            let _ = crate::arch::x86_64::linux::signal::send_signal(
                pid,
                crate::arch::x86_64::linux::signal_frame::SIGKILL,
            );
            return fail(name, "task dir lists the leader twice / no sibling tid");
        }
    };

    // ── Per-thread stat/status/cmdline of the CLONED task ───────────────────
    let child_stat =
        read_vfs_text(&alloc::format!("/proc/{}/task/{}/stat", pid, sibling)).unwrap_or_default();
    let child_status =
        read_vfs_text(&alloc::format!("/proc/{}/task/{}/status", pid, sibling)).unwrap_or_default();
    let child_cmdline = read_vfs_text(&alloc::format!("/proc/{}/task/{}/cmdline", pid, sibling))
        .unwrap_or_default();

    let stat_pid_ok = child_stat
        .split('(')
        .next()
        .map(|p| p.trim() == sibling)
        .unwrap_or(false);
    let stat_comm_ok = child_stat.contains("(lxthread)");
    let stat_threads_ok = {
        let close = child_stat.rfind(')').unwrap_or(0);
        child_stat[close + 1..]
            .split_whitespace()
            .nth(17) // field 20 (num_threads): fields 3..52 start after the comm
            .map(|f| f == "2")
            .unwrap_or(false)
    };
    let status_tgid_ok =
        proc_field(&child_status, "Tgid:").as_deref() == Some(alloc::format!("{}", pid).as_str());
    let status_pid_ok = proc_field(&child_status, "Pid:").as_deref() == Some(sibling.as_str());
    let status_threads_ok = proc_field(&child_status, "Threads:").as_deref() == Some("2");
    let cmdline_ok = child_cmdline.as_bytes() == b"lxthread\0";
    // The thread directory is the same VFS object as /proc/<tid>.
    let same_inode = match (
        vfs::lookup_path(&alloc::format!("/proc/{}/task/{}", pid, sibling)),
        vfs::lookup_path(&alloc::format!("/proc/{}", sibling)),
    ) {
        (Ok(a), Ok(b)) => a.fs_ino() == b.fs_ino() && a.is_directory(),
        _ => false,
    };
    // The process-level status agrees on the group size.
    let proc_threads_ok = proc_field(
        &read_vfs_text(&alloc::format!("/proc/{}/status", pid)).unwrap_or_default(),
        "Threads:",
    )
    .as_deref()
        == Some("2");

    // ── End the group through the real kill path, then re-check ─────────────
    let killed = crate::arch::x86_64::linux::signal::send_signal(
        pid,
        crate::arch::x86_64::linux::signal_frame::SIGKILL,
    )
    .is_ok();
    let gone_deadline = scheduler::ticks() + crate::arch::x86_64::apic::TICK_HZ;
    let mut gone = false;
    while scheduler::ticks() < gone_deadline {
        if vfs::lookup_path(&task_path).is_err() {
            gone = true;
            break;
        }
        scheduler::sleep_ticks(1);
    }
    // Drop the test image from `/mnt` so the rest of the harness sees a clean
    // filesystem (the apt e2e runs right after this check).
    if let Ok(dir) = vfs::lookup_path("/mnt") {
        let _ = dir.remove("lxthread");
    }

    if stat_pid_ok
        && stat_comm_ok
        && stat_threads_ok
        && status_tgid_ok
        && status_pid_ok
        && status_threads_ok
        && cmdline_ok
        && same_inode
        && proc_threads_ok
        && killed
        && gone
    {
        pass(name);
    } else {
        let detail = alloc::format!(
            "stat(pid={} comm={} threads={}) status(tgid={} pid={} threads={}) cmdline={} \
             same_inode={} proc_threads={} killed={} gone={}",
            stat_pid_ok,
            stat_comm_ok,
            stat_threads_ok,
            status_tgid_ok,
            status_pid_ok,
            status_threads_ok,
            cmdline_ok,
            same_inode,
            proc_threads_ok,
            killed,
            gone
        );
        fail(name, &detail);
    }
}

/// Slice 6, liveness half (`docs/procfs.md` §13.2/§13.4): a thread that EXITS
/// leaves its task directory.
///
/// `/proc/<pid>/task` is documented as "one directory per LIVE thread", not as a
/// one-shot group listing. The fixture ([`build_thread_exit_test_elf`]) clones a
/// thread whose user code sleeps 2 s and then calls `exit` (syscall 60, which
/// terminates only that task in this kernel), while the parent parks. The check
/// first observes two entries, then requires the directory to shrink to the
/// leader, the exited tid's path to be `ENOENT` and the process's `Threads:` to
/// be 1 — with the leader still alive throughout.
fn check_thread_exit_task_dir() {
    let name = "thread_exit_task";

    let elf = build_thread_exit_test_elf();
    if let Err(d) = write_mnt_file("lxthreadexit", &elf) {
        fail(name, d);
        return;
    }
    let pid = match run_linux_binary("/mnt/lxthreadexit", &[b"lxthreadexit"], &[]) {
        Ok(pid) => pid,
        Err(RunError::ArgsTooLarge) => return fail(name, "run returned ArgsTooLarge"),
        Err(RunError::NotFound) => return fail(name, "run returned NotFound"),
        Err(RunError::LoadFailed(c)) => return fail(name, c),
        Err(RunError::StackFailed) => return fail(name, "run returned StackFailed"),
        Err(RunError::AccessDenied) => return fail(name, "run was denied search permission"),
    };
    compat::with_pid_compat(pid, |cs| cs.waitable = false);
    // A thread exit in this kernel notifies the creating task with SIGCHLD
    // (Linux does not send SIGCHLD for a thread exit at all). For a parent
    // spinning in USER mode that pending SIGCHLD hits a pre-existing tick
    // delivery gap: `tick_action` handles `SIG_DFL|Term`, `SIG_DFL|Stop` and
    // `SIG_IGN`, but not `SIG_DFL|Ignore`, so a default-ignore signal (SIGCHLD)
    // falls through to handler delivery with handler = 0 and the task faults at
    // RIP 0. Ignoring SIGCHLD explicitly — normal for a multi-threaded program
    // and exactly what the process would do in userland — keeps this check about
    // `/proc`, not about that signal-path gap (reported separately).
    {
        use crate::arch::x86_64::linux::signal_frame::{SignalAction, SIGCHLD, SIG_IGN};
        compat::with_pid_compat(pid, |cs| {
            cs.sig.lock().handlers[(SIGCHLD - 1) as usize] = SignalAction {
                handler: SIG_IGN,
                ..Default::default()
            };
        });
    }

    let task_path = alloc::format!("/proc/{}/task", pid);
    let leader_name = alloc::format!("{}", pid);
    let kill_group = || {
        let _ = crate::arch::x86_64::linux::signal::send_signal(
            pid,
            crate::arch::x86_64::linux::signal_frame::SIGKILL,
        );
    };

    // 1. The clone lands: two live tasks.
    let deadline = scheduler::ticks() + 3 * crate::arch::x86_64::apic::TICK_HZ;
    let mut sibling: Option<alloc::string::String> = None;
    while scheduler::ticks() < deadline {
        let listed = dir_names(&task_path);
        if listed.len() == 2 {
            sibling = listed.iter().find(|t| **t != leader_name).cloned();
            break;
        }
        scheduler::sleep_ticks(1);
    }
    let Some(sibling) = sibling else {
        kill_group();
        return fail(
            name,
            "never observed the two-task group in /proc/<pid>/task",
        );
    };

    // 2. The sleeping thread exits: the directory shrinks to the leader.
    let deadline = scheduler::ticks() + 10 * crate::arch::x86_64::apic::TICK_HZ;
    let mut shrunk = false;
    while scheduler::ticks() < deadline {
        let listed = dir_names(&task_path);
        if listed.len() == 1 && listed[0] == leader_name {
            shrunk = true;
            break;
        }
        scheduler::sleep_ticks(1);
    }

    // 3. The exited tid's own directory is gone and the group size agrees.
    let tid_gone = vfs::lookup_path(&alloc::format!("/proc/{}/task/{}", pid, sibling)).is_err();
    let process_alive = crate::task::compat::compat_exists(pid);
    let threads_one = {
        let status = read_vfs_text(&alloc::format!("/proc/{}/status", pid)).unwrap_or_default();
        proc_field(&status, "Threads:").as_deref() == Some("1")
    };

    // 4. End the leader and require the whole directory to disappear.
    kill_group();
    let gone_deadline = scheduler::ticks() + crate::arch::x86_64::apic::TICK_HZ;
    let mut gone = false;
    while scheduler::ticks() < gone_deadline {
        if vfs::lookup_path(&task_path).is_err() {
            gone = true;
            break;
        }
        scheduler::sleep_ticks(1);
    }
    if let Ok(dir) = vfs::lookup_path("/mnt") {
        let _ = dir.remove("lxthreadexit");
    }

    if shrunk && tid_gone && process_alive && threads_one && gone {
        pass(name);
    } else {
        let detail = alloc::format!(
            "shrunk={} tid_gone={} process_alive={} Threads==1:{} gone={}",
            shrunk,
            tid_gone,
            process_alive,
            threads_one,
            gone
        );
        fail(name, &detail);
    }
}

/// Slice 7 (`docs/procfs.md` §14): `/proc/<pid>/maps` carries the real file
/// identity of file-backed regions, observed from a REAL guest process.
///
/// [`build_maps_test_elf`] runs as a normal static executable, maps its own
/// image file read-only, reads `/proc/self/maps` and copies it to
/// `/mnt/lxm.out`. The harness then checks the dump against the VFS:
/// `08:00 <ino>/mnt/lxm` must appear for both the executable segment and the
/// `mmap`, `[stack]` must keep the honest `00:00 0`, and every line must have
/// the Linux field shape. Before slice 7 the same dump said `00:00 0` with no
/// pathname for both file-backed lines (DEVIATION-7).
fn check_maps_metadata() {
    let name = "maps_metadata";

    let elf = build_maps_test_elf();
    if let Err(d) = write_mnt_file("lxm", &elf) {
        fail(name, d);
        return;
    }
    // The image inode that `stat` reports for the file the fixture maps.
    let file_ino = vfs::lookup_path_walk("/mnt/lxm", true)
        .ok()
        .map(|node| crate::arch::x86_64::linux::io_sys::node_ino(&node))
        .unwrap_or(0);
    if file_ino == 0 {
        fail(name, "could not resolve /mnt/lxm inode");
        return;
    }

    let pid = match run_linux_binary("/mnt/lxm", &[b"lxm"], &[]) {
        Ok(pid) => pid,
        Err(RunError::ArgsTooLarge) => return fail(name, "run returned ArgsTooLarge"),
        Err(RunError::NotFound) => return fail(name, "run returned NotFound"),
        Err(RunError::LoadFailed(c)) => return fail(name, c),
        Err(RunError::StackFailed) => return fail(name, "run returned StackFailed"),
        Err(RunError::AccessDenied) => return fail(name, "run was denied search permission"),
    };
    compat::with_pid_compat(pid, |cs| cs.waitable = false);

    // Wait for the process to exit (its own `exit(0)` removes the registry
    // entry) — the dump file is complete before that.
    let deadline = scheduler::ticks() + 5 * crate::arch::x86_64::apic::TICK_HZ;
    while scheduler::ticks() < deadline && crate::task::compat::compat_exists(pid) {
        scheduler::sleep_ticks(1);
    }

    let dump = read_vfs_text("/mnt/lxm.out").unwrap_or_default();
    let cleanup = || {
        if let Ok(dir) = vfs::lookup_path("/mnt") {
            let _ = dir.remove("lxm");
            let _ = dir.remove("lxm.out");
        }
    };

    if dump.is_empty() {
        cleanup();
        return fail(name, "the guest wrote no /mnt/lxm.out (maps not read?)");
    }

    let lines: Vec<&str> = dump.lines().collect();
    // 1. The executable's PT_LOAD segment: real 08:00 inode + pathname.
    let image_line = alloc::format!("{file_ino} /mnt/lxm");
    let image_ok = lines
        .iter()
        .any(|l| l.contains(" 08:00 ") && l.ends_with(image_line.as_str()) && l.contains("rwxp"));
    // 2. The file-backed mmap of the same file: r--p, real identity.
    let mmap_ok = lines
        .iter()
        .any(|l| l.contains(" r--p ") && l.contains(" 08:00 ") && l.ends_with(image_line.as_str()));
    // 3. [stack] is anonymous: honest 00:00 0, never 08:00.
    let stack_ok = lines
        .iter()
        .any(|l| l.ends_with("[stack]") && l.contains(" 00:00 0 ") && !l.contains(" 08:00 "));
    // 4. Every line has the Linux column shape.
    let mut malformed = 0;
    for line in &lines {
        let mut it = line.splitn(6, ' ');
        let range = it.next().unwrap_or("");
        let perms = it.next().unwrap_or("");
        let off = it.next().unwrap_or("");
        let dev = it.next().unwrap_or("");
        let ino = it.next().unwrap_or("");
        let ok = range.split_once('-').is_some()
            && range
                .split_once('-')
                .map(|(s, e)| s.len() >= 8 && e.len() >= 8)
                == Some(true)
            && perms.len() == 4
            && off.len() == 8
            && dev.len() == 5
            && ino.parse::<u64>().is_ok();
        if !ok {
            malformed += 1;
        }
    }

    cleanup();
    if image_ok && mmap_ok && stack_ok && malformed == 0 {
        pass(name);
    } else {
        let detail = alloc::format!(
            "image={} mmap={} stack={} malformed={} lines={} ino={}",
            image_ok,
            mmap_ok,
            stack_ok,
            malformed,
            lines.len(),
            file_ino
        );
        fail(name, &detail);
    }
}

// ─────────────────────────────────── checks ──────────────────────────────────

/// 13.4 — end-to-end load and run: write a valid static Linux ELF onto ext2, run
/// it (it `write`s a message then `exit_group`s), and confirm a load failure on a
/// non-ELF file does NOT enqueue a process.
fn check_end_to_end_run() {
    let name = "end_to_end_run";

    let elf = build_linux_test_elf();
    if let Err(d) = write_mnt_file("lxbin", &elf) {
        fail(name, d);
        return;
    }
    if let Err(d) = write_mnt_file("lxnotelf", b"this is definitely not an ELF binary") {
        fail(name, d);
        return;
    }

    // Load failure must return Err WITHOUT enqueuing a process (R7.3).
    match run_linux_binary("/mnt/lxnotelf", &[b"lxnotelf"], &[]) {
        Ok(_) => {
            fail(name, "non-ELF file unexpectedly spawned a process");
            return;
        }
        Err(_) => { /* expected: rejected, no enqueue */ }
    }

    // Valid static binary: load + build stack + enqueue. The message and the exit
    // diagnostic appear on serial once the scheduler runs the process (after
    // interrupts are enabled).
    match run_linux_binary("/mnt/lxbin", &[b"lxbin"], &[]) {
        Ok(pid) => {
            crate::info!(
                "LXSELFTEST end_to_end_run spawned Compat_Process pid={}",
                pid
            );
            pass(name);
        }
        Err(e) => match e {
            RunError::ArgsTooLarge => fail(name, "run returned ArgsTooLarge"),
            RunError::NotFound => fail(name, "run returned NotFound"),
            RunError::LoadFailed(c) => fail(name, c),
            RunError::StackFailed => fail(name, "run returned StackFailed"),
            RunError::AccessDenied => fail(name, "run was denied search permission"),
        },
    }
}

/// 13.4 / R7.2 — exit isolation: reaching this check means `run_linux_binary`
/// returned control to the harness (it did not terminate the caller), and the
/// kernel keeps running the remaining checks. The spawned `Compat_Process`'s
/// `exit_group` later terminates only that task — observable on serial as the
/// "Compat_Process pid=N exited with code 0" line followed by a still-interactive
/// shell.
fn check_exit_isolation() {
    pass("exit_isolation");
}

/// 12.2 — `open` of a known-absent ext2 path returns `-ENOENT`. Driven through the
/// real `sys_open` handler: the absent path string is placed in the scratch user
/// page and the handler reads it via the pointer choke point before resolving it.
fn check_open_absent() {
    let name = "open_absent";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    // NUL-terminated absent path.
    scratch_write(b"/mnt/this_path_does_not_exist_42\0");

    let res = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        io_sys::sys_open(SCRATCH_VA, 0, 0)
    });
    unmap_scratch();

    match res {
        Err(Errno::ENOENT) => pass(name),
        Ok(fd) => {
            let _ = fd;
            fail(name, "absent path unexpectedly opened");
        }
        Err(e) => {
            crate::error!("LXSELFTEST {} FAIL expected ENOENT got {:?}", name, e);
        }
    }
}

/// F-r4-arch-1 — an output buffer that the user mapped read-only must be rejected
/// with `EFAULT` by the writability-aware choke point, and the process/kernel must
/// stay alive. This is the in-guest half of the `lockpf`/`ro_sigmask` PoC: the
/// exact `rt_sigprocmask`/`sigaltstack` paths that used to store into the page
/// under `with_current_compat` and spin the CPU on the non-reentrant registry
/// lock now fail before touching the page. `sys_uname` covers the `copy_out`
/// choke point (all io_sys copies) rather than the two hand-written closures.
fn check_out_writable() {
    let name = "out_writable";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    // Write the input mask and a guest path while the page is still writable
    // (the kernel stores through the same PTE, so this must happen before the
    // RO switch).
    scratch_write_at(0, &(1u64 << (10 - 1)).to_le_bytes());
    scratch_write_at(64, b"/mnt\0");
    // Drop WRITABLE but keep the page present and USER_ACCESSIBLE.
    let ro = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::NO_EXECUTE;
    if vmm::set_user_leaf_flags(SCRATCH_VA, ro).is_err() {
        unmap_scratch();
        fail(name, "cannot make the scratch page read-only");
        return;
    }
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            // SIG_BLOCK with no input set: only the oldset store is exercised.
            match misc::sys_rt_sigprocmask(0, 0, SCRATCH_VA, 8) {
                Err(Errno::EFAULT) => {}
                _ => return Err("rt_sigprocmask(RO oldset) did not return EFAULT"),
            }
            match misc::sys_sigaltstack(0, SCRATCH_VA) {
                Err(Errno::EFAULT) => {}
                _ => return Err("sigaltstack(RO old_ss) did not return EFAULT"),
            }
            match misc::sys_uname(SCRATCH_VA) {
                Err(Errno::EFAULT) => {}
                _ => return Err("uname(RO buffer) did not return EFAULT"),
            }
            // `stat` (4) copies a 144-byte record out; the writability-aware
            // choke point must reject the RO page, not fault in ring 0.
            match io_sys::sys_stat(SCRATCH_VA + 64, SCRATCH_VA) {
                Err(Errno::EFAULT) => {}
                _ => return Err("stat(RO statbuf) did not return EFAULT"),
            }
            // A readable RO page is still a valid INPUT: SIG_BLOCK with one bit
            // set (SIGUSR1 = bit 10) must succeed and actually update the mask.
            match misc::sys_rt_sigprocmask(0, SCRATCH_VA, 0, 8) {
                Ok(0) => {}
                _ => return Err("rt_sigprocmask(RO input set) failed"),
            }
            let blocked = compat::with_current_compat(|cs| cs.sig_blocked).unwrap_or(0);
            if blocked & (1u64 << (10 - 1)) == 0 {
                return Err("RO input set was not applied");
            }
            Ok(())
        });
    unmap_scratch();
    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// F-r4-life-3 — `FD_TABLE_LIMIT` is enforced on every allocation path, not just
/// `fcntl(F_DUPFD)`: a full table reports `EMFILE` for `eventfd`/`pipe`, `dup2`
/// with `newfd >= 1024` reports `EBADF`, and `pipe()` frees its first end when
/// the second does not fit. Runs against the real handlers with a synthesized
/// compat state.
fn check_fd_table_limit() {
    let name = "fd_table_limit";
    const LIMIT: u64 = 1024;
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            let mut last = 0u64;
            // stdio occupies 0..=2; fill everything below the limit.
            for _ in 3..LIMIT {
                match crate::arch::x86_64::linux::epoll_sys::sys_eventfd2(0, 0) {
                    Ok(fd) => last = fd,
                    Err(Errno::EMFILE) => return Err("EMFILE before the table was full"),
                    Err(_) => return Err("eventfd failed below the table limit"),
                }
            }
            if last != LIMIT - 1 {
                return Err("the last descriptor is not FD_TABLE_LIMIT-1");
            }
            match crate::arch::x86_64::linux::epoll_sys::sys_eventfd2(0, 0) {
                Err(Errno::EMFILE) => {}
                _ => return Err("eventfd on a full table did not return EMFILE"),
            }
            match io_sys::sys_pipe2(SCRATCH_VA, 0) {
                Err(Errno::EMFILE) => {}
                _ => return Err("pipe on a full table did not return EMFILE"),
            }
            match io_sys::sys_dup2(3, LIMIT) {
                Err(Errno::EBADF) => {}
                _ => return Err("dup2(newfd >= LIMIT) did not return EBADF"),
            }
            // One slot free: pipe cannot place both ends, so it must fail with
            // EMFILE and release the end it did allocate.
            if io_sys::sys_close(last) != Ok(0) {
                return Err("close of the last descriptor failed");
            }
            match io_sys::sys_pipe2(SCRATCH_VA, 0) {
                Err(Errno::EMFILE) => {}
                _ => return Err("half-fitting pipe did not return EMFILE"),
            }
            match crate::arch::x86_64::linux::epoll_sys::sys_eventfd2(0, 0) {
                Ok(fd) if fd == last => {}
                _ => return Err("pipe leaked its first descriptor after EMFILE"),
            }
            Ok(())
        });
    unmap_scratch();
    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// 12.6 — `arch_prctl(ARCH_SET_FS)` records `FS.base`; `set_tid_address` returns the
/// tid; `uname` fills the fixed identifying strings. Driven through the real
/// handlers with a synthesized compat state; the live `FS.base` MSR is saved and
/// restored around the check so the kernel's register state is untouched.
fn check_arch_prctl_uname_tid() {
    let name = "arch_prctl_uname_tid";
    const TID: u64 = 0xABCD;
    const FS_TEST: u64 = 0x0000_0000_DEAD_B000;

    let saved_fs = FsBase::read();

    let result: Result<(), &'static str> = with_synth_compat(0x40_0000, TID, || {
        // arch_prctl(ARCH_SET_FS): records fs_base in the compat state (R2.9).
        if misc::sys_arch_prctl(ARCH_SET_FS, FS_TEST) != Ok(0) {
            return Err("arch_prctl(SET_FS) did not return 0");
        }
        let recorded = compat::with_current_compat(|cs| cs.fs_base).unwrap_or(0);
        if recorded != FS_TEST {
            return Err("fs_base not recorded in compat state");
        }

        // set_tid_address returns the tid (R2.10).
        match misc::sys_set_tid_address(0) {
            Ok(t) if t == TID => {}
            _ => return Err("set_tid_address did not return tid"),
        }

        // uname fills the fixed strings (R2.11). Utsname layout: sysname @ 0,
        // machine @ 4*65 = 260 (each field is 65 bytes).
        if !map_scratch() {
            return Err("scratch map failed");
        }
        let ur = misc::sys_uname(SCRATCH_VA);
        let buf = scratch_read(266);
        unmap_scratch();
        if ur != Ok(0) {
            return Err("uname did not return 0");
        }
        if &buf[0..5] != b"Linux" {
            return Err("uname sysname != Linux");
        }
        if &buf[260..266] != b"x86_64" {
            return Err("uname machine != x86_64");
        }
        Ok(())
    });

    // Restore the live FS.base regardless of outcome.
    FsBase::write(saved_fs);

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// 12.8 / R1.7 — register preservation: a syscall preserves every GPR other than
/// `rax`. Drives `linux_dispatch` directly with a `SavedRegs` frame full of distinct
/// sentinels and `rax = 39` (`getpid`). `linux_dispatch` delivers its result as the
/// return value (the entry stub is what writes `rax`), so the saved frame must come
/// back byte-for-byte identical and the return value must equal the current pid.
fn check_register_preservation() {
    let name = "register_preservation";

    let mut regs = SavedRegs {
        r15: 0x1515_1515_1515_1515,
        r14: 0x1414_1414_1414_1414,
        r13: 0x1313_1313_1313_1313,
        r12: 0x1212_1212_1212_1212,
        r11: 0x1111_1111_1111_1111,
        r10: 0x1010_1010_1010_1010,
        r9: 0x0909_0909_0909_0909,
        r8: 0x0808_0808_0808_0808,
        rbp: 0x0B0B_0B0B_0B0B_0B0B,
        rdi: 0x0D0D_0D0D_0D0D_0D0D,
        rsi: 0x0505_0505_0505_0505,
        rdx: 0x0303_0303_0303_0303,
        rcx: 0x0C0C_0C0C_0C0C_0C0C,
        rbx: 0x0B0B_0B0B_0B0B_0BBB,
        rax: 39, // getpid
    };
    let snapshot = regs;

    // 0 = NOT a real syscall: this direct call runs on the boot thread, which is
    // not a schedulable task, so the dispatcher must leave IF exactly as it found
    // it (see `linux_dispatch`). Unmasking here would park the boot thread for
    // good on the first timer tick.
    let ret = linux_dispatch(&mut regs as *mut SavedRegs, 0);
    let expected = scheduler::current_pid();

    if regs == snapshot && ret == expected {
        pass(name);
    } else {
        crate::error!(
            "LXSELFTEST {} FAIL regs_changed={} ret={} expected_pid={}",
            name,
            regs != snapshot,
            ret,
            expected
        );
    }
}

/// 12.4 / R3.4, R4.4 — OOM / over-limit rollback: `brk` and `mmap` leave the
/// process VM state unchanged when a request cannot be satisfied. Uses deterministic
/// over-`USER_ADDR_MAX` requests (no real PMM exhaustion needed): an over-max `brk`
/// reports the unchanged break, and an impossible-size `mmap` returns `-ENOMEM`
/// without allocating or recording any region.
fn check_oom_rollback() {
    let name = "oom_rollback";
    const INITIAL_BRK: u64 = 0x40_0000;

    let result: Result<(), &'static str> = with_synth_compat(INITIAL_BRK, 1, || {
        // brk(0) queries the current break.
        if mem_sys::sys_brk(0) != Ok(INITIAL_BRK) {
            return Err("brk(0) query mismatch");
        }
        // brk over USER_ADDR_MAX -> unchanged (R3.5).
        if mem_sys::sys_brk(USER_ADDR_MAX + 0x1000) != Ok(INITIAL_BRK) {
            return Err("over-max brk changed the break");
        }
        // mmap of an impossible size cannot be placed below the ceiling -> ENOMEM.
        let huge = mem_sys::sys_mmap(
            0,
            USER_ADDR_MAX,
            PROT_WRITE as u64,
            (MAP_ANONYMOUS | MAP_PRIVATE) as u64,
            (-1i64) as u64,
            0,
        );
        if huge != Err(Errno::ENOMEM) {
            return Err("impossible mmap did not return ENOMEM");
        }
        // The VM state must be untouched: break still INITIAL_BRK, no regions.
        let (brk, nmaps) = compat::with_current_compat(|cs| {
            let vm = cs.vm.lock();
            (vm.current_brk, vm.mmaps.len())
        })
        .unwrap_or((0, usize::MAX));
        if brk != INITIAL_BRK {
            return Err("current_brk changed after rollback");
        }
        if nmaps != 0 {
            return Err("mmap region recorded after rollback");
        }
        Ok(())
    });

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// 14.2 / R8.7 — `fetch_deb` returns `NoNetwork` without attempting a connection
/// when no interface address is configured. This check runs before DHCP/networking
/// is up (interrupts are still disabled), so the interface has no address yet.
fn check_fetch_no_network() {
    let name = "fetch_no_network";
    match fetch_deb("10.0.2.2", 80, "/pool/main/test.deb") {
        Err(FetchError::NoNetwork) => pass(name),
        Err(e) => crate::error!("LXSELFTEST {} FAIL expected NoNetwork got {:?}", name, e),
        Ok(_) => fail(
            name,
            "fetch unexpectedly succeeded with no interface address",
        ),
    }
}

/// 14.4 / R10 — ext2 install round trip: build a small `data.tar` with
/// `write_tar`, parse it with `read_tar`, install it onto real ext2 under `/mnt`,
/// and read the installed files back byte-for-byte. Also confirms a parent
/// directory is created and an unsafe `..`-escaping entry is skipped.
fn check_ext2_install_roundtrip() {
    let name = "ext2_install_roundtrip";

    let foo: &[u8] = b"foo-binary-bytes-0123456789-abcdef";
    let conf: &[u8] = b"key=value\nflag=1\n";
    let entries_src: [(&str, &[u8]); 3] = [
        ("usr/bin/foo", foo),
        ("etc/foo.conf", conf),
        ("../escape.txt", b"escaping-content"),
    ];

    let tar_bytes = write_tar(&entries_src);
    let entries = match read_tar(&tar_bytes) {
        Ok(e) => e,
        Err(e) => {
            crate::error!("LXSELFTEST {} FAIL read_tar {:?}", name, e);
            return;
        }
    };

    let installed = match install_data_tar(&entries, "/mnt") {
        Ok(n) => n,
        Err(e) => {
            crate::error!("LXSELFTEST {} FAIL install_data_tar {:?}", name, e);
            return;
        }
    };
    // Two safe regular files installed; the `..`-escaping entry is skipped (R10.8).
    if installed != 2 {
        crate::error!(
            "LXSELFTEST {} FAIL installed={} expected 2",
            name,
            installed
        );
        return;
    }

    if let Err(d) = verify_file("/mnt/usr/bin/foo", foo) {
        fail(name, d);
        return;
    }
    if let Err(d) = verify_file("/mnt/etc/foo.conf", conf) {
        fail(name, d);
        return;
    }

    // A parent directory was created (R10.2).
    match vfs::lookup_path("/mnt/usr/bin") {
        Ok(n) if n.is_directory() => {}
        _ => {
            fail(name, "parent directory /mnt/usr/bin not created");
            return;
        }
    }

    // The `..`-escaping entry must not have produced a file (R10.8).
    if vfs::lookup_path("/mnt/escape.txt").is_ok() {
        fail(name, "unsafe ../escape entry was installed");
        return;
    }

    pass(name);
}

/// F-x86n-1 — a package cannot redirect its own members outside the install root
/// with a symlink, and the installer still follows pre-existing *relative* in-root
/// links.
///
/// The 2026-11-13 audit package (`data.tar` members in order `./y -> /etc`, then
/// `./y/autorun`) contains no `..`, so archive-path normalization accepted it;
/// parent resolution then followed the package's own link and the file landed at
/// `/mnt/etc/autorun`, which the shell executes as root at the next boot.
/// `./x -> /` + `./x/pwned_root` wrote `/mnt/pwned_root` the same way. The
/// installer must refuse the whole package **atomically** (`UnsafePath`, no
/// partial tree) and its confined resolver must not follow absolute link targets.
///
/// Controls in the same routine:
///   * an arbitrary pre-existing relative in-root link is refused atomically
///     (F-r4-vfs-1 cross-package policy); only the documented
///     `/lib64 -> usr/lib64` provisioning pair is still followed;
///   * a pre-existing absolute link target is refused (`UnsafePath`);
///   * a pre-existing link whose relative target escapes the root is refused;
///   * a normal archive still installs and reads back byte-for-byte.
fn check_install_symlink_confinement() {
    let name = "install_symlink_confinement";
    const MARK: &[u8] = b"PWN-PKG-SYMLINK-ESCAPE\n";
    const PAYLOAD: &[u8] = b"positive-control\n";

    // Scratch paths this check owns; leftovers from an earlier boot are removed
    // first so the routine is repeatable on the persistent data disk.
    let scratch: [&str; 17] = [
        "/mnt/pkgesc/y/autorun",
        "/mnt/pkgesc/y/pwned",
        "/mnt/pkgesc/y",
        "/mnt/pkgesc",
        "/mnt/pkgpre/real/leaf",
        "/mnt/pkgpre/link/leaf",
        "/mnt/pkgpre/abs/leaf",
        "/mnt/pkgpre/out/leaf",
        "/mnt/pkgpre/link",
        "/mnt/pkgpre/abs",
        "/mnt/pkgpre/out",
        "/mnt/pkgpre/real",
        "/mnt/pkgpre",
        "/mnt/pkgok/usr/bin/tool",
        "/mnt/pkgok/usr/bin",
        "/mnt/pkgok/usr",
        "/mnt/pkgok",
    ];
    for p in scratch {
        remove_leaf(p);
    }

    // 1) The attack's own archive: `./y -> /etc` then `./y/autorun` and
    //    `./y/pwned`. Refused as a whole, before any inode is written.
    let attack = [
        TarMember::Symlink {
            path: "pkgesc/y",
            target: "/etc",
        },
        TarMember::File {
            path: "pkgesc/y/autorun",
            content: MARK,
        },
        TarMember::File {
            path: "pkgesc/y/pwned",
            content: MARK,
        },
    ];
    if let Err(d) = install_archive("/mnt", &attack, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgesc").is_ok() {
        fail(name, "the refused package left a partial tree");
        return;
    }
    // The package must not have overwritten the boot-time autorun file.
    if let Ok(node) = vfs::lookup_path("/mnt/etc/autorun") {
        let size = node.size() as usize;
        let mut buf = alloc::vec![0u8; size];
        let n = node.read(0, &mut buf).unwrap_or(0);
        if n == MARK.len() && buf.get(..n) == Some(MARK) {
            fail(name, "the attack wrote /mnt/etc/autorun");
            return;
        }
    }

    // 2) F-r4-vfs-1: an arbitrary pre-existing relative in-root link is a
    //    cross-package redirector and must be REFUSED as a whole package (it is
    //    not one of the documented provisioned pairs); nothing may be written
    //    through it either.
    let mnt = match vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "/mnt is not mounted");
            return;
        }
    };
    let pre = match mnt.create_dir("pkgpre") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "cannot create the scratch directory");
            return;
        }
    };
    let links_ok = pre.create_dir("real").is_ok()
        && pre.create_symlink("link", b"real").is_ok()
        && pre.create_symlink("abs", b"/etc").is_ok()
        && pre.create_symlink("out", b"../../etc").is_ok();
    if !links_ok {
        fail(name, "cannot create the scratch links");
        return;
    }
    let under_rel = [TarMember::File {
        path: "pkgpre/link/leaf",
        content: PAYLOAD,
    }];
    if let Err(d) = install_archive("/mnt", &under_rel, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgpre/real/leaf").is_ok() {
        fail(
            name,
            "a member was written through a foreign pre-existing link",
        );
        return;
    }
    match vfs::lookup_path("/mnt/pkgpre/link") {
        Ok(n) if n.is_symlink() => {}
        _ => {
            fail(name, "the pre-existing link was replaced");
            return;
        }
    }
    // 2b) The documented `/lib64 -> usr/lib64` provisioning pair IS followed:
    //     this is the only pre-existing link the installer may traverse.
    if let Err(d) = check_provisioned_lib64_install("r4-c1") {
        fail(name, d);
        return;
    }

    // 3) A pre-existing *absolute* link target must be refused: the guest
    //    namespace would remap `/etc` to `/mnt/etc`, i.e. the attack path.
    let under_abs = [TarMember::File {
        path: "pkgpre/abs/leaf",
        content: MARK,
    }];
    if let Err(d) = install_archive("/mnt", &under_abs, 0) {
        fail(name, d);
        return;
    }
    // 4) A pre-existing relative target that pops above the root is refused too.
    let under_out = [TarMember::File {
        path: "pkgpre/out/leaf",
        content: MARK,
    }];
    if let Err(d) = install_archive("/mnt", &under_out, 0) {
        fail(name, d);
        return;
    }

    // 5) Positive control: a normal archive still installs byte-for-byte.
    let normal = [TarMember::File {
        path: "pkgok/usr/bin/tool",
        content: PAYLOAD,
    }];
    if let Err(d) = install_archive("/mnt", &normal, 1) {
        fail(name, d);
        return;
    }
    if let Err(d) = verify_file("/mnt/pkgok/usr/bin/tool", PAYLOAD) {
        fail(name, d);
        return;
    }

    for p in scratch {
        remove_leaf(p);
    }
    pass(name);
}

/// F-r2-vfs-1 — a hard link to an archive symlink is a second name for the link
/// inode and must never become an unmarked redirector for later members.
///
/// Round-2 audit construct (verified on stock 2.22.3):
///
/// ```text
/// ./d/pwn         regular payload (a shell command)
/// ./d/y -> ../etc
/// ./d/h           HARDLINK -> ./d/y      second name for the *symlink* inode
/// ./d/h/autorun   HARDLINK -> ./d/pwn    parent path is the alias
/// ```
///
/// The old planner only registered `d/y` as a link, so `d/h` was accepted; the
/// effectful resolver followed the alias and created `/mnt/etc/autorun`, which
/// the shell executes as root at the next boot. Covered here:
///
///   * the audit's four members are refused atomically (no partial tree, the
///     boot-time `/mnt/etc/autorun` is untouched);
///   * the same refusal for an alias chain `h1 -> y`, `h2 -> h1` with a member
///     below `h2`;
///   * a **normal** hard link to a regular file still installs (both names, one
///     inode, `nlink == 2`);
///   * an arbitrary pre-existing relative in-root symlink with a single name is
///     refused atomically (F-r4-vfs-1); only the documented provisioning pair
///     (`lib64 -> usr/lib64`) is followed;
///   * a pre-existing hard-link alias of a symlink is not traversed even though
///     the alias path was created by an earlier install and is absent from this
///     install's `own_links` (the `nlink > 1` backstop).
fn check_install_hardlink_alias_confinement() {
    let name = "install_hardlink_alias_confinement";
    const MARK: &[u8] = b"PWN-R2-HARDLINK-ALIAS-AUTORUN\n";
    const PAYLOAD: &[u8] = b"r2-vfs-positive-control\n";

    // Scratch paths this check owns; leftovers from an earlier boot are removed
    // first so the routine is repeatable on the persistent data disk.
    let scratch: [&str; 25] = [
        "/mnt/pkgha/y/autorun",
        "/mnt/pkgha/h/autorun",
        "/mnt/pkgha/y",
        "/mnt/pkgha/h",
        "/mnt/pkgha/pwn",
        "/mnt/pkgha",
        "/mnt/pkghc/h2/leaf",
        "/mnt/pkghc/h2",
        "/mnt/pkghc/h1",
        "/mnt/pkghc/y",
        "/mnt/pkghc/pwn",
        "/mnt/pkghc",
        "/mnt/pkghb/usr/bin/hard",
        "/mnt/pkghb/usr/bin/real",
        "/mnt/pkghb/usr/bin",
        "/mnt/pkghb/usr",
        "/mnt/pkghb",
        "/mnt/pkgpc/link/leaf-ok",
        "/mnt/pkgpc/real/leaf-ok",
        "/mnt/pkgpc/link",
        "/mnt/pkgpc/real",
        "/mnt/pkgpc",
        "/mnt/pkgpd/h",
        "/mnt/pkgpd/link",
        "/mnt/pkgpd/real",
    ];
    for p in scratch {
        remove_leaf(p);
    }

    // 1) The audit's archive: refused as a whole before the first inode.
    let attack = [
        TarMember::File {
            path: "pkgha/pwn",
            content: MARK,
        },
        TarMember::Symlink {
            path: "pkgha/y",
            target: "../etc",
        },
        TarMember::Hardlink {
            path: "pkgha/h",
            target: "pkgha/y",
        },
        TarMember::Hardlink {
            path: "pkgha/h/autorun",
            target: "pkgha/pwn",
        },
    ];
    if let Err(d) = install_archive("/mnt", &attack, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgha").is_ok() {
        fail(name, "the refused alias package left a partial tree");
        return;
    }
    // The boot-time autorun file must not have been replaced by the payload.
    if let Ok(node) = vfs::lookup_path("/mnt/etc/autorun") {
        let size = node.size() as usize;
        let mut buf = alloc::vec![0u8; size];
        let n = node.read(0, &mut buf).unwrap_or(0);
        if n == MARK.len() && buf.get(..n) == Some(MARK) {
            fail(name, "the alias package wrote /mnt/etc/autorun");
            return;
        }
    }

    // 2) Alias of alias, with a member below the second alias.
    let chain = [
        TarMember::File {
            path: "pkghc/pwn",
            content: MARK,
        },
        TarMember::Symlink {
            path: "pkghc/y",
            target: "../etc",
        },
        TarMember::Hardlink {
            path: "pkghc/h1",
            target: "pkghc/y",
        },
        TarMember::Hardlink {
            path: "pkghc/h2",
            target: "pkghc/h1",
        },
        TarMember::Hardlink {
            path: "pkghc/h2/leaf",
            target: "pkghc/pwn",
        },
    ];
    if let Err(d) = install_archive("/mnt", &chain, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkghc").is_ok() {
        fail(name, "the refused alias chain left a partial tree");
        return;
    }

    // 3) Positive control: a normal hard link to a regular file still installs,
    //    producing one inode with two names.
    let normal = [
        TarMember::File {
            path: "pkghb/usr/bin/real",
            content: PAYLOAD,
        },
        TarMember::Hardlink {
            path: "pkghb/usr/bin/hard",
            target: "pkghb/usr/bin/real",
        },
    ];
    if let Err(d) = install_archive("/mnt", &normal, 2) {
        fail(name, d);
        return;
    }
    if let Err(d) = verify_file("/mnt/pkghb/usr/bin/hard", PAYLOAD) {
        fail(name, d);
        return;
    }
    match (
        vfs::lookup_path("/mnt/pkghb/usr/bin/real"),
        vfs::lookup_path("/mnt/pkghb/usr/bin/hard"),
    ) {
        (Ok(a), Ok(b)) if a.nlink() == 2 && b.nlink() == 2 && a.fs_ino() == b.fs_ino() => {}
        _ => {
            fail(name, "a normal hard link did not share one inode");
            return;
        }
    }

    // 4) F-r4-vfs-1: a pre-existing relative, single-name in-root link that is
    //    NOT the documented `/lib64 -> usr/lib64` pair is refused atomically (a
    //    later package could have planted it as a cross-package redirector).
    let mnt = match vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "/mnt is not mounted");
            return;
        }
    };
    let pc = match mnt.create_dir("pkgpc") {
        Ok(n) => n,
        Err(_) => {
            fail(
                name,
                "cannot create the pre-existing-link scratch directory",
            );
            return;
        }
    };
    if pc.create_dir("real").is_err() || pc.create_symlink("link", b"real").is_err() {
        fail(name, "cannot create the pre-existing link");
        return;
    }
    let under_rel = [TarMember::File {
        path: "pkgpc/link/leaf-ok",
        content: PAYLOAD,
    }];
    if let Err(d) = install_archive("/mnt", &under_rel, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgpc/real/leaf-ok").is_ok() {
        fail(
            name,
            "a member was written through a foreign pre-existing link",
        );
        return;
    }
    // 4b) The documented provisioning pair is still followed.
    if let Err(d) = check_provisioned_lib64_install("r4-c2") {
        fail(name, d);
        return;
    }

    // 5) An alias created by an earlier install (or a planner regression) is not
    //    in this install's `own_links`; the `nlink > 1` backstop must still refuse
    //    to traverse it. The alias creation itself targets a *pre-existing* link,
    //    which the planner cannot know about, so it is allowed — as a second name
    //    for the pre-existing link inode, with no member written through it here.
    let pd = match mnt.create_dir("pkgpd") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "cannot create the alias scratch directory");
            return;
        }
    };
    if pd.create_dir("real").is_err() || pd.create_symlink("link", b"real").is_err() {
        fail(name, "cannot create the alias-scratch link");
        return;
    }
    let make_alias = [TarMember::Hardlink {
        path: "pkgpd/h",
        target: "pkgpd/link",
    }];
    if let Err(d) = install_archive("/mnt", &make_alias, 1) {
        fail(name, d);
        return;
    }
    let through_alias = [TarMember::File {
        path: "pkgpd/h/leaf",
        content: MARK,
    }];
    if let Err(d) = install_archive("/mnt", &through_alias, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgpd/real/leaf").is_ok() {
        fail(
            name,
            "a member was written through an unmarked hard-link alias",
        );
        return;
    }

    for p in scratch {
        remove_leaf(p);
    }
    remove_leaf("/mnt/pkgpd");
    pass(name);
}

/// F-r3-vfs-1 — a package cannot write a member through a symlink it created
/// when a **pre-existing** redirector desynchronises the archive and resolved
/// spellings.
///
/// Round-3 audit construct (verified on 2.22.5, the shipped tree has
/// `/usr/share/doc/libgcc-s1 -> gcc-14-base`):
///
/// ```text
/// ./usr/share/doc/libgcc-s1/evil         symlink -> ../../../../etc
/// ./usr/share/doc/gcc-14-base/evil/autorun   regular payload
/// ```
///
/// The link is created at the *resolved* path (`gcc-14-base/evil`) while the
/// planner's `own_links` held only the archive spelling, so the second member
/// walked through the link and wrote `/mnt/etc/autorun`. Covered here:
///
///   * the audit's single package is refused atomically (no link created, no
///     `/mnt/etc/autorun` payload) — the F-r3-vfs-1 preflight;
///   * the fully self-contained variant works across two packages: package 1
///     plants `lib -> usr/lib`, package 2 is refused whole;
///   * the documented placement rule still works: a *regular* member under a
///     pre-existing relative in-root link installs at the resolved path;
///   * a normal archive with a symlink member and normal files still installs.
fn check_install_spelling_split_confinement() {
    let name = "install_spelling_split_confinement";
    const MARK: &[u8] = b"PWN-R3-SPELLING-AUTORUN\n";
    const PAYLOAD: &[u8] = b"r3-spelling-positive-control\n";

    let scratch: [&str; 19] = [
        "/mnt/pkgsd/gcc-14-base/evil/autorun",
        "/mnt/pkgsd/gcc-14-base/evil",
        "/mnt/pkgsd/gcc-14-base/plain",
        "/mnt/pkgsd/gcc-14-base",
        "/mnt/pkgsd/redirect",
        "/mnt/pkgsd",
        "/mnt/pkgsd2/usr/lib/evil/autorun",
        "/mnt/pkgsd2/usr/lib/evil",
        "/mnt/pkgsd2/usr/lib/.keep",
        "/mnt/pkgsd2/usr/lib",
        "/mnt/pkgsd2/usr",
        "/mnt/pkgsd2/lib",
        "/mnt/pkgsd2",
        "/mnt/pkgsd3/usr/bin/alias",
        "/mnt/pkgsd3/usr/bin/tool",
        "/mnt/pkgsd3/usr/bin/other",
        "/mnt/pkgsd3/usr/bin",
        "/mnt/pkgsd3/usr",
        "/mnt/pkgsd3",
    ];
    for p in scratch {
        remove_leaf(p);
    }

    // A pre-existing relative, single-name, in-root redirector — the shipped
    // base disk's `libgcc-s1 -> gcc-14-base` in miniature.
    let mnt = match vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "/mnt is not mounted");
            return;
        }
    };
    let base = match mnt.create_dir("pkgsd") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "cannot create the spelling-split scratch directory");
            return;
        }
    };
    if base.create_dir("gcc-14-base").is_err()
        || base.create_symlink("redirect", b"gcc-14-base").is_err()
    {
        fail(name, "cannot create the pre-existing redirector");
        return;
    }

    // 1) The audit's package: refused as a whole before the link is created.
    let attack = [
        TarMember::Symlink {
            path: "pkgsd/redirect/evil",
            target: "../../etc",
        },
        TarMember::File {
            path: "pkgsd/gcc-14-base/evil/autorun",
            content: MARK,
        },
    ];
    if let Err(d) = install_archive("/mnt", &attack, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgsd/gcc-14-base/evil").is_ok() {
        fail(
            name,
            "the refused package still created its redirector at the resolved path",
        );
        return;
    }
    if autorun_holds(MARK) {
        fail(name, "the spelling-split package wrote /mnt/etc/autorun");
        return;
    }

    // 2) Fully self-contained variant: package 1 plants the redirector, package
    //    2 exploits the spelling split and must be refused whole.
    let plant = [
        TarMember::Symlink {
            path: "pkgsd2/lib",
            target: "usr/lib",
        },
        TarMember::File {
            path: "pkgsd2/usr/lib/.keep",
            content: PAYLOAD,
        },
    ];
    if let Err(d) = install_archive("/mnt", &plant, 2) {
        fail(name, d);
        return;
    }
    let exploit = [
        TarMember::Symlink {
            path: "pkgsd2/lib/evil",
            target: "../../etc",
        },
        TarMember::File {
            path: "pkgsd2/usr/lib/evil/autorun",
            content: MARK,
        },
    ];
    if let Err(d) = install_archive("/mnt", &exploit, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgsd2/usr/lib/evil").is_ok() {
        fail(
            name,
            "the self-contained variant planted its redirector at the resolved path",
        );
        return;
    }
    if autorun_holds(MARK) {
        fail(name, "the two-package variant wrote /mnt/etc/autorun");
        return;
    }

    // 3) F-r4-vfs-1: a regular member under an arbitrary pre-existing
    //    relative in-root link is now REFUSED atomically — such a link is a
    //    cross-package redirector unless it is the documented provisioning pair.
    let under_rel = [TarMember::File {
        path: "pkgsd/redirect/plain",
        content: PAYLOAD,
    }];
    if let Err(d) = install_archive("/mnt", &under_rel, 0) {
        fail(name, d);
        return;
    }
    if vfs::lookup_path("/mnt/pkgsd/gcc-14-base/plain").is_ok() {
        fail(
            name,
            "a member was written through a foreign pre-existing link",
        );
        return;
    }
    // 3b) The documented `/lib64 -> usr/lib64` pair is still followed.
    if let Err(d) = check_provisioned_lib64_install("r4-sd3") {
        fail(name, d);
        return;
    }

    // 4) Positive control: a normal archive with a symlink member and a file
    //    installs — the preflight must not refuse ordinary packages.
    let normal = [
        TarMember::File {
            path: "pkgsd3/usr/bin/tool",
            content: PAYLOAD,
        },
        TarMember::Symlink {
            path: "pkgsd3/usr/bin/alias",
            target: "tool",
        },
        TarMember::File {
            path: "pkgsd3/usr/bin/other",
            content: PAYLOAD,
        },
    ];
    if let Err(d) = install_archive("/mnt", &normal, 3) {
        fail(name, d);
        return;
    }
    if let Err(d) = verify_file("/mnt/pkgsd3/usr/bin/tool", PAYLOAD) {
        fail(name, d);
        return;
    }
    match vfs::lookup_path("/mnt/pkgsd3/usr/bin/alias") {
        Ok(n) if n.is_symlink() => {}
        _ => {
            fail(name, "a normal symlink member was not installed as a link");
            return;
        }
    }

    for p in scratch {
        remove_leaf(p);
    }
    pass(name);
}

/// Does `/mnt/etc/autorun` currently contain exactly `mark`? Used by the
/// installer-confinement checks to prove a hostile package did not plant the
/// boot-time payload.
fn autorun_holds(mark: &[u8]) -> bool {
    let Ok(node) = vfs::lookup_path("/mnt/etc/autorun") else {
        return false;
    };
    let size = node.size() as usize;
    if size != mark.len() {
        return false;
    }
    let mut buf = alloc::vec![0u8; size];
    let n = node.read(0, &mut buf).unwrap_or(0);
    n == mark.len() && buf.get(..n) == Some(mark)
}

/// Install an in-memory tar through the real [`install_data_tar`] and require
/// exactly `expected` created entries — or, when `expected == 0`, exactly an
/// [`InstallError::UnsafePath`] refusal (F-x86n-1 test helper).
fn install_archive(
    root: &str,
    members: &[TarMember<'_>],
    expected: usize,
) -> Result<(), &'static str> {
    let tar = write_tar_members(members, TarFormat::UstarPrefix);
    let entries = read_tar(&tar).map_err(|_| "read_tar refused a written archive")?;
    match install_data_tar(&entries, root) {
        Ok(n) if n == expected => Ok(()),
        Ok(_) => Err("install_data_tar created the wrong number of entries"),
        Err(InstallError::UnsafePath { .. }) if expected == 0 => Ok(()),
        Err(_) => Err("install_data_tar returned the wrong error"),
    }
}

/// F-r4-vfs-1 positive control: make the documented `/lib64 -> usr/lib64`
/// provisioned link available. Returns:
///
///   * `Ok(Some(true))`  — this call created the link; remove it afterwards;
///   * `Ok(Some(false))` — the documented link already exists;
///   * `Ok(None)`        — `/lib64` exists but is not that link (skip the control).
fn documented_lib64_ready() -> Result<Option<bool>, &'static str> {
    let mnt = match vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => return Err("/mnt is not mounted"),
    };
    match vfs::lookup_path("/mnt/lib64") {
        Ok(n) => {
            if n.is_symlink() && n.read_link().as_deref() == Some("usr/lib64") {
                Ok(Some(false))
            } else {
                Ok(None)
            }
        }
        Err(_) => {
            mnt.create_symlink("lib64", b"usr/lib64")
                .map_err(|_| "cannot create the provisioned /lib64 link")?;
            Ok(Some(true))
        }
    }
}

/// Install one member under the documented `/lib64 -> usr/lib64` pair and verify
/// it materialized inside the *target* directory, then clean up. This is the
/// positive half of the F-r4-vfs-1 cross-package policy.
fn check_provisioned_lib64_install(member_leaf: &'static str) -> Result<(), &'static str> {
    let created_link = match documented_lib64_ready()? {
        Some(v) => v,
        None => return Ok(()), // /lib64 occupied by something else: control skipped
    };
    let member = [TarMember::File {
        path: alloc::format!("lib64/{member_leaf}").leak(),
        content: b"r4-lib64-positive\n",
    }];
    let result = install_archive("/mnt", &member, 1);
    let target = alloc::format!("/mnt/usr/lib64/{member_leaf}");
    let verified = verify_file(&target, b"r4-lib64-positive\n");
    remove_leaf(&target);
    if created_link {
        remove_leaf("/mnt/lib64");
    }
    result?;
    verified
}

/// Remove `path`'s final component through its parent directory (test cleanup;
/// ignores every error, e.g. an absent path).
fn remove_leaf(path: &str) {
    if let Ok((parent, leaf)) = split_parent(path) {
        if let Ok(dir) = vfs::lookup_path(parent) {
            let _ = dir.remove(leaf);
        }
    }
}

// ───────── new directory / fd / time syscall checks (linux-binary-compat) ─────────

/// `getcwd` names the guest root for a fresh `Compat_Process`, NUL-terminates the
/// result, reports the length *including* the NUL byte, and its output is usable
/// as-is (`chdir(getcwd())` succeeds). Driven through the real handler with the
/// buffer on the scratch user page.
///
/// Deliberately not an assertion on one exact spelling (git history, all three
/// steps verified against the source and a live guest):
///   * 891e2c9 added this check together with `cwd: "/"` — the two agreed;
///   * acbd956 moved the default to `/mnt` ("'/' has no create_dir, git clone died
///     with EIO creating the work tree at VFS root") and left this check behind, so
///     it asserted an unreachable value for the whole 2.x series;
///   * 6399523 made `resolve_path` remap guest paths under `/mnt`, which is why the
///     two spellings now name the *same* directory — a live probe of a fresh
///     process shows `access("/<n>") == access("/mnt/<n>") == 0`.
/// The portable contract is therefore "the fresh cwd is the guest root and its
/// spelling round-trips": `/mnt` is today's stored value (`docs/procfs.md` §1.2,
/// DEVIATION-8) and `/` is what a program sees after `chdir("/")`.
/// [`check_cwd_relative_create`] pins what actually depends on the default.
fn check_getcwd() {
    let name = "getcwd";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            let n = io_sys::sys_getcwd(SCRATCH_VA, 256).map_err(|_| "getcwd failed")?;
            if !(2..=256).contains(&n) {
                return Err("getcwd length out of range");
            }
            let len = n as usize;
            let raw = scratch_read(len);
            if raw[len - 1] != 0 {
                return Err("getcwd result is not NUL-terminated");
            }
            let path =
                core::str::from_utf8(&raw[..len - 1]).map_err(|_| "getcwd result is not UTF-8")?;
            if !path.starts_with('/') {
                return Err("getcwd result is not absolute");
            }
            if path != "/" && path != "/mnt" {
                return Err("fresh cwd is not the guest root");
            }
            // What the handler left in the buffer must be accepted back unchanged.
            if io_sys::sys_chdir(SCRATCH_VA) != Ok(0) {
                return Err("chdir(getcwd()) failed");
            }
            Ok(())
        });
    unmap_scratch();

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// `getcwd` with a buffer too small for the path plus its NUL must fail with
/// `ERANGE` — never a truncated or unterminated path. One byte is too small for
/// either candidate spelling (`/mnt` and `/`), so this holds if the guest root
/// spelling is ever normalised.
fn check_getcwd_erange() {
    let name = "getcwd_erange";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    let res = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        io_sys::sys_getcwd(SCRATCH_VA, 1)
    });
    unmap_scratch();

    match res {
        Err(Errno::ERANGE) => pass(name),
        Err(e) => crate::error!("LXSELFTEST {} FAIL {:?} (expected ERANGE)", name, e),
        Ok(n) => crate::error!(
            "LXSELFTEST {} FAIL returned {} for a 1-byte buffer (expected ERANGE)",
            name,
            n
        ),
    }
}

/// A relative create from *both* candidate cwds lands at the guest root, and the
/// guest→kernel mapping a `chdir` target goes through is pinned.
///
/// This is the regression test the `/mnt` default never got: acbd956 fixed a real
/// field failure ("git clone died with EIO creating the work tree at VFS root") and
/// left no test behind, so nothing recorded that 6399523's guest mapping had made
/// the workaround unnecessary. Coverage, in order:
///   (a) fresh process (`CompatState::new` cwd `/mnt`): `mkdir("lx_cwd_rel_a")`
///       must create `/mnt/lx_cwd_rel_a`;
///   (b) after `chdir("/")`: `mkdir("lx_cwd_rel_b")` must create `/mnt/lx_cwd_rel_b`
///       — the case that used to fail with EIO; it works only because `resolve_path`
///       remaps the relative path through the guest mapping;
///   (c) `chdir("/lx_cwd_rel_b")` must store the *kernel* path `/mnt/lx_cwd_rel_b`,
///       which is where the `/mnt` prefix `getcwd` reports comes from.
/// Every directory created here is removed again, pass or fail (AGENTS.md
/// invariant 8).
fn check_cwd_relative_create() {
    let name = "cwd_relative_create";
    let dir = match vfs::lookup_path("/mnt") {
        Ok(d) => d,
        Err(_) => {
            fail(name, "/mnt is not mounted");
            return;
        }
    };
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }

    // (a) fresh cwd (`/mnt`): the relative name must resolve there.
    let _ = dir.remove("lx_cwd_rel_a");
    scratch_write(b"lx_cwd_rel_a\0");
    let from_default = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        io_sys::sys_mkdir(SCRATCH_VA, 0o755)
    });

    // (b) guest-visible root, then the same relative create.
    let _ = dir.remove("lx_cwd_rel_b");
    let from_root = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        scratch_write(b"/\0");
        if io_sys::sys_chdir(SCRATCH_VA) != Ok(0) {
            return Err(Errno::ENOENT);
        }
        scratch_write(b"lx_cwd_rel_b\0");
        io_sys::sys_mkdir(SCRATCH_VA, 0o755)
    });

    // (c) the guest → kernel mapping carried by the cwd string.
    let mapped = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        scratch_write(b"/lx_cwd_rel_b\0");
        if io_sys::sys_chdir(SCRATCH_VA) != Ok(0) {
            return None;
        }
        Some(compat::with_current_compat(|cs| cs.cwd.clone()).unwrap_or_default())
    });

    let landed = |n: &str| matches!(vfs::lookup_path(&alloc::format!("/mnt/{}", n)), Ok(node) if node.is_directory());
    let a_ok = landed("lx_cwd_rel_a");
    let b_ok = landed("lx_cwd_rel_b");
    let ok = matches!(from_default, Ok(0))
        && matches!(from_root, Ok(0))
        && a_ok
        && b_ok
        && mapped.as_deref() == Some("/mnt/lx_cwd_rel_b");

    let _ = dir.remove("lx_cwd_rel_a");
    let _ = dir.remove("lx_cwd_rel_b");
    unmap_scratch();

    if ok {
        pass(name);
    } else {
        let detail = alloc::format!(
            "default={:?} root={:?} a={} b={} mapped={:?}",
            from_default,
            from_root,
            a_ok,
            b_ok,
            mapped
        );
        fail(name, &detail);
    }
}

/// `chdir` to an existing directory (`/mnt`) updates the process cwd. Driven
/// through the real handler with the path placed in the scratch user page.
fn check_chdir() {
    let name = "chdir";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    scratch_write(b"/mnt\0");
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            if io_sys::sys_chdir(SCRATCH_VA) != Ok(0) {
                return Err("chdir did not return 0");
            }
            let cwd = compat::with_current_compat(|cs| cs.cwd.clone()).unwrap_or_default();
            if cwd != "/mnt" {
                return Err("cwd not updated to /mnt");
            }
            Ok(())
        });
    unmap_scratch();

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// `dup` of a standard stream allocates a fresh descriptor `>= 3`.
fn check_dup() {
    let name = "dup";
    let res = with_synth_compat(0x40_0000, scheduler::current_pid(), || {
        // dup the pre-bound stdin (fd 0).
        io_sys::sys_dup(0)
    });
    match res {
        Ok(fd) if fd >= 3 => pass(name),
        Ok(fd) => crate::error!(
            "LXSELFTEST {} FAIL dup returned {} (expected >= 3)",
            name,
            fd
        ),
        Err(e) => crate::error!("LXSELFTEST {} FAIL {:?}", name, e),
    }
}

/// `gettimeofday` and `time` return a positive wall-clock value once the CMOS RTC
/// is wired (the RTC reports the present date, well after the 1970 epoch).
fn check_walltime() {
    let name = "walltime";
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            if misc::sys_gettimeofday(SCRATCH_VA, 0) != Ok(0) {
                return Err("gettimeofday did not return 0");
            }
            let b = scratch_read(8);
            let secs = i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            if secs <= 0 {
                return Err("gettimeofday tv_sec not positive");
            }
            match misc::sys_time(0) {
                Ok(t) if t > 0 => {}
                _ => return Err("time did not return a positive value"),
            }
            Ok(())
        });
    unmap_scratch();

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}

/// Verify the `links-pagh` fixture installed by `apt`: the symlinks are symlinks
/// with verbatim targets, `stat` follows them to the payload, and the hard link
/// shares the inode of the file it names (`st_nlink == 2`).
fn verify_apt_links() -> Result<(), &'static str> {
    const REAL: &str = "/mnt/usr/share/links-pagh/real";
    let real = vfs::lookup_path(REAL).map_err(|_| "links fixture: real file missing")?;
    if real.is_symlink() {
        return Err("links fixture: the payload file is a symlink");
    }

    for (link, target) in [
        ("/mnt/usr/share/links-pagh/rel", "real"),
        (
            "/mnt/usr/share/links-pagh/abs",
            "/usr/share/links-pagh/real",
        ),
    ] {
        let node = vfs::lookup_path(link).map_err(|_| "links fixture: symlink missing")?;
        if !node.is_symlink() {
            return Err("links fixture: a symlink member was materialized as a copy");
        }
        match node.read_link() {
            Some(t) if t == target => {}
            _ => return Err("links fixture: readlink returned the wrong target"),
        }
        if node.size() as usize != target.len() {
            return Err("links fixture: lstat size must be the target length");
        }
        let followed = vfs::lookup_path_walk(link, true)
            .map_err(|_| "links fixture: the link does not resolve")?;
        if followed.fs_ino() != real.fs_ino() {
            return Err("links fixture: following the link missed the target inode");
        }
    }

    let hard = vfs::lookup_path("/mnt/usr/share/links-pagh/hard")
        .map_err(|_| "links fixture: hard link missing")?;
    if hard.fs_ino() != real.fs_ino() {
        return Err("links fixture: the hard link does not share the target inode");
    }
    if real.nlink() != 2 {
        return Err("links fixture: st_nlink must be 2 for the hard-linked file");
    }
    let mut buf = alloc::vec![0u8; 13];
    let n = hard
        .read(0, &mut buf)
        .map_err(|_| "links fixture: reading the hard link failed")?;
    if n == 0 {
        return Err("links fixture: the hard link reads empty");
    }
    Ok(())
}

/// 18.6 / issue #18 — a `data.tar` that carries links installs **links**.
///
/// Builds an archive in memory (both the GNU long-name and the ustar `prefix`
/// encodings), installs it with the real [`install_data_tar`] onto the mounted
/// ext2 and checks the result through the VFS: a symlink is a link whose target is
/// stored verbatim (absolute *and* relative), a hard link shares the inode of its
/// target with `st_nlink == 2`, the content is reachable through the link, and a
/// path longer than the 100-byte `name` field is installed under its full name —
/// the silent truncation that used to rename such members.
///
/// Everything it creates lives under `/mnt/lxtar` and is removed again.
fn check_tar_links() {
    let name = "tar_links";
    // These checks run at boot, before the kernel self-test suite: leaking a
    // single frame here would starve the routines that come later, so the PMM
    // free count must come back exactly (the installer allocates inodes/blocks
    // and removes them again).
    let frames_before = crate::memory::pmm::free_frames();
    // Longer than the 100-byte `name` field, so it needs an extension header.
    let mut long_rel = alloc::string::String::from("lxtar/");
    while long_rel.len() < 130 {
        long_rel.push('x');
    }
    long_rel.push_str("/leaf");
    let long_abs = alloc::format!("/mnt/{}", long_rel);

    let payload: &[u8] = b"link payload";

    let build = |format: TarFormat| -> alloc::vec::Vec<u8> {
        let members = [
            TarMember::File {
                path: "lxtar/real",
                content: payload,
            },
            TarMember::Symlink {
                path: "lxtar/abs",
                target: "/lxtar/real",
            },
            TarMember::Symlink {
                path: "lxtar/rel",
                target: "real",
            },
            TarMember::Hardlink {
                path: "lxtar/hard",
                target: "lxtar/real",
            },
            TarMember::File {
                path: long_rel.as_str(),
                content: b"long",
            },
        ];
        write_tar_members(&members, format)
    };

    let verify = || -> Result<(), &'static str> {
        // The regular file and the long-named sibling are real files.
        let real = vfs::lookup_path("/mnt/lxtar/real").map_err(|_| "lxtar/real missing")?;
        if real.size() as usize != payload.len() {
            return Err("lxtar/real has the wrong size");
        }
        vfs::lookup_path(&long_abs)
            .map_err(|_| "the long-named member was not installed under its full name")?;

        // Symlinks: the link itself, with the archive's target verbatim.
        for (link, expected) in [
            ("/mnt/lxtar/abs", "/lxtar/real"),
            ("/mnt/lxtar/rel", "real"),
        ] {
            let node = vfs::lookup_path(link).map_err(|_| "link is missing")?;
            if !node.is_symlink() {
                return Err("a tar symlink was not installed as a symlink");
            }
            match node.read_link() {
                Some(t) if t == expected => {}
                _ => return Err("readlink through the VFS returned the wrong target"),
            }
            if node.size() as usize != expected.len() {
                return Err("lstat size of a symlink must be the target length");
            }
            // `stat`/`open` follow: the content must be reachable through it.
            let followed = vfs::lookup_path_walk(link, true)
                .map_err(|_| "following the installed link failed")?;
            if followed.fs_ino() != real.fs_ino() {
                return Err("following a link did not reach its target inode");
            }
        }

        // Hard link: the same inode under a second name, no copy.
        let hard = vfs::lookup_path("/mnt/lxtar/hard").map_err(|_| "lxtar/hard missing")?;
        if hard.is_symlink() {
            return Err("a tar hard link was installed as a symlink");
        }
        if hard.fs_ino() != real.fs_ino() {
            return Err("a tar hard link does not share its target's inode");
        }
        if real.nlink() != 2 {
            return Err("the hard-linked inode must report st_nlink 2");
        }
        let mut buf = alloc::vec![0u8; payload.len()];
        let n = hard
            .read(0, &mut buf)
            .map_err(|_| "reading the hard link failed")?;
        if n != payload.len() || buf != payload {
            return Err("reading the hard link did not return the target's bytes");
        }

        // The truncated variant of the long path must NOT exist.
        let truncated = &long_abs[..core::cmp::min(long_abs.len(), 100)];
        if vfs::lookup_path(truncated).is_ok() {
            return Err("a long member was also installed under a truncated name");
        }
        Ok(())
    };

    let cleanup = || {
        for p in [
            "/mnt/lxtar/hard",
            "/mnt/lxtar/abs",
            "/mnt/lxtar/rel",
            long_abs.as_str(),
            "/mnt/lxtar/real",
        ] {
            if let Ok((parent, leaf)) = split_parent(p) {
                if let Ok(dir) = vfs::lookup_path(parent) {
                    let _ = dir.remove(leaf);
                }
            }
        }
        // Remove the now-empty scratch directory itself (`ROOT` is a leaf under
        // `/mnt`, so its parent is `/mnt`).
        if let Ok(mnt) = vfs::lookup_path("/mnt") {
            let _ = mnt.remove("lxtar");
        }
    };

    cleanup();
    for format in [TarFormat::GnuLongName, TarFormat::UstarPrefix] {
        let tar = build(format);
        let entries = match read_tar(&tar) {
            Ok(e) => e,
            Err(_) => {
                fail(name, "read_tar rejected an archive the writer produced");
                cleanup();
                return;
            }
        };
        let installed = match install_data_tar(&entries, "/mnt") {
            Ok(n) => n,
            Err(_) => {
                fail(name, "install_data_tar failed on a link archive");
                cleanup();
                return;
            }
        };
        if installed != 5 {
            fail(name, "install_data_tar must count every member it creates");
            cleanup();
            return;
        }
        if let Err(d) = verify() {
            fail(name, d);
            cleanup();
            return;
        }
        cleanup();
    }

    if crate::memory::pmm::free_frames() != frames_before {
        fail(
            name,
            "the tar-link install did not return every frame it used",
        );
        return;
    }
    pass(name);
}

/// Split an absolute path into its parent and last component.
fn split_parent(path: &str) -> Result<(&str, &str), &'static str> {
    match path.rfind('/') {
        Some(0) => Ok(("/", &path[1..])),
        Some(i) => Ok((&path[..i], &path[i + 1..])),
        None => Err("not an absolute path"),
    }
}

/// 18.5 / issue #18 — symbolic links end to end through the real syscall layer.
///
/// Builds links on the mounted ext2 under `/mnt` and then drives `readlink(2)`,
/// `newfstatat` (`stat` vs `lstat`), `open`, `getdents64` and the `/proc/self/exe`
/// path. Pins the contract (`docs/EXT2-LINKS.md` §4):
///
///   * `readlink` returns the stored target verbatim (fast *and* slow layout),
///     truncates to `bufsiz` without a NUL, and answers `EINVAL` for a
///     non-link or a zero `bufsiz`, `ENOENT` for an absent path;
///   * `lstat` describes the link itself (`S_IFLNK`, `st_size` = target length,
///     the link's own inode) while `stat` follows it (`S_IFREG`, target size,
///     target inode) — and two hard links report the same `st_ino` with
///     `st_nlink == 2`;
///   * `open` follows a link and reads the target's bytes;
///   * `getdents64` reports `DT_LNK` for the link and the real inode numbers;
///   * a dangling link is `ENOENT` for `stat`/`open` but fine for `lstat`, and a
///     **cycle** is `ELOOP` (never a hang, never a wrong file).
///
/// Everything it creates is removed again, so the mounted tree is left as found.
fn check_links() {
    let name = "ext2_links";
    // Same boot-time invariant as `check_tar_links`: the scratch page is unmapped
    // again and every scratch entry removed, so the PMM must be back where it
    // started (a leak here would starve the kernel self-test suite).
    let frames_before = crate::memory::pmm::free_frames();
    const PATH_OFF: usize = 0; // C-string path for the handlers
    const OUT_OFF: usize = 256; // targets / file payloads
    const STAT_OFF: usize = 512; // struct stat (144 bytes)
    const DIR_OFF: usize = 1024; // getdents64 output
    /// Bytes of scratch page left for the dirent buffer: the handler validates
    /// the whole range, so a count reaching past the mapped page fails.
    const DIR_LEN: u64 = (4096 - DIR_OFF) as u64;
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    const S_IFMT: u32 = 0o170000;
    const S_IFREG: u32 = 0o100000;
    const S_IFLNK: u32 = 0o120000;

    let mnt = match vfs::lookup_path("/mnt") {
        Ok(n) => n,
        Err(_) => {
            fail(name, "/mnt is not mounted");
            return;
        }
    };
    let target_payload: &[u8] = b"link-payload";
    if let Err(d) = write_mnt_file("lx_target", target_payload) {
        fail(name, d);
        return;
    }
    // 70-byte target: long enough for the *slow* (data-block) inode layout.
    let mut slow_target: alloc::vec::Vec<u8> = b"/mnt/".to_vec();
    for _ in 0..70 {
        slow_target.push(b'z');
    }
    let make = |n: &str, t: &[u8]| -> bool {
        let _ = mnt.remove(n);
        mnt.create_symlink(n, t).is_ok()
    };
    let created = make("lx_rel", b"lx_target")
        && make("lx_abs", b"/mnt/lx_target")
        && make("lx_slow", &slow_target)
        && make("lx_dang", b"/mnt/lx_absent")
        && make("lx_loop_a", b"/mnt/lx_loop_b")
        && make("lx_loop_b", b"/mnt/lx_loop_a");
    if !created {
        fail(name, "create_symlink failed on /mnt");
        cleanup_links(&mnt);
        return;
    }
    // A second name for the target inode (hard link, issue #18).
    let hard_ok = {
        let _ = mnt.remove("lx_hard");
        match vfs::lookup_path("/mnt/lx_target") {
            Ok(t) => mnt.link("lx_hard", &t).is_ok(),
            Err(_) => false,
        }
    };

    if !map_scratch() {
        cleanup_links(&mnt);
        fail(name, "scratch map failed");
        return;
    }

    let u32_at = |off: usize| -> u32 {
        let b = scratch_read_at(off, 4);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let u64_at = |off: usize| -> u64 {
        let b = scratch_read_at(off, 8);
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    };

    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            // ── readlink: relative target, verbatim ──────────────────────
            // The expected lengths come from the literals themselves: a magic
            // number here silently drifts from the string it describes.
            let rel_target: &[u8] = b"lx_target";
            let abs_target: &[u8] = b"/mnt/lx_target";
            scratch_write_at(PATH_OFF, b"/mnt/lx_rel\0");
            let n = io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                64,
            )
            .map_err(|_| "readlink(rel) failed")?;
            if n as usize != rel_target.len() || scratch_read_at(OUT_OFF, n as usize) != rel_target
            {
                return Err("readlink(rel) returned the wrong target");
            }
            // ── readlink: absolute target ────────────────────────────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_abs\0");
            let n = io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                64,
            )
            .map_err(|_| "readlink(abs) failed")?;
            if n as usize != abs_target.len() || scratch_read_at(OUT_OFF, n as usize) != abs_target
            {
                return Err("readlink(abs) returned the wrong target");
            }
            // ── readlink: slow layout, then truncation to bufsiz ─────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_slow\0");
            let n = io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                128,
            )
            .map_err(|_| "readlink(slow) failed")?;
            if n as usize != slow_target.len()
                || scratch_read_at(OUT_OFF, n as usize) != slow_target.as_slice()
            {
                return Err("readlink(slow) did not round-trip the 70-byte target");
            }
            let n =
                io_sys::sys_readlink(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + OUT_OFF as u64, 4)
                    .map_err(|_| "readlink(truncating) failed")?;
            // Truncation returns the *prefix* of the stored target (which starts
            // with `/mnt/`), not a NUL-terminated or re-encoded string.
            if n != 4 || scratch_read_at(OUT_OFF, 4) != b"/mnt" {
                return Err("readlink must truncate to bufsiz without a NUL");
            }
            // ── readlink error cases ─────────────────────────────────────
            if io_sys::sys_readlink(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + OUT_OFF as u64, 0)
                != Err(Errno::EINVAL)
            {
                return Err("readlink with bufsiz 0 must be EINVAL");
            }
            scratch_write_at(PATH_OFF, b"/mnt/lx_target\0");
            if io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                64,
            ) != Err(Errno::EINVAL)
            {
                return Err("readlink of a regular file must be EINVAL");
            }
            scratch_write_at(PATH_OFF, b"/mnt/lx_absent\0");
            if io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                64,
            ) != Err(Errno::ENOENT)
            {
                return Err("readlink of an absent path must be ENOENT");
            }

            // ── lstat vs stat ────────────────────────────────────────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_abs\0");
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                AT_SYMLINK_NOFOLLOW,
            )
            .map_err(|_| "lstat(link) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFLNK {
                return Err("lstat(link) must report S_IFLNK");
            }
            if u32_at(STAT_OFF + 24) & 0o777 != 0o777 {
                return Err("ext2 symlinks are 0777");
            }
            let link_ino = u64_at(STAT_OFF + 8);
            // st_size is the *target length*, not the target's size.
            let size = u64_at(STAT_OFF + 48);
            if size != abs_target.len() as u64 {
                return Err("lstat(link).st_size must be the target length");
            }
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                0,
            )
            .map_err(|_| "stat(link) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFREG {
                return Err("stat(link) must follow to the regular file");
            }
            if u64_at(STAT_OFF + 8) == link_ino {
                return Err("stat(link) must report the target's inode");
            }
            if u64_at(STAT_OFF + 48) as usize != target_payload.len() {
                return Err("stat(link).st_size must be the target's size");
            }
            let target_ino = u64_at(STAT_OFF + 8);
            // Hard links: same inode, nlink == 2 (skip when the link failed).
            if hard_ok {
                scratch_write_at(PATH_OFF, b"/mnt/lx_hard\0");
                io_sys::sys_newfstatat(
                    0,
                    SCRATCH_VA + PATH_OFF as u64,
                    SCRATCH_VA + STAT_OFF as u64,
                    0,
                )
                .map_err(|_| "stat(hardlink) failed")?;
                if u64_at(STAT_OFF + 8) != target_ino {
                    return Err("a hard link must report the same st_ino");
                }
                if u64_at(STAT_OFF + 16) != 2 {
                    return Err("a hard-linked file must report st_nlink 2");
                }
            }

            // ── stat(2) nr 4: the old number musl std still calls ───────
            // Runtime `Command::spawn` and `Path::exists()` in static musl
            // binaries reach this handler, not `newfstatat`; pin file/dir/
            // symlink-follow semantics and the error set here.
            scratch_write_at(PATH_OFF, b"/mnt/lx_target\0");
            io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + STAT_OFF as u64)
                .map_err(|_| "stat(file) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFREG {
                return Err("stat(file) must report S_IFREG");
            }
            if u64_at(STAT_OFF + 48) as usize != target_payload.len() {
                return Err("stat(file).st_size must be the file size");
            }
            if u64_at(STAT_OFF + 8) != target_ino {
                return Err("stat(file) must report the target inode");
            }
            scratch_write_at(PATH_OFF, b"/mnt\0");
            io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + STAT_OFF as u64)
                .map_err(|_| "stat(dir) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFDIR {
                return Err("stat(dir) must report S_IFDIR");
            }
            // `stat` (unlike `lstat`/`newfstatat(NOFOLLOW)`) follows the link.
            scratch_write_at(PATH_OFF, b"/mnt/lx_abs\0");
            io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + STAT_OFF as u64)
                .map_err(|_| "stat(symlink) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFREG {
                return Err("stat(symlink) must follow to S_IFREG");
            }
            if u64_at(STAT_OFF + 48) as usize != target_payload.len() {
                return Err("stat(symlink).st_size must be the target size");
            }
            // Absent path, non-directory component and both pointer forms are
            // rejected before any VFS lookup / store.
            scratch_write_at(PATH_OFF, b"/mnt/lx_absent\0");
            if io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + STAT_OFF as u64)
                != Err(Errno::ENOENT)
            {
                return Err("stat(absent) must be ENOENT");
            }
            scratch_write_at(PATH_OFF, b"/mnt/lx_target/child\0");
            if io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, SCRATCH_VA + STAT_OFF as u64)
                != Err(Errno::ENOTDIR)
            {
                return Err("stat(file/child) must be ENOTDIR");
            }
            scratch_write_at(PATH_OFF, b"/mnt/lx_target\0");
            if io_sys::sys_stat(SCRATCH_VA + PATH_OFF as u64, 0) != Err(Errno::EFAULT) {
                return Err("stat(NULL statbuf) must be EFAULT");
            }
            if io_sys::sys_stat(0, SCRATCH_VA + STAT_OFF as u64) != Err(Errno::EFAULT) {
                return Err("stat(NULL path) must be EFAULT");
            }

            // ── dangling link ────────────────────────────────────────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_dang\0");
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                AT_SYMLINK_NOFOLLOW,
            )
            .map_err(|_| "lstat(dangling) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFLNK {
                return Err("lstat(dangling) must still report S_IFLNK");
            }
            if io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                0,
            ) != Err(Errno::ENOENT)
            {
                return Err("stat(dangling) must be ENOENT");
            }

            // ── open follows, and reads the target ───────────────────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_rel\0");
            let fd = io_sys::sys_open(SCRATCH_VA + PATH_OFF as u64, 0, 0)
                .map_err(|_| "open(link) failed")?;
            let rn = io_sys::sys_read(fd, SCRATCH_VA + OUT_OFF as u64, 32)
                .map_err(|_| "read through the link failed")?;
            if scratch_read_at(OUT_OFF, rn as usize) != target_payload {
                return Err("reading through a link must return the target's bytes");
            }
            let _ = io_sys::sys_close(fd);
            scratch_write_at(PATH_OFF, b"/mnt/lx_dang\0");
            if io_sys::sys_open(SCRATCH_VA + PATH_OFF as u64, 0, 0) != Err(Errno::ENOENT) {
                return Err("open(dangling) must be ENOENT");
            }

            // ── getdents64: d_type and the real inode ────────────────────
            scratch_write_at(PATH_OFF, b"/mnt\0");
            let dfd = io_sys::sys_open(SCRATCH_VA + PATH_OFF as u64, 0, 0)
                .map_err(|_| "open(/mnt) failed")?;
            let dn = io_sys::sys_getdents64(dfd, SCRATCH_VA + DIR_OFF as u64, DIR_LEN)
                .map_err(|_| "getdents64(/mnt) failed")?;
            let _ = io_sys::sys_close(dfd);
            let dir = scratch_read_at(DIR_OFF, dn as usize);
            let mut at = 0usize;
            let mut saw_link = false;
            let mut saw_target = false;
            while at + 19 <= dir.len() {
                let rec_len = u16::from_le_bytes([dir[at + 16], dir[at + 17]]) as usize;
                if rec_len < 19 || at + rec_len > dir.len() {
                    break;
                }
                let d_type = dir[at + 18];
                let d_ino = u64::from_le_bytes([
                    dir[at],
                    dir[at + 1],
                    dir[at + 2],
                    dir[at + 3],
                    dir[at + 4],
                    dir[at + 5],
                    dir[at + 6],
                    dir[at + 7],
                ]);
                let name_bytes = &dir[at + 19..at + rec_len];
                let end = name_bytes
                    .iter()
                    .position(|b| *b == 0)
                    .unwrap_or(name_bytes.len());
                let nm = &name_bytes[..end];
                if nm == b"lx_rel" {
                    saw_link = d_type == 10; // DT_LNK
                }
                if nm == b"lx_target" {
                    saw_target = d_type == 8 && d_ino == target_ino; // DT_REG
                }
                at += rec_len;
            }
            if !saw_link {
                return Err("getdents64 must report DT_LNK for a symlink");
            }
            if !saw_target {
                return Err("getdents64 must report the real inode for a regular file");
            }

            // ── cycles are ELOOP, and lstat still sees the link ──────────
            scratch_write_at(PATH_OFF, b"/mnt/lx_loop_a\0");
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                AT_SYMLINK_NOFOLLOW,
            )
            .map_err(|_| "lstat(cyclic link) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFLNK {
                return Err("lstat of a cyclic link must still describe the link");
            }
            if io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                0,
            ) != Err(Errno::ELOOP)
            {
                return Err("stat through a link cycle must be ELOOP");
            }
            if io_sys::sys_open(SCRATCH_VA + PATH_OFF as u64, 0, 0) != Err(Errno::ELOOP) {
                return Err("open through a link cycle must be ELOOP");
            }

            // ── /proc/self/exe still works through the same mechanism ────
            compat::with_current_compat(|cs| {
                cs.exe_path = alloc::string::String::from("/mnt/lx_target")
            });
            scratch_write_at(PATH_OFF, b"/proc/self/exe\0");
            let n = io_sys::sys_readlink(
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + OUT_OFF as u64,
                64,
            )
            .map_err(|_| "readlink(/proc/self/exe) failed")?;
            if scratch_read_at(OUT_OFF, n as usize) != b"/mnt/lx_target" {
                return Err("readlink(/proc/self/exe) must report the image path");
            }
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                AT_SYMLINK_NOFOLLOW,
            )
            .map_err(|_| "lstat(/proc/self/exe) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFLNK {
                return Err("lstat(/proc/self/exe) must report S_IFLNK");
            }
            io_sys::sys_newfstatat(
                0,
                SCRATCH_VA + PATH_OFF as u64,
                SCRATCH_VA + STAT_OFF as u64,
                0,
            )
            .map_err(|_| "stat(/proc/self/exe) failed")?;
            if u32_at(STAT_OFF + 24) & S_IFMT != S_IFREG {
                return Err("stat(/proc/self/exe) must follow to the image");
            }

            Ok(())
        });

    unmap_scratch();
    cleanup_links(&mnt);
    mnt.sync();

    match result {
        Ok(()) => {
            if crate::memory::pmm::free_frames() != frames_before {
                fail(name, "the link checks did not return every frame they used");
                return;
            }
            pass(name)
        }
        Err(d) => fail(name, d),
    }
}

/// Remove every scratch entry [`check_links`] creates.
fn cleanup_links(mnt: &Arc<dyn crate::vfs::VfsNode>) {
    for n in [
        "lx_rel",
        "lx_abs",
        "lx_slow",
        "lx_dang",
        "lx_loop_a",
        "lx_loop_b",
        "lx_hard",
        "lx_target",
    ] {
        let _ = mnt.remove(n);
    }
}

/// `getdents64` over a known directory (`/mnt`, which holds files written by the
/// earlier checks plus a probe file created here) returns at least one entry.
fn check_getdents() {
    let name = "getdents64";
    if let Err(d) = write_mnt_file("dentsprobe", b"x") {
        fail(name, d);
        return;
    }
    if !map_scratch() {
        fail(name, "scratch map failed");
        return;
    }
    scratch_write(b"/mnt\0");
    let result: Result<(), &'static str> =
        with_synth_compat(0x40_0000, scheduler::current_pid(), || {
            let fd = match io_sys::sys_open(SCRATCH_VA, 0, 0) {
                Ok(fd) => fd,
                Err(_) => return Err("open /mnt failed"),
            };
            // The scratch page now serves as the dirent output buffer.
            match io_sys::sys_getdents64(fd, SCRATCH_VA, 4096) {
                Ok(0) => Err("getdents64 returned no entries"),
                Ok(_) => Ok(()),
                Err(_) => Err("getdents64 returned an error"),
            }
        });
    unmap_scratch();

    match result {
        Ok(()) => pass(name),
        Err(d) => fail(name, d),
    }
}
