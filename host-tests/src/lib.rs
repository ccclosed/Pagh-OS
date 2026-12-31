//! Host-side property-test harness for the `pagh` kernel.
//!
//! This crate hosts `proptest`-based property tests that run on the HOST (see the
//! crate-level `Cargo.toml` for why this lives outside the kernel workspace). The
//! kernel itself is `#![no_std]` and built for a bare-metal target, so its property
//! tests live here against pure logic extracted from the bug fixes.
//!
//! Later tasks fill this in:
//!   * Property 1/2 (DMA share/unshare + cross-page round trip)  — task 11.2/11.3
//!   * Property 3   (context-frame interchangeability)            — task 13.2
//!   * Property 4/5 (PMM reserved + alloc/free conservation)      — task 10.2/10.3
//!   * Property 6/7/8 (ext2 capacity sizing / round trip / reject)— task 14.3-14.5
//!   * Property 9   (/dev/serial byte fidelity)                   — task 9.2
//!
//! For now this module only proves the proptest harness is wired up and discovered
//! by `cargo test`.

// The `alloc` crate is available in the host `std` sysroot; declaring it here lets
// the `#[path]`-included kernel modules that are `core` + `alloc` (e.g. `stack`)
// resolve `alloc::vec::Vec` identically to the kernel's crate-root `extern crate alloc;`.
extern crate alloc;

/// Host shim for the kernel's serial-log macro. Some path-included kernel
/// modules (e.g. `pkg/deb.rs`) call `crate::warn!`; on the host the diagnostic
/// is discarded (tests assert on return values, not logs).
#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => {{ let _ = format_args!($($t)*); }};
}

// ---------------------------------------------------------------------------
// Shared kernel pure logic
// ---------------------------------------------------------------------------
//
// Pure, `core`-only kernel modules are included here directly via `#[path]` so the
// host property tests exercise the SAME source the kernel compiles (R11.6) — no
// copy to drift out of sync. Each later task wires in its module the same way.
#[path = "../../src/arch/x86_64/linux/errno.rs"]
pub mod errno;

#[path = "../../src/arch/x86_64/linux/record_lock.rs"]
pub mod record_lock;

#[path = "../../src/arch/x86_64/linux/stat.rs"]
pub mod stat;

#[path = "../../src/arch/x86_64/linux/validate.rs"]
pub mod validate;

// `io` references the errno model via `super::errno`. Declared here as a crate-root
// sibling of `errno` so that relative path resolves identically to the kernel's
// `crate::arch::x86_64::linux::{errno, io}` siblings (task 2.1; tests in P5/P6).
#[path = "../../src/arch/x86_64/linux/io.rs"]
pub mod io;

#[path = "../../src/arch/x86_64/linux/abi.rs"]
pub mod abi;

// Маршрут «задача → консольная сессия» и арифметика offscreen-поверхности:
// чистые (`core`-only) половины второй shell-сессии терминального окна. Ядро
// компилирует ровно эти файлы, host-тесты исполняют их же.
#[path = "../../src/drivers/session_route.rs"]
pub mod session_route;

#[path = "../../src/drivers/fb_surface.rs"]
pub mod fb_surface;

#[path = "../../src/drivers/cursor.rs"]
pub mod cursor;

// ABI пиксельной поверхности `/dev/vtfb1` (24-байтный `VTFBIOGET_INFO` и план
// `read(2)`-снимка): кодирование/декодирование и раскладка «заголовок + пиксели».
#[path = "../../src/drivers/vtfb_abi.rs"]
pub mod vtfb_abi;

// ABI указателя терминальной сессии `/dev/vtmouse{N}`: 16-байтная запись
// (x/y/кнопки/колесо) и сборщик потока, переживающий разрыв `write(2)`. Ядро
// компилирует ровно этот файл; host-свойство P68 проверяет round trip, маску
// кнопок, кламп координат и склейку произвольно нарезанного потока.
#[path = "../../src/drivers/vt_mouse_abi.rs"]
pub mod vt_mouse_abi;
#[path = "../../src/drivers/vt_mouse_report.rs"]
pub mod vt_mouse_report;

// Плоский ABI гибридного IPC (этап S1): `#[repr(C)]`-раскладка SQE/CQE и
// Map/Dma/Irq-запросов, константы опкодов/флагов и чистая валидация. Ядро
// компилирует ровно этот файл (`src/ipc/abi.rs`); host-свойство P69 проверяет
// round trip, размеры/выравнивание и отказ на неизвестном/произвольном входе.
// Никаких сисколлов и `unsafe` здесь нет — это граница шага 1.
#[path = "../../src/ipc/abi.rs"]
pub mod ipc_abi;

// План захвата пользовательского диапазона для `capture_user` (этап S4):
// арифметика страниц/головы/хвоста и матрица прав листа. `core`-only, ядро
// компилирует ровно этот файл (`src/ipc/pin.rs`); host-свойство P72.
#[path = "../../src/ipc/pin.rs"]
pub mod ipc_pin;

// First-fit аллокатор IPC-окна сервера (`src/ipc/window.rs`, этап S4):
// `core`+`alloc`, общий с ядром; host-свойство P73 сверяет его с постраничной
// моделью.
#[path = "../../src/ipc/window.rs"]
pub mod ipc_window;

// Учёт пиннинга кадров (`src/memory/pin_table.rs`, этап S4): отложенное
// освобождение кадра, пока на него есть пинн. Host-свойство P74.
#[path = "../../src/memory/pin_table.rs"]
pub mod pin_table;

// Ancillary data (`cmsg`) AF_UNIX SCM_RIGHTS: разметка msghdr/cmsghdr,
// разбор control-буфера отправки и план доставки fd на приёме. Модуль
// `core`+`alloc`-only, поэтому host-свойства исполняют ровно тот исходник,
// который компилирует ядро (`src/arch/x86_64/linux/cmsg.rs`).
#[path = "../../src/arch/x86_64/linux/cmsg.rs"]
pub mod cmsg;

// Process credentials + POSIX permission/setuid decisions (security model).
// `core`-only and self-contained, so the same source the kernel compiles is
// exercised by property P56 and its inline unit tests.
#[path = "../../src/arch/x86_64/linux/cred.rs"]
pub mod cred;

// `/etc/shadow` parser + `$6$` SHA-512-crypt (non-root A4): the same source the
// kernel compiles, checked against independent `openssl passwd -6` vectors.
#[path = "../../src/shell/shadow.rs"]
pub mod shadow;

// Shell identity database: pure `/etc/passwd` + `/etc/group` parsing used by
// `id`/`groups`/`su` (phase 1 "groups separate from root"). `core`+`alloc`
// only, so property P58 exercises the exact source the kernel compiles.
#[path = "../../src/shell/identity_db.rs"]
pub mod identity_db;

// `lxpath` — чистый поиск программы по PATH для `lxrun <program>` и
// shell-fallback'а голого имени: каталоги PATH (env поверх default), кандидаты
// `dir/name` и список для диагностики. `core`+`alloc`-only, без VFS/консоли,
// поэтому host-свойство `lxpath_paths` исполняет ровно тот исходник, который
// компилирует ядро; проба VFS живёт в `shell/commands.rs`.
#[path = "../../src/shell/lxpath.rs"]
pub mod lxpath;
#[path = "../../src/shell/pipeline.rs"]
pub mod pipeline;

// `getopt` — чистый POSIX/GNU-парсер опций: группировка `-la`, `--`, длинные
// опции, опция с аргументом (`-n5`/`-n 5`), честная ошибка на неизвестную
// опцию. `core`+`alloc`-only; host-свойство `getopt_args` проверяет правила на
// случайных кластерах/операндах.
#[path = "../../src/shell/getopt.rs"]
pub mod getopt;

#[path = "../../src/arch/x86_64/linux/rand_clock.rs"]
pub mod rand_clock;

// Блокирующее чтение сокета: чистое решение «продолжать ждать / EOF / EBADF»,
// которое ядро принимает на каждой уступке CPU (`src/arch/x86_64/linux/
// sock_wait.rs`). `core`-only, поэтому host-свойство `p59` исполняет ровно тот
// исходник, который компилирует ядро.
#[path = "../../src/arch/x86_64/linux/sock_wait.rs"]
pub mod sock_wait;

// `shutdown(2)` (nr 48): чистая политика полузакрытия — порядок отказов
// (`EBADF`/`ENOTSOCK`/`EINVAL`/`ENOTCONN`) и что значит каждый флаг
// направления для read/write/poll. `core`-only, поэтому host-свойство `p59`
// исполняет ровно тот исходник, который компилирует ядро.
#[path = "../../src/arch/x86_64/linux/sock_shutdown.rs"]
pub mod sock_shutdown;

// `stack` is `core` + `alloc` only (uses `alloc::vec::Vec`). The host crate links
// `std`, which provides the `alloc` crate via the `extern crate alloc;` below, so
// the exact same kernel source compiles and runs under proptest (task 5.4; P17–P19).
#[path = "../../src/task/stack.rs"]
pub mod stack;

// Pure ELF classifier + static-PIE bias selection (task 5.1). Lives in
// `src/vfs/elf_classify.rs` precisely so it carries no kernel/paging deps and is
// host-testable (R11.6). Tests in P15/P16 (tasks 5.2/5.3).
#[path = "../../src/vfs/elf_classify.rs"]
pub mod elf_classify;

// `http` is `core` + `alloc` only (pure GET building + response-head parsing);
// included so P20/P21 exercise the same source the kernel compiles (task 7.1).
#[path = "../../src/net/http.rs"]
pub mod http;

// `wire` is the own-stack pure wire-format layer (address types, internet
// checksum, Ethernet/ARP/IPv4/ICMP/UDP/TCP header build+parse). `core` + `alloc`
// only and self-contained; its inline `#[cfg(test)]` unit tests run here under
// `cargo test`, exercising the exact source the kernel compiles.
#[path = "../../src/net/wire.rs"]
pub mod wire;

// `dns` is `core` + `alloc` only (pure DNS query building + A-record response
// parsing, speaking plain byte slices / `[u8; 4]` — no smoltcp types); included
// so the DNS parser properties exercise the same source the kernel compiles
// (R11.6). The effectful `resolve` socket pump stays in `net/mod.rs`.
#[path = "../../src/net/dns.rs"]
pub mod dns;

// `deb` is `core` + `alloc` only (pure `ar` enumeration + `.deb` member location
// + compression classification); included so P23 exercises the same source the
// kernel compiles (task 8.1). It is self-contained — no sibling `pkg` deps — so
// the standalone `#[path]` include resolves with no extra wiring.
#[path = "../../src/pkg/deb.rs"]
pub mod deb;

// `tar` is the pure ustar reader/writer (component 9). Like `deb` it is `core` +
// `alloc` only and self-contained (no sibling `pkg` deps), so the standalone
// `#[path]` include resolves with no extra wiring (task 8.5; tests in P24/P25).
#[path = "../../src/pkg/tar.rs"]
pub mod tar;

// `ppkg_progress` is the pure `ppkg install` progress model/renderer (bar
// geometry, unknown-total `<=>` animation, percent/speed/size/ETA widgets, the
// 10 FPS gate, ANSI/carriage-return/plain emitters). It is `core` + `alloc` only,
// so the host tests pin the exact strings the console driver writes.
#[path = "../../src/shell/ppkg_progress.rs"]
pub mod ppkg_progress;

// `install` is the pure install-path normalization + install model (component 10).
// It references `TarEntry`/`TarType` via `super::tar`, which here resolves to the
// crate-root `tar` module declared just above (in the kernel it resolves to
// `crate::pkg::tar`, the sibling of `crate::pkg::install`) — one source compiles in
// both crates with no shim (task 8.8; test in P26, task 8.9).
#[path = "../../src/pkg/install.rs"]
pub mod install;

// `apt_index` is the pure `Packages` index parser + lookup index (the read side
// of `apt install`). `core` + `alloc` only and self-contained (no sibling deps),
// so the standalone `#[path]` include resolves with no extra wiring (P30).
#[path = "../../src/pkg/apt_index.rs"]
pub mod apt_index;

// `apt_resolve` is the pure dependency resolver. It references the index types
// via `super::apt_index`, which here resolves to the crate-root `apt_index`
// declared just above (in the kernel it resolves to `crate::pkg::apt_index`, the
// sibling of `crate::pkg::apt_resolve`) — one source compiles in both crates with
// no shim, exactly as `install` uses `super::tar` (P30).
#[path = "../../src/pkg/apt_resolve.rs"]
pub mod apt_resolve;

// `mirror` is the pure `apt setmirror` host-argument parser (URL-scheme prefix
// handling). `core`-only and self-contained, so the standalone `#[path]` include
// resolves with no extra wiring. Its inline `#[cfg(test)]` unit tests run here
// under `cargo test` (HTTPS/TLS feature) and exercise the same source the kernel
// compiles (R11.6).
#[path = "../../src/pkg/mirror.rs"]
pub mod mirror;

// `diag` uses `alloc::collections::BTreeSet`; the `extern crate alloc;` declared
// at the top of this crate brings the sysroot allocator into scope for it.
#[path = "../../src/arch/x86_64/linux/diag.rs"]
pub mod diag;

// `mem` references the errno model via `super::errno` and `USER_ADDR_MAX` via
// `super::validate`. Declared here as a crate-root sibling of both so those relative
// paths resolve identically to the kernel's `crate::arch::x86_64::linux::{errno,
// validate, mem}` siblings (task 3.1; tests in P11/P12/P13/P14).
#[path = "../../src/arch/x86_64/linux/mem.rs"]
pub mod mem;

// `cow` is the pure COW frame-ownership accounting behind fork copy-on-write
// (round-2 audit F-r2-arch-1): one reference per address space that maps a
// shared leaf, and the frame returns to the PMM only when the LAST reference is
// released. `core` + `alloc` only and self-contained, so the same source the
// kernel's `memory::pmm` wraps is property-tested here (property
// `cow_ownership`).
#[path = "../../src/memory/cow.rs"]
pub mod cow;

// `pat` is the pure PAT/write-combining policy behind `/dev/fb0` (desktop-render
// §2 A1/A2): the `IA32_PAT` entry-4 encoding, CPUID PAT detection, the fb0 PTE
// flag composition (PAT entry 4, no NO_CACHE/WRITE_THROUGH) and the exact
// uncached fallback. `core`-only, so the same source the kernel compiles is
// property-tested here (`pat_wc_flags`) and unit-tested inline.
#[path = "../../src/memory/pat.rs"]
pub mod pat;

// `pte_walk` is the pure half of the x86_64 page-table walk (hybrid IPC S2):
// leaf level for a 4 KiB/2 MiB/1 GiB entry, page base/offset masks, and the
// `AND` across the path. The unsafe HHDM dereference stays in
// `memory/vmm.rs::page_flags_in`; this side is property-tested as P70.
#[path = "../../src/memory/pte_walk.rs"]
pub mod pte_walk;

#[path = "../../src/memory/frame_bitmap.rs"]
pub mod frame_bitmap;

// `dirent` is the pure `getdents64` record packer (Feature: linux-binary-compat).
// `core` + `alloc` only and self-contained, so the standalone `#[path]` include
// resolves with no extra wiring (P32).
#[path = "../../src/arch/x86_64/linux/dirent.rs"]
pub mod dirent;

// `timeconv` is the pure time math (BCD decode, civil-date->unix-seconds, timeval
// encoding) backing the wall-clock syscalls and the CMOS RTC reader. `core`-only
// and self-contained, so the standalone `#[path]` include resolves with no extra
// wiring (P32).
#[path = "../../src/arch/x86_64/linux/timeconv.rs"]
pub mod timeconv;

// `fd_alloc` is the pure, dependency-free file-descriptor bookkeeping (lowest free
// index >= 3 + EBADF semantics) extracted from the per-process fd table (task 11.1).
// The kernel-facing `task::fd::FdTable` embeds `Arc<dyn VfsNode>`, which cannot be
// compiled on the host, so only this `core` + `alloc` seam is shared here for
// Property 7 (R11.6; test in P7, task 12.0).
#[path = "../../src/task/fd_alloc.rs"]
pub mod fd_alloc;

// `signal_frame` is the pure x86_64 Linux signal ABI (signal numbers, sigset
// algebra, default-action classification, `rt_sigframe` encode/decode) backing
// the Phase-1 signal delivery. `core`-only and self-contained, so the
// standalone `#[path]` include resolves with no extra wiring (P42).
#[path = "../../src/arch/x86_64/linux/signal_frame.rs"]
pub mod signal_frame;

// `kill` is the pure `kill(2)` argument/target/errno model (issue #12): 32-bit
// argument decoding, the `pid > 0 / 0 / -1 / -pgid / INT_MIN` classification,
// the single-uid permission policy, and the one-thread-per-group pick. It uses
// only `super::errno` — declared here as a crate-root sibling, exactly like
// `io` — so the standalone `#[path]` include resolves with no extra wiring
// (property `kill_target`).
#[path = "../../src/arch/x86_64/linux/kill.rs"]
pub mod kill;

// `tty` is the pure controlling-terminal job-control model (foreground process
// group, `TOSTOP`, `tcgetpgrp`/`tcsetpgrp` argument rules). It uses
// `super::errno` and `super::signal_frame` only — both declared here as
// crate-root siblings, exactly like the kernel's `crate::arch::x86_64::linux::*`
// siblings — so the standalone `#[path]` include resolves with no extra wiring
// (property file `tty_job`).
#[path = "../../src/arch/x86_64/linux/tty.rs"]
pub mod tty;

// `net_if_abi` — чистый ABI `SIOCGIF*`: 40-байтный `ifreq` (name 16 @0,
// union @16), `sockaddr_in`/`sockaddr` для адреса/маски/MAC и номера запросов
// из Linux UAPI. `core`-only, без `super::`-зависимостей, поэтому host-свойство
// `net_if_abi` кодирует/декодирует ровно тот источник, что компилирует ядро.
#[path = "../../src/arch/x86_64/linux/net_if_abi.rs"]
pub mod net_if_abi;

// `regs` is the pure 15-GPR syscall frame contract (`repr(C)`, `rax` at offset
// 112) — `core`-only and self-contained, included here so the tick-path frame
// mirror below can be asserted against the REAL struct rather than a copy.
#[path = "../../src/arch/x86_64/linux/regs.rs"]
pub mod regs;

// `trap_frame` is the pure mirror of the frame `irq32_stub` leaves on the kernel
// stack plus the timer-tick delivery plan (issue #12, task t9): the adapter that
// makes it impossible to confuse the IRQ frame's `rax` (+120) with the syscall
// frame's user-RSP slot. Its `const` assertions pin the offsets `src/test.rs`
// asserts byte-for-byte in-QEMU (property `irq_frame`).
#[path = "../../src/arch/x86_64/linux/trap_frame.rs"]
pub mod trap_frame;

// `compat_guard` — владелец и глубина входа в `COMPAT_STATES` (fix/pf-guard-reentry):
// тик, вытеснивший задачу между `enter` и `lock()`, раньше оставлял глобальную
// глубину >0, обработчик #PF отказывал в законной ленивой странице постороннего
// процесса, а kill-путь сбрасывал счётчик и приводил к underflow. Модуль
// `core`-only (атомики), поэтому host-свойство `pf_guard_reentry` исполняет ровно
// тот исходник, который компилирует ядро, и проверяет межзадачные чередования,
// которые в QEMU ловятся только вероятностно.
#[path = "../../src/arch/x86_64/linux/compat_guard.rs"]
pub mod compat_guard;

// `x509` is the pure minimal DER (ASN.1) reader + X.509 time decoding that the
// TLS server-certificate verifier (issue #14) is built on. `core`-only and
// self-contained — its calendar math deliberately duplicates
// `timeconv::days_from_civil` to stay subtree-local — so the standalone
// `#[path]` include resolves with no extra wiring; P43 cross-checks the two.
#[path = "../../src/net/x509.rs"]
pub mod x509;

// `hostname` is the pure RFC 6125 hostname/SAN matcher (dNSName wildcard
// rules, IP-literal classification) for the TLS verifier (issue #14).
// `core` + `alloc`, self-contained; P45 exercises it against wildcard
// equivalence classes and fail-closed inputs.
#[path = "../../src/net/hostname.rs"]
pub mod hostname;

// `tls_verify` is the certificate-signature scheme dispatcher (issue #14):
// RSASSA-PKCS1-v1_5 (SHA-256/384/512), ECDSA P-256/P-384 and Ed25519
// verification against the issuer SPKI key. Pure `core` + `alloc`; P46
// generates real keypairs on the host (deterministic RNG) and drives
// sign→verify round-trips plus tamper/mismatch fail-closed cases.
#[path = "../../src/net/tls_verify.rs"]
pub mod tls_verify;

// `tls_chain` is the trust-anchor + path-building layer (issue #14): it links
// a server's certificate chain to a configured anchor by byte-equal
// issuer/subject names, checks every signature, `cA=TRUE` on issuers and the
// validity windows against a caller-provided clock, with a hard clock floor
// (an unset RTC fails closed). Pure `core` + `alloc`; P47 builds synthetic
// ECDSA chains on the host and drives accept + every fail-closed class.
#[path = "../../src/net/tls_chain.rs"]
pub mod tls_chain;

// `ca_bundle` is the GENERATED trust-anchor table (tools/gen_ca_bundle.py):
// label + raw DER per committed root CA. Pure `core`, no deps — the host
// tests include the exact same source the kernel compiles and (P48) prove
// every anchor is a well-formed self-signed CA whose self-signature
// verifies through the kernel's own parser + signature dispatcher.
#[path = "../../src/net/ca_bundle.rs"]
pub mod ca_bundle;

// `tls_auth` is the one-shot server-authentication decision layer (issue #14):
// chain validation + RFC 6125 hostname authorization over SAN entries + leaf
// key export for the TLS 1.3 `CertificateVerify` step, plus the exact
// RFC 8446 §4.4.3 message builder. Pure `core` + `alloc`; P49 drives it with
// synthetic chains and real signatures generated on the host.
#[path = "../../src/net/tls_auth.rs"]
pub mod tls_auth;

// `netstats` — счётчики канала (`/proc/net/dev`, `SIOCGIF*`): байты и пакеты
// RX/TX. `core`-only (атомики) и самодостаточный, поэтому host-свойство
// `net_counters` исполняет ровно тот исходник, что компилирует ядро, и
// проверяет и арифметику, и межпоточный инкремент (в QEMU это ловится только
// вероятностно).
#[path = "../../src/net/netstats.rs"]
pub mod netstats;

// `seed` is the pure `AT_RANDOM` fallback mixer (issue #16): a SHA-256
// transcript over independent boot-time sources plus a counter-based derivation.
// `core` + `sha2` only (no I/O, no globals), so P51 exercises the exact source
// the kernel compiles — and can prove that the properties bite by running the
// same checks against the REMOVED xorshift and against degenerate mixers.
#[path = "../../src/security/seed.rs"]
pub mod seed;
// `link_walk` is the pure symbolic-link path resolver (issue #18): the component
// walk, `..` handling, relative/absolute link targets and the `SYMLOOP_MAX`
// budget the kernel's `vfs::lookup_path_walk` adapter drives. `core`+`alloc` only
// and self-contained, so the standalone `#[path]` include resolves with no extra
// wiring (properties in `link_walk_paths`).
#[path = "../../src/vfs/link_walk.rs"]
pub mod link_walk;

// `format_policy` decides whether boot may format a block device (issue #33).
// Pure `core`, no I/O by design: `boot::init_fs` probes the device and feeds the
// bytes in, so P50 asserts the decision itself against real GPT/MBR/ext2 boot
// areas — the code path that erased a partitioned disk on real hardware, and one
// that no CI job could reach, because no CI job ever boots the kernel.
#[path = "../../src/fs/format_policy.rs"]
pub mod format_policy;

// `mount_choice` is the recorded boot-time mount choice — the marker that makes
// the disk menu a once-per-machine question instead of an every-boot 20 s
// ritual (or, as the `has_pagh_volume` skip did, a question nobody ever saw).
// Pure `core`, no I/O: `boot::init_fs` reads and writes one raw sector through
// `BlockDevice`, so the property is that any damaged, foreign or random sector
// reads as "no choice" — the failure mode being a silently skipped menu, which
// decides a mount on the operator's behalf.
#[path = "../../src/fs/mount_choice.rs"]
pub mod mount_choice;

// `nvme_prp` is the NVMe driver's pure transfer arithmetic: PRP1/PRP2 and the
// PRP-list page contents (NVMe Base Spec §3.3.3), LBA-aligned command chunking,
// and the polled SQ/CQ ring state. `core`-only and self-contained, so the host
// property tests exercise the exact source the kernel compiles (property
// `nvme_io`, no numeric `pNN` name to avoid racing the other issue streams).
#[path = "../../src/drivers/nvme_prp.rs"]
pub mod nvme_prp;

#[path = "../../src/drivers/pci/bar.rs"]
pub mod pci_bar;

// Console scrollback: the ring of rows the framebuffer console has scrolled off,
// plus the view-offset rules that map a screen row back to a history row. Pure
// (no pixel, no lock), so the host tests drive the exact source the kernel
// compiles; unit tests live in the module next to the rules they pin.
#[path = "../../src/drivers/scrollback.rs"]
pub mod scrollback;

// Текстовая сетка консоли (qbug2): сколько клеток 8×18 помещается на экране.
// Геометрия выводится из реального разрешения framebuffer'а, а не из прежней
// константы 100×37, из-за которой на 2560×1440 mouse-выделение консоли доходило
// только до 46% высоты («до середины»). `core`-only, без состояния — host-cвойства
// гоняют ровно тот исходник, который компилирует ядро.
#[path = "../../src/drivers/console_layout.rs"]
pub mod console_layout;

// Смешивание акцента выделения с фоном клетки: выделение kernel-консоли меняет
// только фон (глиф сохраняет свой цвет), поэтому логотип fastfetch и ANSI-полоса
// палитры переживают протяжку. `core`-only; unit-тесты модуля сверяют
// рукописные векторы, свойство P75 доказывает законы (канал между base и accent,
// монотонность, «различимые фоны остаются различимыми»).
#[path = "../../src/drivers/cell_wash.rs"]
pub mod cell_wash;

// Геометрия выделения kernel-консоли: протяжка «сверху донизу» — это Area
// (все строки целиком), протяжка внутри нескольких строк остаётся символьной.
// `core`-only, поэтому P75 исполняет ровно тот исходник, который компилирует
// ядро.
#[path = "../../src/shell/selection_math.rs"]
pub mod selection_math;

// `ext2::symlink` is the pure symlink-layout + hard-link accounting core of the
// ext2 writer (issue #18, contract `docs/EXT2-LINKS.md` §2/§3): which targets stay
// inline in the inode's `i_block` (≤ 59 bytes) and which need a data block, how
// an inline image is reshaped into `i_block`'s words and back, and what `unlink`
// must do with an inode that has N names pointing at it. `core`-only and
// self-contained, so the standalone `#[path]` include resolves with no extra
// wiring (properties in `ext2_links`).
#[path = "../../src/fs/ext2/symlink.rs"]
pub mod ext2_symlink;

// `ext2::bounds` is the pure validation of attacker-controlled ext2 size
// fields (VFS security batch: F-x86v-1/F-x86v-5): the symlink target-shape
// classifier and the directory block-count bound. `core`-only and
// self-contained, so the host tests drive the same rules the kernel runs
// (properties in `ext2_bounds`, plus the shape properties in `ext2_links`).
#[path = "../../src/fs/ext2/bounds.rs"]
pub mod ext2_bounds;

#[cfg(test)]
#[path = "../../src/fs/ext2/runs.rs"]
mod ext2_runs;

// Round-3 F-r3-lead-1: pure address-space (CR3) reference accounting for the
// execve/exit teardown decision. `core`-only and self-contained, so the host
// tests drive the exact policy the kernel's `scheduler` applies over its three
// live-task registries.
#[path = "../../src/task/as_refs.rs"]
pub mod as_refs;

// Гибридный IPC, этап S3: чистая политика адресного пространства
// `Compat_Process` (`src/task/space.rs`) — публикация физического PML4 и
// переходы launch/fork/clone/exec. `core`-only и самодостаточна, поэтому
// host-свойство P71 исполняет точный исходник, который компилирует ядро.
#[path = "../../src/task/space.rs"]
pub mod space;

// Политика boot/report USB HID и разбор configuration descriptor. Оба модуля
// только `core`+`alloc` и самодостаточны, поэтому host-тесты исполняют точный
// исходник ядра: размер буфера из `wMaxPacketSize` (4-байтный буфер против
// 7-байтного отчёта), boot/report-раскладки мыши и обход дескриптора
// композитного устройства, привязывающий каждый boot-интерфейс клавиатуры/мыши.
#[path = "../../src/drivers/usb_desc.rs"]
pub mod usb_desc;

#[path = "../../src/drivers/usb_hid_report.rs"]
pub mod usb_hid_report;

// Desktop-вариант B: ABI `fbdev` (`fb_var/fix_screeninfo`) и evdev
// (`input_event` + set-1 → Linux keycodes). Оба модуля только `core`, поэтому
// host-тесты проверяют разметку байтов и декодер ровно того исходника, который
// компилирует ядро; смещения/размеры сверены с `linux/fb.h`/`linux/input.h`.
#[path = "../../src/drivers/fb_abi.rs"]
pub mod fb_abi;

#[path = "../../src/drivers/input_event.rs"]
pub mod input_event;

// Кольцо сырого ввода `inputd` (`src/drivers/input_ring.rs`): FIFO фиксированной
// ёмкости с политикой «переполнение отвергает НОВЫЙ элемент». `core`-only и без
// зависимостей, поэтому свойство `p66` исполняет ровно тот исходник, который
// компилирует ядро, и модель (VecDeque) доказывает отсутствие потерь/дублей и
// сохранение порядка на любых последовательностях push/pop.
#[path = "../../src/drivers/input_ring.rs"]
pub mod input_ring;

// Shared VT surface ABI (`/dev/vtconsole0`) и перевод VT-байтов в PS/2
// scancodes (`/dev/vtinput`). Оба модуля `core`-only: host-тесты проверяют
// байтовую раскладку/валидатор/seqlock и таблицу ввода без QEMU.
#[path = "../../src/drivers/vt_abi.rs"]
pub mod vt_abi;

#[path = "../../src/drivers/vt_utf8.rs"]
pub mod vt_utf8;

#[path = "../../src/drivers/unicode.rs"]
pub mod unicode;

#[path = "../../src/drivers/vt_keys.rs"]
pub mod vt_keys;

#[path = "../../src/drivers/vt_text.rs"]
pub mod vt_text;

// Протокол RNDIS: сообщения управления и data-конверты. Модуль `core`+`alloc`
// и самодостаточен, поэтому host-тесты разбирают точный исходник ядра и подают
// ему усечённые/лживые ответы устройства.
#[path = "../../src/drivers/usb_rndis_proto.rs"]
pub mod usb_rndis_proto;

// BOT (USB Bulk-Only Transport): CBW 31 B / CSW 13 B — кодирование, подпись,
// тег, остаток и три статуса. `core`-only; host-тесты исполняют тот же файл.
#[path = "../../src/drivers/usb_msc_proto.rs"]
pub mod usb_msc_proto;

// SCSI Phase 1: CDB-билдеры (6/10/16), INQUIRY/READ CAPACITY/REQUEST SENSE,
// sense-матрица и явный отказ 4K/>2TiB. `core`-only.
#[path = "../../src/drivers/usb_scsi.rs"]
pub mod usb_scsi;

// `/dev/uevent` ABI v2: 144-байтовая запись, смещения `mount`/`uuid`, все
// flags/error/fs_class и отказ v1. `core`-only.
#[path = "../../src/drivers/usb_uevent_abi.rs"]
pub mod usb_uevent_abi;

// Политика сброса корневого порта xHCI. Только `core`, самодостаточна: state
// machine порта для USB2 debounce/training, ожиданий PRC/PED+U0, стабильности и
// backoff, без PP power-cycle. Host-тесты симулируют порты (Polling сотни
// миллисекунд, потерянные PED, постоянный отказ), потому что QEMU включает порты
// мгновенно и этого не воспроизводит.
#[path = "../../src/drivers/xhci_hub.rs"]
pub mod xhci_hub;

// ── OpenPGP repository-metadata verification (issue #32) ─────────────────────
// The pure verifier the `apt` trust chain will use: packet/armor parsing,
// signature verification (RSA PKCS#1 v1.5, EdDSA, ECDSA), subkey binding,
// expiry/revocation/key-flag policy and the `Release.gpg` / `InRelease` entry
// points. `core` + `alloc` only, so the host tests exercise the same source the
// kernel compiles; P51–P53 drive it with GnuPG-produced fixtures and with the
// committed Debian archive keyring.
#[path = "../../src/pkg/openpgp_crypto.rs"]
pub mod openpgp_crypto;

#[path = "../../src/pkg/openpgp_packet.rs"]
pub mod openpgp_packet;

#[path = "../../src/pkg/openpgp.rs"]
pub mod openpgp;

// The GENERATED trust store (tools/gen_debian_keyring.py): the pinned Debian
// archive keys as exact keyring byte ranges plus their fingerprints, algorithm,
// size and validity window. P53 re-derives every pinned value from those bytes
// and verifies the keys' real GnuPG self-signatures and subkey bindings.
#[path = "../../src/pkg/openpgp_keys.rs"]
pub mod openpgp_keys;

// The GENERATED E2E test anchor (tools/gen_openpgp_testkey.py): the deterministic
// test signing key plus the three pinned Debian keys. Compiled into the kernel only
// under `lx_selftest`/`lx_bigindex`; included here so P53 can prove the anchor is a
// well-formed, self-certified key that the verifier accepts — i.e. that the fixture
// signer and the kernel verifier agree before any QEMU run.
#[path = "../../src/pkg/openpgp_test_keys.rs"]
pub mod openpgp_test_keys;

// The pure `Release`/`InRelease` body parser (issue #32): the `SHA256:` section
// that binds the `Packages` body to the signed metadata, plus the fields the apt
// trust-chain policy checks (`Suite`/`Codename`/`Date`/`Valid-Until`). P54 pins
// that only the `SHA256:` section yields an entry and that an unreadable date is
// reported as malformed (the caller refuses) rather than as absent.
#[path = "../../src/pkg/release_file.rs"]
pub mod release_file;

// `procfs_format` is the pure text rendering + path/inode table behind the
// synthetic `/proc` (issue #11, contract `docs/procfs.md`). `core` + `alloc` only
// and self-contained, so the standalone `#[path]` include resolves with no extra
// wiring; its properties live in the `procfs_*` files under `properties/`.
#[path = "../../src/vfs/procfs_format.rs"]
pub mod procfs_format;

// `os_identity` — канонические строки идентичности (`Pagh-OS` / `pagh`) и
// форматтеры `/etc/os-release`, `/etc/pagh-release`, `/etc/motd`. `core`+`alloc`
// only, поэтому host-свойство `os_identity` исполняет ровно тот исходник,
// который компилирует ядро; `uname(2)` берёт UTS-константы отсюда же.
#[path = "../../src/os_identity.rs"]
pub mod os_identity;

// `task_stat` is the tick/event accounting behind `/proc/stat` (issue #11,
// slice 2): the pure user/system/idle classification plus the monotonic
// `AtomicU64` counters and the seqlock snapshot. `core`-only and self-contained,
// so the host includes the exact source the kernel compiles and property-tests
// `classify_tick` (the counters themselves are only meaningful in-QEMU).
#[path = "../../src/task/stat.rs"]
pub mod task_stat;

// ---------------------------------------------------------------------------
// Property-test modules (P1..P28)
// ---------------------------------------------------------------------------
//
// Pre-created as placeholders so each later test task only edits its own file.
// They are `#[cfg(test)]` so they compile only under `cargo test`.
#[cfg(test)]
mod properties {
    mod frame_bitmap;
    mod packages_doc;
    // Shared deterministic test RNG (XorShift-based, rand_core-compatible)
    // extracted from P46; every later TLS property seeds its key generation
    // from this one implementation.
    mod det_rng;
    // Shared DER chain-building helpers moved out of P47 (same reuse policy):
    // P47+ build synthetic certificates through this one implementation.
    mod chain_der;
    mod madvise;
    mod record_locks;
    // close_range: включительные границы, UINT_MAX и Linux-флаги.
    mod close_range;
    mod p01;
    mod p02;
    mod p03;
    mod p04;
    mod p05;
    mod p06;
    mod p07;
    mod p08;
    mod p09;
    mod p10;
    mod p11;
    mod p12;
    mod p13;
    mod p14;
    mod p15;
    mod p16;
    mod p17;
    mod p18;
    mod p19;
    mod p20;
    mod p21;
    mod p22;
    mod p23;
    mod p24;
    mod p25;
    mod p26;
    mod p27;
    mod p28;
    mod p29;
    // Authoritative xz/zstd fixtures consumed by p29 (generated by gen_fixtures.py).
    mod p29_fixtures;
    mod p30;
    mod p31;
    mod p32;
    mod p33;
    mod p34;
    mod p35;
    mod p36;
    mod p37;
    mod p38;
    mod p39;
    mod p40;
    mod p41;
    mod p42;
    mod p43;
    mod p44;
    mod p45;
    mod p46;
    mod p47;
    mod p48;
    mod p49;
    // Канальные счётчики (`src/net/netstats.rs`): нулевой старт, точная
    // арифметика байтов/пакетов, нулевая длина не считается, монотонность,
    // отсутствие потерь при параллельном инкременте из нескольких потоков.
    mod net_counters;
    // `/proc/net/dev` (этап K1, контракт `docs/procfs.md` §15): две шапки
    // дословно как в Linux, строка `%6s:` + 16 колонок в фиксированном порядке,
    // нули в не ведущихся колонках, u64 без обрезки.
    mod net_dev;
    // `ifreq`/`sockaddr` ABI для `SIOCGIF*` (этап K2): точные константы Linux
    // UAPI, раскладка/смещения, round-trip имени и `sockaddr_in`/`sockaddr`,
    // байтовый порядок порта и адреса.
    mod net_if_abi;
    // procfs (issue #11, contract `docs/procfs.md` §7): meminfo columns + the
    // libuv `strstr`/`sscanf` substrings; cpuinfo block/`\t: ` separators and the
    // truthfulness of the `flags` line against the CPUID bits; uptime arithmetic
    // and the `status` key set/formats; the NUL-joined `cmdline` byte fidelity;
    // and the `maps` line/ordering plus the path-inode table and chroot
    // predicate; slice 3 (`procfs_misc`) pins `/proc/version`, `/proc/filesystems`,
    // `/proc/loadavg` and the `/proc/sys/kernel/*` constants. Named rather than
    // numbered because the numeric namespace is shared with the other issue
    // streams.
    mod procfs_cmdline;
    mod procfs_cpuinfo;
    mod procfs_fdinfo_limits;
    mod procfs_maps;
    mod procfs_meminfo;
    mod procfs_misc;
    mod procfs_pid;
    mod procfs_stat;
    mod procfs_status;
    mod procfs_task;

    // Идентичность ОС (`docs/os-identity.md`): `/etc/os-release` называет
    // систему `Pagh-OS`/`pagh` и несёт реальную версию; `uname(2)` остаётся
    // Linux-совместимым UTS-идентификатором, и свойство это фиксирует.
    mod os_identity;

    // Boot-time device safety (issue #33): only a genuinely blank device is
    // formatted; GPT/MBR/foreign/ext2-like layouts are refused.
    mod p50;

    // AT_RANDOM fallback mixer (issue #16): avalanche/secret-separation/attack
    // properties, with the removed xorshift and degenerate mixers as negative
    // controls. DESCRIPTIVE file name on purpose: a numeric `p51.rs` collided
    // with an unrelated property file added in another branch (OpenPGP), and a
    // merge that resolves it the wrong way drops properties silently. The test
    // FUNCTIONS keep their `p51_*` names — numbers inside a file are harmless.
    mod at_random;
    // ext2 symbolic links + hard links (issue #18, contract `docs/EXT2-LINKS.md`
    // §2/§3/§8): the fast/slow layout boundary and inline image round-trip, the
    // `i_block` word reshape, and the link-count accounting that `unlink` and
    // `link` must obey (a name is only freed at the last link).
    mod ext2_links;
    // Crafted ext2 size fields (VFS security batch, F-x86v-1/F-x86v-5): a
    // symlink target shape and a huge directory `i_size` are bounded *before*
    // any allocation or block loop; the tests include the audit's exact crafted
    // inode values as regression cases.
    mod ext2_bounds;
    // Round-3 F-r3-vfs-2: superblock group/inode counts. A bitmap block
    // describes 32768 entries, so a crafted `s_inodes_count =
    // s_inodes_per_group = 0xFFFFFFFF` is refused before the mount-time
    // scan, and the scan span is clamped to one bitmap even if it were not.
    mod ext2_group_counts;
    // Round-3 F-r3-lead-1: address-space (CR3) reference accounting for the
    // execve/exit teardown — every live-task registry (ready, SIGSTOP-parked,
    // pending reap) must block freeing a PML4 another task still runs on.
    mod as_refs;
    // Политика подъёма порта xHCI: шторм reset был ошибкой таймингов, а
    // потерянное включение — ошибкой записи PORTSC (PED — write-1-to-disable).
    // Свойства закрепляют neutral-маску, последовательность
    // hub_port_debounce/hub_port_wait_reset, 200-мс окно стабильности и backoff
    // ≥1 с. Симулированные порты покрывают то, чего не может QEMU.
    mod xhci_hub;
    // Политика boot/report USB HID + обход configuration descriptor: длина
    // передачи из wMaxPacketSize (не короче пакета, поэтому 7-байтный отчёт не
    // вызывает babble на 4-байтном буфере), boot/report-раскладки мыши и каждый
    // boot-интерфейс клавиатуры/мыши композитного устройства.
    mod usb_hid_report;
    // RNDIS: разбор пары интерфейсов (RNDIS/wireless/ACM) и конвертов данных —
    // батчи, смещения от 8-байтного префикса, границы полей длины.
    mod usb_rndis;
    // Symbolic-link path resolution (issue #18, contract `docs/EXT2-LINKS.md` §4.6,
    // §7.4): Linux-verified cases plus a randomized comparison against an
    // independent restart-based oracle.
    mod link_walk_paths;

    // PF-guard re-entry (fix/pf-guard-reentry): законный ленивый отказ ring 3
    // обслуживается независимо от глубины compat-лока, а повторный вход
    // kernel-контекста владельца по-прежнему отвергается. Свойства гоняют
    // межзадачные чередования `CompatEntry` и чистую политику
    // `trap_frame::pf_registry_must_refuse`.
    mod pf_guard_reentry;
    // Tar members that carry links and the pure install plan built from them
    // (issue #18, contract `docs/EXT2-LINKS.md` §5): `'1'` vs `'2'`, GNU `'L'`/`'K'`,
    // ustar `prefix`, pax records, and the hard-link ordering rules.
    mod tar_links;
    // apt-fast W1: the incremental `TarWalker`/`scan_tar_meta` path must agree
    // with `read_tar` at every chunk boundary and on every fixture, and the
    // metadata plan must equal the eager plan (operations, order,
    // deferred/unresolved, atomic-refusal counters). Also covers truncation,
    // oversized extensions and byte-level panic-freedom.
    mod tar_stream;
    // apt-fast W3: the compact/versioned `PackageIndex` encoding behind the
    // persistent index cache — lossless round-trip through the production
    // streaming builder, strict structural validation (magic/version/lengths/
    // StrRef ranges/no trailing bytes) and byte-level panic-freedom.
    mod apt_index_cache;
    // `ppkg install` progress UI: deterministic snapshots of the known bar,
    // the unknown-total `<=>` animation at t=0/250/500/750/1000 ms, the
    // percent/speed/size/ETA widgets, the 10 FPS redraw gate, the ANSI repaint
    // sequence and the carriage-return/plain fallbacks.
    mod ppkg_progress_ui;
    // Текстовая сетка консоли (qbug2): сетка выводится из реального разрешения
    // экрана (in-QEMU это доказано live-PNG выделения), поэтому mouse-выделение
    // из угла в угол покрывает весь экран, а не верхние 37·18 px. Свойства
    // закрепляют приёмочные разрешения 1280×720/1920×1080/1280×800, «половинный»
    // случай 2560×1440 и кламп клетки под указателем в сетку.
    mod console_layout;
    // Поиск программы по PATH (lxrun-волна): env поверх default, кандидаты
    // `dir/name`, отсутствие поиска для путей со `/`, и префиксный ELF-тест,
    // которым поиск отбирает кандидата (сверен с `classify_elf`).
    mod lxpath_paths;
    mod pipeline;
    // POSIX/GNU getopt: эквивалентность кластера и отдельных флагов, `--`,
    // длинные опции, аргументы опций, неизвестные опции и отсутствие паники на
    // произвольных строках.
    mod getopt_args;
    // OpenPGP repository-metadata verification (issue #32), contract
    // docs/OPENPGP-VERIFY-CONTRACT.md §2/§3/§7.
    //   P51 — armor/packet framing: bounded, panic-free parsing of hostile bytes.
    //   P52 — signature policy: real GnuPG signatures accept, every tamper class
    //         (data, signature, foreign signer, expired key, clock) refuses.
    //   P53 — the committed Debian keyring: pinned fingerprints/metadata agree
    //         with the bytes, and the keys' real self-signatures and subkey
    //         bindings verify through this implementation.
    mod openpgp_fixtures;
    mod p51;
    mod p52;
    mod p53;
    mod p58;

    // Controlling-terminal job control: the pure foreground-group/TOSTOP model
    // behind TIOCGPGRP/TIOCSPGRP and the SIGTTIN/SIGTTOU signal choice.
    mod tty_job;

    // `kill(2)` argument decoding + target classification + errno matrix
    // (issue #12): the decisions `signal::sys_kill` makes before touching the
    // compat registry. Deliberately NOT numbered p51+: the OpenPGP verification
    // task owns the p51–p53 range, so this property uses a descriptive module
    // name instead of racing for a number.
    mod kill_target;
    // SIGSTOP/SIGCONT as scheduler state (issue #12, task t8): the pure half of
    // job control — the `wait(2)` status encodings (`WIFSTOPPED`/`WIFCONTINUED`
    // can never collide with an exit status), the stop-class set (exactly the
    // signals whose default action is Stop), and the POSIX flushes (SIGCONT
    // discards every pending stop-class bit; a stop signal discards a pending
    // SIGCONT). Descriptive module name, same reason as `kill_target`.
    mod signal_stop;

    // `SIG_DFL` dispositions without handler work (issue #12): `Ignore` and
    // `Cont`. The tick delivery path must consume those instead of building an
    // `rt_sigframe` at handler 0 — the bug that killed the desktop compositor
    // right after `bg` (pending SIGCONT) and made every later PDP/1 handshake
    // time out. Direct regression guard for `default_action_is_silent`.
    mod signal_dfl;

    // The apt trust chain (issue #32, contract docs/OPENPGP-VERIFY-CONTRACT.md
    // §5/§6): P54 covers the `Release` parser that binds `Packages` to the
    // signed metadata, P55 covers the per-record `.deb` digest on BOTH parser
    // paths (a missing or malformed digest must be `None`, never a zero digest
    // that would "verify" any payload).
    mod p54;
    mod p55;
    // The timer-tick frame adapter (issue #12, task t9): iret-frame mirror, the
    // ring-3 classification, the exact handler-entry mutation set, the
    // "delivered signal == consumed signal" guard and the rt_sigframe round trip
    // for a tick-delivered signal. Descriptive module name, same reason as
    // `kill_target`.
    mod irq_frame;

    // Page-fault disposition policy (2026-11-13 security audit, F-x86a-4
    // backstop): ring-0 faults on user addresses kill only the faulting process,
    // while ring-0 faults on kernel addresses stay fatal. Same descriptive-name
    // policy as `irq_frame`/`kill_target`.
    mod page_fault;

    // Synchronous CPU-exception disposition policy (round-3 audit F-r3-arch-1):
    // #DE/#DB/#UD/#OF/#BR/#NM/#AC/#MF/#XM taken from ring 3 kill only the
    // Compat_Process, kernel-mode faults stay fatal — the #GP/#PF rule applied
    // to every other user-reachable vector. Same descriptive-name policy.
    mod exception_trap;

    // Round-4 hotfix, host-testable halves: F-r4-arch-3 (the Linux `SFMask`
    // bit set — TF|DF|IF|IOPL|AC|NT — is the only thing QEMU cannot verify) and
    // F-r4-vfs-1 (the exact `(link, target)` provisioning allowlist the
    // installer may traverse; everything else is a cross-package redirector).
    mod r4_hotfix;

    // Process credentials + filesystem permission enforcement (security model):
    // the POSIX owner/group/other matrix with the root execute rule, and every
    // set*id transition's ownership invariant, over arbitrary ids. `p55` is
    // taken by the OpenPGP `.deb`-digest property, so this is the next free
    // number.
    mod p56;

    // Setuid/setgid-on-exec + login identities (non-root A1/A2): the pure
    // `bprm_fill_uid()` decision (`exec_setid`), the exact "no bits => identical
    // credentials" law, the secureexec flag and `Creds::for_login`.
    // `p59` is the blocking-read wakeup property and `p60` the shutdown policy,
    // so this is `p61`.
    mod p61;

    // `/etc/shadow` + `$6$` SHA-512-crypt (non-root A4): known `openssl passwd -6`
    // vectors, fail-closed locked/unknown methods, and line-preserving rewrite.
    // `p60` is the shutdown policy, so this is `p62`.
    mod p62;

    // Non-root phase 2 (agent B): the sticky-directory deletion rule
    // (`S_ISVTX`, /tmp 1777). Isolated from P56's ordinary permission matrix so
    // that a regression in either rule names itself.
    mod p63;

    // Non-root phase 2 (agent B): the network admission policy — privileged
    // `bind(2)` ports (`< 1024`, root only) and the `SOCK_RAW` gate. Pure
    // decisions the AF_INET syscall path applies before touching the stack.
    // `p60` is the shutdown policy, so this is `p64`.
    mod p64;

    // Socket payload cap (`sendto`/`recvfrom`): the kernel validated with a
    // capped length and then allocated/copied the raw u64 count (2026-11-13
    // audit follow-up, F-x86v-1 allocation class). P57 pins the single policy.
    mod p57;

    // Blocking AF_UNIX read wakeup: a read fd closed from a sibling thread must
    // end the wait (`EBADF`), a peer close must produce `EOF`, and a live queue
    // must keep waiting. Pins the watchdog `nr=45 arg0=0x3 closed` regression.
    // `p58` is taken by the phase-1 groups identity property, so this is `p59`.
    mod p59;

    // `shutdown(2)` half-close policy (task-81): errno order and the
    // per-direction read/write/poll answers. Pinned against a live-kernel probe.
    // `p59` is the blocking-read wakeup property, so this is `p60`.
    mod p60;

    // Blocking AF_UNIX delivery: the wait step must be a SLEEP (not the
    // `yield_current` busy-spin that starved the CPU under the compat lock), and
    // `SO_RCVTIMEO` must turn a still-live queue into `EAGAIN` instead of an
    // eternal `recv`. Pins the live PDP-client `poll()` hang (`nr=45` watchdog)
    // and the `timeval`→milliseconds conversion the kernel lost.
    // `p60` is the shutdown half-close policy above, so this is `p65` (the
    // next free number after the non-root phase-2 properties P61–P64).
    mod p65;

    // Кольцо сырого ввода `inputd` (порядок/ёмкость/переполнение): модель
    // `VecDeque` против точной реализации ядра. Следующий свободный номер после
    // P61–P65 — P66.
    mod p66;

    // NVMe PRP lists + queue-depth arithmetic (PRP1/PRP2/list page, LBA chunk
    // planning, polled CQ phase tags, CAP.MQES clamping). The driver itself is
    // MMIO/PMM code and cannot run on the host; this is the half that decides
    // which physical pages a command names.
    mod nvme_io;
    mod pci_bar;

    // Fork-COW frame ownership (round-2 audit F-r2-arch-1/2): the release rule
    // and `CowRefs` accounting over a model PMM + address spaces. Pins that a
    // frame is freed exactly once and only when no PTE maps it anymore;
    // descriptive name, same policy as `page_fault`/`irq_frame`.
    mod cow_ownership;

    // `/dev/fb0` write-combining policy (desktop-render §2 A1/A2): random
    // `IA32_PAT` values prove entries 4/5 are set to WC while every other entry
    // survives, and random PTE bit patterns prove the fb0 leaf selects PAT entry
    // 4 (never NO_CACHE/WRITE_THROUGH) or keeps the exact uncached fallback.
    mod pat_wc_flags;

    // AF_UNIX SCM_RIGHTS fd passing (desktop B): `sendmsg` control-buffer
    // decoding (`__scm_send`), Linux-observed `recvmsg` delivery/truncation
    // plan, and the encode/decode round trip. Pure `cmsg` layout only — the
    // effectful fd-table half is covered by the in-QEMU `desktop-b::SCM_RIGHTS`
    // routines.
    mod scm_cmsg;

    // Recorded boot-time mount choice (`src/fs/mount_choice.rs`): the marker
    // that makes the disk menu a once-per-machine question. Round trip of the
    // written sector, and — the failure mode that decides a mount on the
    // operator's behalf — every damaged or foreign sector reads as "no choice",
    // so the menu is asked again instead of silently skipped.
    mod mount_choice;

    // Demand-paged user buffers on the general `read(2)`/`write(2)` path: the
    // per-page acceptance table (`validate::page_acceptance`) shared by the
    // syscall copy paths and `handle_user_page_fault`. Pins that absence alone
    // is never accepted, that a large lazy anon span is fully populatable, and
    // that `PROT_NONE`/out-of-region stay refused. The end-to-end half is the
    // in-QEMU `userbuf::lazy_anon_read_write` routine.
    mod user_buffer_paging;

    // Терминальная kernel-сессия (desktop-вариант B, второй shell): маршрут
    // «задача → консоль» (владелец окна сильнее привязки compat-ребёнка),
    // арифметика offscreen-поверхности (шаг/размер/страницы, кусок никогда не
    // пересекает границу кадра PMM) и ABI `/dev/vtfb1`. Номер P67: P66 занят
    // очередью `inputd` из `dev` (свойство сессии пришло с номером P66 на
    // ветке, которая ответвилась раньше).
    mod p67;

    // Указатель терминальной сессии: ABI `/dev/vtmouse{N}` (P68). Запись
    // 16 байт несёт координаты поверхности, абсолютные кнопки и дельту колеса;
    // ошибка декодирования здесь — «щелчок не туда» или потерянное колесо, а не
    // паника, поэтому свойства фиксируют round trip, маску, кламп и склейку
    // потока через границу `write(2)`.
    mod p68;

    // Плоский ABI гибридного IPC (этап S1, `src/ipc/abi.rs`): round trip
    // SQE/CQE и Map/Dma/Irq-запросов, размеры/выравнивание, отказ на неизвестных
    // опкодах/флагах и отсутствие паник на произвольных байтах.
    mod p69;

    // Чистая половина обхода таблиц страниц для чужого PML4 (этап S2,
    // `src/memory/pte_walk.rs`, используемая `vmm::page_flags_in`): уровень
    // листа 4 КиБ/2 МиБ/1 ГиБ, границы страницы и `AND`-семантика флагов вдоль
    // пути. Номер P70 — следующий свободный после P69.
    mod p70;

    // Политика адресного пространства `Compat_Process` (этап S3,
    // `src/task/space.rs`): публикуется только ненулевой выровненный PML4,
    // fork/exec заменяют слот свежим адресом, а `CLONE_VM`-поток делит ровно
    // активный PML4 создателя. Номер P71 — следующий свободный после P70.
    mod p71;

    // План захвата пользовательского диапазона (этап S4,
    // `src/ipc/pin.rs`): разбиение на страницы, голова/хвост, сумма байт и
    // политика прав листа. Номер P72.
    mod p72;

    // Аллокатор IPC-окна (этап S4, `src/ipc/window.rs`): first-fit,
    // выравнивание, слияние соседей и отсутствие утечки против постраничной
    // модели. Номер P73.
    mod p73;

    // Учёт пиннинга кадров (этап S4, `src/memory/pin_table.rs`): освобождение
    // откладывается, пока есть пинны, и происходит ровно один раз. Номер P74.
    mod p74;

    // Выделение мышью в kernel-консоли (P75): фон-только wash — канал остаётся
    // между исходным фоном и акцентом, `base == accent` неподвижен, различимые
    // заливки остаются различимыми, а fg в этой модели вообще не участвует; плюс
    // Area-политика (протяжка сверху донизу покрывает полную ширину каждой
    // строки, внутристрочная остаётся символьной).
    mod p75;
    mod p76;
    mod p77;
}

// PHASE 0 diagnostic: large-scale (60k stanza) apt-index repro harness for the
// `apt update` parse-stage crash. Left in place (clearly marked) for the fix.
#[cfg(test)]
mod bigindex;

#[cfg(test)]
mod scaffolding {
    use proptest::prelude::*;

    proptest! {
        /// Smoke test: confirms the `proptest!` harness compiles, links `std`, and
        /// runs on the host. `u8::wrapping_add` is associative-with-zero, a trivially
        /// true property that exercises generator + shrinking machinery end to end.
        #[test]
        fn proptest_harness_is_wired(x in any::<u8>()) {
            prop_assert_eq!(x.wrapping_add(0), x);
        }
    }
}
