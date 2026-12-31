#!/usr/bin/env python3
"""In-guest E2E driver for Pagh-OS — QEMU + serial to an exit code (Linux path).

The three Windows-only PowerShell harnesses (`tools/e2e_*.ps1`) require `pwsh`,
which is not installed in the Linux dev/CI environment, so the in-guest checks
(`LXSELFTEST` markers, the local apt scenario, the big-index repro) never ran.
This driver is the portable replacement and the single entry point for every
in-guest verification the project does:

    tools/e2e_local_mirror.ps1   ->  python3 tools/e2e.py local-mirror
    tools/e2e_live_update.ps1    ->  python3 tools/e2e.py live-update
    tools/e2e_bigindex.ps1       ->  python3 tools/e2e.py bigindex [--in-ram] [--expect-crash]
    tools/smoke_assertions.ps1   ->  python3 tools/e2e.py smoke
    (new)                        ->  python3 tools/e2e.py selftest
    (new, generic)               ->  python3 tools/e2e.py shell --cmd '...' --expect '...'
    (new, USB input)             ->  python3 tools/e2e.py usb
    (new, USB storage)           ->  python3 tools/e2e.py usb-storage
    (new, console scroll)        ->  python3 tools/e2e.py scroll

BOOT IDENTITY (why a green run is trustworthy): `elf_sha256` is the hash of the
BUILT artifact, which by itself proves nothing about what the guest executed — an
old kernel booted from another device prints the same regression markers. Every
run therefore (a) uses a private per-run NVRAM copy, so firmware boot state never
survives a run, and (b) patches a fixed-length `[BOOTID]` placeholder inside its
staged ELF copy with a per-run tag and requires that tag back on serial. A
mismatch is a refusal (exit 2), a kernel without the marker is reported as
`unverified` — never as green. See `tools/e2e_boot_integrity.md`.

WHAT EVERY RUN DOES: build the kernel with the mode's required cargo features
(`tools/build.py`, CI parity: `--locked` + rust-lld link) -> stage `iso_root`
(kernel ELF + `BOOTX64.EFI` via `tools/limine.py` + `boot/limine.conf`) -> boot
under QEMU with `-serial file:<log>` -> wait for the mode's serial markers ->
print the evidence and return 0 on success / non-zero on failure.

HOW THE GUEST IS DRIVEN ("feeding the serial script"): the kernel shell reads
**PS/2 scancodes only** (`src/shell/mod.rs::try_read_scancode` ->
`drivers::ps2_kbd`); its serial port is transmit-only (`src/drivers/serial.rs`),
so keystrokes cannot be pushed through `-serial stdio`. Input is therefore typed
into the guest through the QEMU monitor (`-monitor unix:<sock>`, `sendkey`),
exactly like a human at the keyboard, while the guest's own serial output is read
back from the `-serial file:` log. This is what makes the in-guest `selftest`
shell command scriptable.

The `usb` mode turns that input path into the thing under test: it boots with an
emulated xHCI controller plus a USB keyboard and mouse, drives the boot-time disk
menu and the shell through them with the same `sendkey`, and asserts the driver's
own HID evidence on serial (`input: usb: ... kbd N reports`, `HID device on
port ...`) instead of assuming the keystrokes took the PS/2 route.

THE DEFAULT ARTIFACTS ARE NEVER LOST: `iso_root/pagh.elf` (and the linked
`target/<triple>/<profile>/pagh.elf`) are backed up before staging and restored
after the run, in a `finally` block — including on Ctrl-C/SIGTERM, and on the
next run if a previous one was killed with SIGKILL (stale-backup self-heal).
A shared `flock` on `.cache/e2e.lock` keeps two concurrent harness runs from
clobbering `iso_root/` or `disk.img`; the mini-repo tree is snapshotted and
restored too (the big-index mode rewrites tracked files under `tools/mini_repo/`).

Evidence for issue-closing: the full serial log (`serial_*.log`), the filtered
evidence lines printed to stdout, and a machine-readable summary JSON
(`.cache/e2e_<mode>_summary.json`: verdict, checks, ELF sha256, git HEAD).
"""
from __future__ import annotations

import argparse
import functools
import hashlib
import http.server
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

TOOLS = pathlib.Path(__file__).resolve().parent
ROOT = TOOLS.parent
TARGET = "x86_64-unknown-none"
CACHE = ROOT / ".cache"
BACKUP_DIR = CACHE / "e2e_backup"
BACKUP_MANIFEST = BACKUP_DIR / "manifest.json"
MINI_REPO = TOOLS / "mini_repo"
MINI_REPO_BACKUP = CACHE / "e2e_mini_repo_backup"

# `tools/build.py` is the project's single source of truth for the cargo + rust-lld
# invocation (CI parity), so the driver imports it instead of re-implementing it.
sys.path.insert(0, str(TOOLS))
import build as build_driver  # noqa: E402
import limine  # noqa: E402
# The project's monitor client (sendkey validation, named keys, screendump). The
# `usb` mode drives the emulated USB HID devices through it rather than growing a
# second implementation of the monitor protocol next to `Keyboard`.
import qemu_shot  # noqa: E402
import usb_fat32  # noqa: E402

EXIT_PASS = 0
EXIT_FAIL = 1
EXIT_SETUP = 2
# Distinct from EXIT_SETUP: the run itself was fine, but boot identity could not
# be proven (kernel without the `[BOOTID]` half). Never reported as green.
EXIT_UNVERIFIED = 3

# Regression scale floor for the `bigindex` mode (issue #17). The parse-stage
# `[EXC #14]` crash was observed at roughly 5 459 stanzas / ~4 MiB, so anything
# materially smaller cannot exercise the failing path and a green verdict from it
# is a false negative rather than evidence. `--allow-small-index` overrides the
# refusal for deliberate sub-scale runs (negative controls), and such a run must
# never be quoted as #17 proof.
BIGINDEX_MIN_STANZAS = 50_000

# OVMF: a combined image works with `-bios`; the split firmware the distros ship
# is used as a pflash pair (CODE readonly + a writable VARS copy).
SYSTEM_OVMF_CODE = (
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    "/usr/share/edk2/x64/OVMF_CODE.fd",
    "/usr/share/ovmf/OVMF_CODE.fd",
)
SYSTEM_OVMF_VARS = (
    "/usr/share/OVMF/OVMF_VARS.fd",
    "/usr/share/edk2/ovmf/OVMF_VARS.fd",
    "/usr/share/edk2/x64/OVMF_VARS.fd",
    "/usr/share/ovmf/OVMF_VARS.fd",
)

MODE_DEFAULTS = {
    "ppkg-userspace": {"timeout": 240.0, "serial": "serial_ppkg_userspace.log"},
    "selftest": {"timeout": 300.0, "serial": "serial_selftest.log"},
    "local-mirror": {"timeout": 240.0, "serial": "serial_e2e.log"},
    "live-update": {"timeout": 1200.0, "serial": "serial_live.log"},
    "bigindex": {"timeout": 300.0, "serial": "serial_bigindex.log"},
    # apt performance benchmark (apt-fast): build a signed local benchmark repo
    # (5k/50k stanzas + a multi-package 24 MiB install), boot `lx_apt_bench`, and
    # read the `ppkg: timings` phase lines. Generous timeout: the 50k index parse
    # and the ext2 writes both run under TCG.
    "bench": {"timeout": 900.0, "serial": "serial_bench.log"},
    "shell": {"timeout": 180.0, "serial": "serial_shell.log"},
    # USB input: boot (menu appears once init_fs runs) + drive + shell + `usb`.
    # The waits are generous on purpose: this runs under TCG, and a timeout is a
    # verdict, not a retry knob.
    "usb": {"timeout": 180.0, "serial": "serial_usb.log"},
    # USB mass storage: format a private ext2 system disk on the first boot,
    # then attach a generated FAT32 MBR image over xHCI and run the ring-3 probe.
    "usb-storage": {"timeout": 240.0, "serial": "serial_usb_storage.log"},
    # USB RNDIS tethering: boot with no e1000, one emulated usb-net device on
    # xHCI, then prove enumeration/MAC/DHCP/ping/HTTP over the driver's bulk pair.
    "rndis": {"timeout": 240.0, "serial": "serial_rndis.log"},
    # Console scroll: boot + help screenful + wheel/PageUp/PageDown + screenshots.
    "scroll": {"timeout": 180.0, "serial": "serial_scroll.log"},
    # Phase-1 group model: two boots (format disk, then inject the probe), then
    # real getgroups/setgroups/access/open decisions from ring 3 as root and as
    # uid 1000 (both with and without supplementary groups).
    "groups": {"timeout": 300.0, "serial": "serial_groups.log"},
    "pagh-sh": {"timeout": 240.0, "serial": "serial_pagh_sh.log"},
    "coreutils": {"timeout": 900.0, "serial": "serial_coreutils.log"},
    "opencode": {"timeout": 240.0, "serial": "serial_opencode.log"},
    "rustc": {"timeout": 300.0, "serial": "serial_rustc.log"},
    # Stage-4 terminal window: UX (history/editing/wheel/selection/nano) and
    # lifecycle (exit/restart, 20 close+reopen cycles, two-window isolation).
    # Generous: every cycle boots a kernel shell session and runs one command.
    "termux": {"timeout": 2400.0, "serial": "serial_termux.log"},
    # Stage-2 terminal session: every kernel-shell command inside the window
    # (registry + PATH fallback + ppkg-installed userland). Lower bound is the
    # ppkg update/install of the distro userland, so it is generous.
    "termwindow": {"timeout": 4200.0, "serial": "serial_termwindow.log"},
}

# Features a mode cannot work without; `--features` only ADDS to this list.
MODE_REQUIRED_FEATURES = {
    "local-mirror": ["lx_selftest"],
    "live-update": ["lx_livetest"],
    "bigindex": ["lx_bigindex"],
    "bench": ["lx_apt_bench"],
}

# Default evidence filters per mode (the `[WATCHDOG]`/`[DIAG]`/`LXSELFTEST`/`[EXC #N]`
# marker family AGENTS.md pins the E2E surface to).
MODE_EVIDENCE = {
    "rustc": (r"RUSTPROBE", r"^rustc ", r"^cargo ", r"^error:"),
    "ppkg-userspace": (r"ppkg:|Package:|hello from apt|lxrun:|PANIC|\[EXC|pagh:/>",),
    "selftest": (
        r"SELFTEST SUMMARY", r"=== kernel self-test", r"^FAIL", r"^ok\s",
        r"Self-test complete", r"Running kernel self-test", r"pagh:/>",
    ),
    "local-mirror": (
        r"ppkg:|PPKG_IF_CHECK|LXSELFTEST apt_e2e|hello from apt|LXSELFTEST https_get|Package_Fetcher\(tls\)",
    ),
    "live-update": (
        r"ppkg:|LIVE_APT_UPDATE|LXSELFTEST live_update|Resident_Index_Footprint|net::tls|busybox",
    ),
    "bigindex": (
        r"ppkg:|BIGINDEX|LXSELFTEST bigindex|EXC #\d+|PAGE FAULT|RIP=",
    ),
    "bench": (
        r"ppkg: timings|LXSELFTEST apt_bench|ppkg: \[\d+/\d+\] Unpacked|EXC #\d+|"
        r"PAGE FAULT|RIP=",
    ),
    "shell": (
        r"SELFTEST|LXSELFTEST|EXC #|FAIL|PASS|hello|ppkg:|pagh:/>",
    ),
    "usb": (
        r"input: usb:|xhci: HID device on port|usb: \d+ controller|usb: key reports|"
        r"fs: operator chose to format|ext2 mounted at /mnt|pagh:/>",
    ),
    "usb-storage": (
        r"usb-msc:|part: MBR on usb\d+:|usb-storage: mounted|UPROBE|"
        r"ext2 mounted at /mnt|pagh:/>",
    ),
    "pagh-sh": (
        r"SPROBE|pagh-sh|SH_E2E_|PANIC|\[EXC|pagh:/>",
    ),
    "coreutils": (
        r"COREUTILS|panicked at|PANIC|\[EXC|pagh:/>",
    ),
    "rndis": (
        r"usb-rndis:|net: usb-rndis|net: DHCP lease|eth0  inet|ping: reply|pkg:|pagh:/>",
    ),
    "termwindow": (
        r"\[DIAG\] window session=|pagh-terminal:|pagh-desktop:|fastfetch|"
        r"nano|PANIC|\[EXC|pagh:/>",
    ),
    "desktop": (
        r"pagh-desktop:|pagh-files:|pagh-terminal:|evdev: |ext2 mounted at /mnt|"
        r"/mnt/ev|launch ok|E2E_ALIVE|PANIC|\[EXC|pagh:/>",
    ),
}

# ── boot-identity markers (t1 integrity, issue-independent infra) ─────────────
#
# PROBLEM: nothing proved that the guest executed the ELF this driver built.
# `elf_sha256` in the summary is the hash of the BUILT artifact, and an old
# kernel booted from the data disk's own ESP would print the same LXSELFTEST
# markers — a green verdict on a foreign image is indistinguishable from success.
#
# FIX (two layers):
#   1. prevention — per-run NVRAM (see resolve_ovmf): firmware boot state cannot
#      leak from one run into the next;
#   2. proof — the kernel prints `[BOOTID] <tag>` at boot; the driver overwrites
#      that fixed-length placeholder inside its staged ELF copy with a per-run
#      tag and requires the tag back on serial. The tag exists only in the staged
#      bytes, so a stale kernel cannot produce it.
#
# `[BOOTID]` is part of the serial regression surface (AGENTS.md Conventions):
# never rename or reflow it. The kernel half is `tools/e2e_bootid_kernel.patch`.
BOOTID_MARKER = "[BOOTID]"
BOOT_TAG_PREFIX = b"PAGH-BOOTID-"
BOOT_TAG_PLACEHOLDER = BOOT_TAG_PREFIX + b"0" * 16  # fixed length, patched in place
BOOT_TAG_LEN = len(BOOT_TAG_PLACEHOLDER)

# Legacy marker: older images asked a first-boot Y/n question about the python
# download. Current kernels never print it (the shell installs the userland on
# demand), so the answer path below is a compatibility branch, not a step.
PROVISION_MARK = "provision: waiting for the Y/n answer"
SHELL_MARK = "Type 'help' for available commands"
SHELL_PROMPT = "pagh:/>"


# ───────────────────────────── small helpers ─────────────────────────────


def log(msg: str) -> None:
    print(f"[e2e] {msg}", flush=True)


def warn(msg: str) -> None:
    print(f"[e2e] WARNING: {msg}", flush=True)


class SetupError(Exception):
    """Bad environment / bad invocation -> exit 2 (no verification happened)."""


class HarnessError(Exception):
    """The harness could not reach a verdict -> exit 1."""


class BootIdentityError(HarnessError):
    """The guest did not provably execute the staged image -> exit 2 (refused).

    A run whose boot identity is unknown cannot support a verdict: a stale kernel
    prints the same regression markers, so a green result would be unfalsifiable."""



def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def git_head() -> str:
    try:
        out = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                             capture_output=True, text=True, timeout=30)
        return out.stdout.strip() if out.returncode == 0 else "unknown"
    except Exception:
        return "unknown"


def run_checked(cmd: list, what: str, timeout: float | None = None) -> subprocess.CompletedProcess:
    log("$ " + " ".join(str(c) for c in cmd))
    proc = subprocess.run([str(c) for c in cmd], cwd=ROOT, capture_output=True,
                          text=True, timeout=timeout)
    if proc.stdout.strip():
        print(proc.stdout.rstrip(), flush=True)
    if proc.stderr.strip():
        print(proc.stderr.rstrip(), file=sys.stderr, flush=True)
    if proc.returncode != 0:
        raise HarnessError(f"{what} failed (exit {proc.returncode})")
    return proc


def read_text(path: pathlib.Path) -> str:
    try:
        return path.read_bytes().decode("utf-8", "replace")
    except (FileNotFoundError, IsADirectoryError):
        return ""


def tail(text: str, lines: int = 25) -> str:
    return "\n".join(text.splitlines()[-lines:])


def regex_first(pattern: str, text: str) -> str | None:
    m = re.search(pattern, text)
    return m.group(0).strip() if m else None


def rel(path: pathlib.Path) -> str:
    try:
        return str(path.relative_to(ROOT))
    except ValueError:
        return str(path)


# ───────────────────────── artifacts (backup/restore) ─────────────────────────


class Artifacts:
    """Backs up the paths a run overwrites and restores them afterwards.

    `iso_root/pagh.elf` is the project's default boot artifact: a harness that
    stages a feature ELF there MUST put the original back, otherwise the next
    `./run.sh` silently boots a test kernel. The backup also survives a hard kill
    (SIGKILL): the manifest is written before staging, and the next run restores
    any stale backup before taking its own."""

    def __init__(self, keep: bool) -> None:
        self.keep = keep
        self.files: list[tuple[pathlib.Path, pathlib.Path]] = []
        self.active = False

    def stale_manifest(self) -> dict | None:
        try:
            return json.loads(BACKUP_MANIFEST.read_text(encoding="utf-8"))
        except (FileNotFoundError, ValueError):
            return None

    def heal_stale(self) -> None:
        """Restore a backup left behind by a previous, hard-killed run."""
        data = self.stale_manifest()
        if not data:
            return
        restored = []
        for entry in data.get("files", []):
            orig, bak = pathlib.Path(entry["orig"]), pathlib.Path(entry["backup"])
            if bak.is_file():
                orig.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(bak, orig)
                restored.append(orig)
        if restored:
            log("restored artifacts left behind by an earlier interrupted run: "
                + ", ".join(rel(p) for p in restored))
        shutil.rmtree(BACKUP_DIR, ignore_errors=True)

    def backup(self, paths: list[pathlib.Path]) -> None:
        shutil.rmtree(BACKUP_DIR, ignore_errors=True)
        BACKUP_DIR.mkdir(parents=True, exist_ok=True)
        entries = []
        for orig in paths:
            if not orig.is_file():
                continue
            bak = BACKUP_DIR / hashlib.sha256(str(orig).encode()).hexdigest()[:16]
            shutil.copy2(orig, bak)
            entries.append({"orig": str(orig), "backup": str(bak),
                            "sha256": sha256_file(orig)})
            self.files.append((orig, bak))
        BACKUP_MANIFEST.write_text(json.dumps({"files": entries}, indent=2),
                                   encoding="utf-8")
        self.active = True
        log("backed up " + (", ".join(rel(p) for p in paths if p.is_file())
                            or "nothing (no prior artifacts)"))

    def restore(self) -> list[str]:
        if not self.active:
            return []
        done = []
        for orig, bak in self.files:
            if not bak.is_file():
                continue
            orig.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(bak, orig)
            done.append(rel(orig))
        shutil.rmtree(BACKUP_DIR, ignore_errors=True)
        self.active = False
        return done


class TreeSnapshot:
    """Whole-directory snapshot/restore (the big-index mode rewrites the tracked
    `tools/mini_repo/` index files, which must not linger as a dirty worktree)."""

    def __init__(self, src: pathlib.Path, dst: pathlib.Path) -> None:
        self.src, self.dst, self.taken = src, dst, False

    def take(self) -> None:
        if not self.src.is_dir():
            return
        shutil.rmtree(self.dst, ignore_errors=True)
        shutil.copytree(self.src, self.dst)
        self.taken = True

    def restore(self) -> None:
        if not self.taken or not self.dst.is_dir():
            return
        shutil.rmtree(self.src, ignore_errors=True)
        shutil.copytree(self.dst, self.src)
        shutil.rmtree(self.dst, ignore_errors=True)
        self.taken = False


# RATIONALE for the default path: the lock must cover runs in *different*
# worktrees, because they share real host resources — the mirror port (8000) and
# the QEMU user-net forward — even though each worktree has its own `iso_root/`
# and `.cache/`. A per-repo `.cache/e2e.lock` cannot see the other worktree.
DEFAULT_LOCK_PATH = pathlib.Path(os.environ.get("PAGH_E2E_LOCK", "/tmp/pagh-e2e.lock"))


class RunLock:
    """Serializes harness runs across worktrees (mirror port + QEMU user-net)."""

    def __init__(self, path: pathlib.Path | None = None, timeout: float = 3600.0) -> None:
        self.path = pathlib.Path(path) if path else DEFAULT_LOCK_PATH
        self.timeout = timeout
        self.fh = None

    def __enter__(self) -> "RunLock":
        self.path.parent.mkdir(parents=True, exist_ok=True)
        try:
            import fcntl
        except ImportError:  # non-POSIX host: no locking available
            return self
        self.fh = open(self.path, "w")
        deadline = time.time() + self.timeout
        warned = False
        while True:
            try:
                fcntl.flock(self.fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.fh.write(str(os.getpid()))
                self.fh.flush()
                return self
            except OSError:
                if not warned:
                    log(f"another e2e.py run holds {self.path} (any worktree); waiting for it ...")
                    warned = True
                if time.time() > deadline:
                    raise SetupError(f"timed out waiting for {self.path}")
                time.sleep(1.0)

    def __exit__(self, *exc) -> None:
        if self.fh is not None:
            try:
                import fcntl
                fcntl.flock(self.fh, fcntl.LOCK_UN)
            except Exception:
                pass
            self.fh.close()
            self.fh = None


# ───────────────────────── QEMU: firmware, disk, guest ─────────────────────────


def resolve_ovmf(requested: str, vars_dest: pathlib.Path) -> tuple[str, list[str]]:
    """Return (description, qemu args) for the firmware, with PER-RUN NVRAM.

    Resolution order matches the repo's other drivers: an explicit `--ovmf`/`$OVMF`
    or a repo-root `OVMF.fd` is a combined image (`-bios`); otherwise the split
    system `OVMF_CODE.fd` + `OVMF_VARS.fd` pair is used as pflash.

    WHY PER-RUN VARS: NVRAM (boot entries, BootOrder) is guest-writable state. A
    shared `.cache/OVMF_VARS.fd` carried entries from one run into the next, so a
    later run could boot a *different device* than the freshly staged ESP — with
    the driver still reporting the staged ELF's hash. `vars_dest` is therefore a
    private per-run copy, always rewritten from the pristine template:
      * `$PAGH_E2E_VARS_TEMPLATE` (test hook: lets a synthetic test feed a
        deliberately poisoned NVRAM and prove the driver does not trust it);
      * else the pristine system `OVMF_VARS.fd`;
      * else the legacy shared `.cache/OVMF_VARS.fd` (fallback only — it may hold
        accumulated NVRAM, hence the warning).
    """
    if requested:
        cand = pathlib.Path(requested)
        if not cand.is_absolute():
            cand = ROOT / cand
        if cand.is_file():
            return f"combined {cand}", ["-bios", str(cand)]
        if requested != "OVMF.fd":
            raise SetupError(f"OVMF not found: {cand}")
    code = next((pathlib.Path(p) for p in SYSTEM_OVMF_CODE if pathlib.Path(p).is_file()), None)
    if code is None:
        raise SetupError(
            "OVMF firmware not found: put OVMF.fd in the repo root, set $OVMF, "
            "or install edk2-ovmf / ovmf (system OVMF_CODE.fd + OVMF_VARS.fd)")
    env_tpl = os.environ.get("PAGH_E2E_VARS_TEMPLATE")
    fallback_tpl = CACHE / "OVMF_VARS.fd"
    if env_tpl:
        vars_tpl = pathlib.Path(env_tpl)
        if not vars_tpl.is_file():
            raise SetupError(f"PAGH_E2E_VARS_TEMPLATE={env_tpl} does not exist")
        log(f"NVRAM template override (test hook): {vars_tpl}")
    else:
        vars_tpl = next((pathlib.Path(p) for p in SYSTEM_OVMF_VARS if pathlib.Path(p).is_file()), None)
        if vars_tpl is None and fallback_tpl.is_file():
            warn(f"no system OVMF_VARS.fd template; reusing {rel(fallback_tpl)} as a template "
                 f"(it may carry NVRAM boot entries accumulated by earlier runs)")
            vars_tpl = fallback_tpl
    if vars_tpl is None:
        raise SetupError("OVMF_CODE.fd found but no system OVMF_VARS.fd template")
    vars_dest.parent.mkdir(parents=True, exist_ok=True)
    # Always a fresh copy: NVRAM must never survive a run, in either direction.
    shutil.copy2(vars_tpl, vars_dest)
    return (f"pflash {code} + {vars_dest} (per-run NVRAM from {vars_tpl})",
            ["-drive", f"if=pflash,format=raw,readonly=on,file={code}",
             "-drive", f"if=pflash,format=raw,file={vars_dest}"])


def prepare_disk(explicit: str | None, reuse_scratch: bool) -> pathlib.Path:
    """Return the data disk image to hand to QEMU.

    Default: a per-run scratch COPY of the repo's `disk.img`, so a harness can
    write to `/mnt` (apt install, fs demo) without mutating the developer's disk
    and every run starts from the same state. `--disk PATH` uses that image as-is
    (it will be modified by the guest)."""
    qemu_img = shutil.which("qemu-img")
    if explicit:
        path = pathlib.Path(explicit)
        if not path.is_absolute():
            path = ROOT / path
        if not path.is_file():
            if not qemu_img:
                raise SetupError(f"disk image {path} missing and qemu-img unavailable")
            run_checked([qemu_img, "create", "-f", "raw", str(path), "64M"], "qemu-img create")
        return path
    scratch = CACHE / "e2e_disk.img"
    CACHE.mkdir(parents=True, exist_ok=True)
    if not reuse_scratch or not scratch.is_file():
        source = ROOT / "disk.img"
        if source.is_file():
            shutil.copy2(source, scratch)
            log("disk: per-run scratch copy of disk.img -> .cache/e2e_disk.img")
        else:
            if not qemu_img:
                raise SetupError("no disk.img and qemu-img unavailable")
            run_checked([qemu_img, "create", "-f", "raw", str(scratch), "64M"],
                        "qemu-img create")
            log("disk: fresh 64 MiB scratch image (the kernel formats it at boot)")
    return scratch


def prepare_usb_menu_disk(path: pathlib.Path) -> pathlib.Path:
    """Write the deterministic data disk the `usb` mode's boot menu needs.

    WHY a generated image: the boot-time disk menu only appears when the machine
    exposes at least one partition, and the repo's `disk.img` is a git-ignored
    developer artifact — a clean checkout has none, and `prepare_disk`'s fallback
    is a *whole-disk* blank image, which the boot path formats without asking and
    which therefore gives the menu nothing to show. An MBR with two blank Linux
    partitions is the smallest deterministic state that yields a menu (two rows,
    so both arrow keys are meaningful) and is exactly what
    `drivers::partition::parse_mbr` reads.

    Two blank partitions, not one: on row 1 Enter must be refused ("nothing to
    mount here"), `F` must open the typed-confirmation prompt, Esc must cancel it,
    and `F` + the exact device name must be the only route that formats. That is
    the path the `usb` scenario drives with real keystrokes, so it exercises more
    than "one key was seen".

    Deterministic: byte-identical every run, freshly written into `.cache/`
    (git-ignored), never staged or committed.
    """
    total = 64 * 1024 * 1024  # same size `prepare_disk` uses for a scratch disk
    image = bytearray(total)
    for index, (first_lba, sectors) in enumerate(((2048, 60_000), (62_048, 60_000))):
        entry = 446 + index * 16  # MBR partition entry `index`
        image[entry + 4] = 0x83  # Linux partition type -> `...p1`/`...p2` slices
        struct.pack_into("<I", image, entry + 8, first_lba)
        struct.pack_into("<I", image, entry + 12, sectors)
    image[510], image[511] = 0x55, 0xAA  # MBR boot signature
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(image)
    log(f"usb: deterministic menu disk {rel(path)} "
        f"(64 MiB, MBR, 2 blank partitions at LBA 2048/62048)")
    return path


def wipe_mount_choice(source: pathlib.Path, dest: pathlib.Path) -> pathlib.Path:
    """Copy `source` and erase the recorded boot mount choice, wherever it is.

    WHY THIS IS THE REPORTED DISK. `#136` skipped the boot disk menu whenever a
    pagh volume existed, so a disk that arrives already provisioned — every image
    `tools/mkimage.py --make-disk` writes (GPT + one ext2+WAL partition) and every
    disk whose first boot went through the old kernel — never showed the mount
    menu at all ("why do I have NO mount-selection menu, I asked for it once, not
    4334 times"). Meanwhile the rule before it asked on every single boot. The
    fix keys the skip on the RECORDED CHOICE (`fs::mount_choice`), so this exact
    image — volume present, choice never made — must ask once and then never
    again. Recreating it means removing the marker from a disk that has one.

    The marker sits in the second 512-byte sector of the volume the boot path
    mounted, which is not a fixed image offset: on a partitioned disk the
    partition's own start moves it. Searching for the magic is the honest way to
    find it. EVERY copy has to go, not just the first: the marker sector lies
    inside ext2 block 0, the WAL journals that block, and a journal replay would
    otherwise restore the bytes this helper just erased — the reconstructed disk
    would quietly still carry a choice and the test would prove nothing. The
    test then proves the wipe worked by requiring the menu on the next boot.
    """
    data = bytearray(source.read_bytes())
    magic = b"PAGH-MNT-CHOICE"  # must match `fs::mount_choice::MAGIC`
    wiped = 0
    first = -1
    search = 0
    while True:
        index = data.find(magic, search)
        if index < 0:
            break
        sector = index - index % 512
        data[sector:sector + 512] = b"\0" * 512
        if first < 0:
            first = sector
        search = sector + 512
        wiped += 1
    if wiped == 0:
        raise HarnessError(
            f"{rel(source)} carries no recorded mount choice; the first boot of this "
            f"mode should have written one (fs: mount choice recorded on ...)")
    if magic in data:
        raise HarnessError(f"{rel(source)} still carries a mount choice marker after the wipe")
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(bytes(data))
    log(f"usb: mount choice wiped from {rel(dest)} "
        f"({wiped} marker sector(s), live one at image offset {first:#x})")
    return dest


def _elf_load_ranges(data: bytes) -> list[tuple[int, int]]:
    """File-offset range of every PT_LOAD segment of an ELF64 LSB image.

    WHY: a byte pattern can occur in a section the loader never copies into
    memory (`.symtab`, `.debug_str`, `.comment`). Patching such an occurrence
    would leave the running kernel printing the *unpatched* constant — a false
    refusal. The tag is only useful if the patched bytes are inside a segment
    Limine actually maps.
    """
    if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
        raise HarnessError("staged kernel is not an ELF64 little-endian image")
    e_phoff = struct.unpack_from("<Q", data, 0x20)[0]
    e_phentsize = struct.unpack_from("<H", data, 0x36)[0]
    e_phnum = struct.unpack_from("<H", data, 0x38)[0]
    if not (e_phoff and e_phentsize and e_phnum):
        raise HarnessError("staged kernel has no program header table")
    ranges: list[tuple[int, int]] = []
    for i in range(e_phnum):
        off = e_phoff + i * e_phentsize
        if off + 56 > len(data):
            raise HarnessError("truncated program header table in staged kernel")
        if struct.unpack_from("<I", data, off)[0] != 1:  # PT_LOAD only
            continue
        p_offset = struct.unpack_from("<Q", data, off + 0x08)[0]
        p_filesz = struct.unpack_from("<Q", data, off + 0x20)[0]
        ranges.append((p_offset, p_offset + p_filesz))
    return ranges


def make_boot_tag(elf_sha256: str, *, guest_build: bool = False) -> bytes:
    """Distinguish both stages even if the guest reproduces the bootstrap ELF."""
    tail = f"{elf_sha256[:12]}{(os.getpid() + int(guest_build)) % 10000:04d}"
    tag = BOOT_TAG_PREFIX + tail.encode()
    assert len(tag) == BOOT_TAG_LEN, (len(tag), BOOT_TAG_LEN)
    return tag


def patch_boot_tag(elf_path: pathlib.Path, tag: bytes) -> dict:
    """Overwrite the fixed-length BOOTID placeholder inside the STAGED ELF copy.

    Only the staged copy is touched (the build artifact keeps its hash). Returns
    an audit record: every occurrence seen, which one was inside a PT_LOAD
    segment, sha256 before/after, byte diff count, size before/after. Callers
    treat `patched=False` as "identity unprovable" (warn), never as success.
    """
    info: dict = {"marker": BOOTID_MARKER, "tag": tag.decode(), "patched": False,
                  "reason": "", "occurrences": 0, "load_occurrences": 0}
    data = elf_path.read_bytes()
    offsets, start = [], 0
    while True:
        i = data.find(BOOT_TAG_PLACEHOLDER, start)
        if i < 0:
            break
        offsets.append(i)
        start = i + 1
    info["occurrences"] = len(offsets)
    if len(tag) != BOOT_TAG_LEN:
        raise HarnessError(f"boot tag has wrong length: {len(tag)} != {BOOT_TAG_LEN}")
    if not offsets:
        info["reason"] = ("placeholder not found in the staged ELF: this kernel predates the "
                          f"{BOOTID_MARKER} marker (apply tools/e2e_bootid_kernel.patch)")
        return info
    loads = _elf_load_ranges(data)
    loaded = [o for o in offsets if any(lo <= o and o + BOOT_TAG_LEN <= hi for lo, hi in loads)]
    info["load_occurrences"] = len(loaded)
    info["offsets"] = offsets
    info["load_ranges"] = loads
    if len(loaded) != 1:
        info["reason"] = (f"expected exactly one placeholder inside a PT_LOAD segment, "
                          f"found {len(loaded)} of {len(offsets)} occurrence(s)")
        return info
    off = loaded[0]
    patched = data[:off] + tag + data[off + BOOT_TAG_LEN:]
    if len(patched) != len(data):
        raise HarnessError("boot-tag patch changed the image size (must be length-preserving)")
    diff = [i for i in range(len(data)) if data[i] != patched[i]]
    # The tag shares its `PAGH-BOOTID-` prefix with the placeholder, so the number
    # of differing bytes is 1..BOOT_TAG_LEN (16 when the pid tail has no zeros).
    if not diff or any(not (off <= i < off + BOOT_TAG_LEN) for i in diff) or len(diff) > BOOT_TAG_LEN:
        raise HarnessError(
            f"boot-tag patch touched unexpected bytes ({len(diff)} differing, outside "
            f"[{off}, {off + BOOT_TAG_LEN}))")
    elf_path.write_bytes(patched)
    info.update(patched=True, offset=off, diff_bytes=len(diff),
                size_before=len(data), size_after=len(patched),
                sha256_before=hashlib.sha256(data).hexdigest(),
                sha256_after=hashlib.sha256(patched).hexdigest())
    return info


def boot_integrity(serial_text: str, tag: str | None) -> dict:
    """Decide whether the guest executed the staged image (strict, no heuristics).

    Levels: `verified` (the per-run tag came back), `fail` (a different image or
    no image ran), `unverifiable` (the staged kernel has no BOOTID support yet —
    the caller warns and records it rather than pretending to know).

    WHY no firmware/device heuristic: QEMU's `-drive file=fat:rw:<stage>` shows up
    in OVMF's BDS log as "UEFI QEMU HARDDISK" too, so `BdsDxe: starting ... HARDDISK`
    is printed by *successful* boots as well — such a check would be a false alarm.
    """
    seen = re.findall(re.escape(BOOTID_MARKER) + r" (\S+)", serial_text)
    banner = bool(re.search(r"\[INFO\] serial\b", serial_text)) or "Welcome to pagh OS Shell!" in serial_text
    res = {"marker": BOOTID_MARKER, "tag_expected": tag, "tags_seen": seen[:8],
           "kernel_banner_seen": banner, "verified": False, "level": "unverifiable", "detail": ""}
    if not tag:
        res["detail"] = ("staged image carries no BOOTID placeholder: boot identity "
                         "cannot be proven (kernel half missing)")
        return res
    if not banner:
        res.update(level="fail",
                   detail="no kernel boot banner on serial — the guest never ran our kernel")
        return res
    if tag in seen:
        res.update(verified=True, level="verified",
                   detail=f"guest printed the staged image tag {tag}")
        return res
    if seen:
        res.update(level="fail",
                   detail=f"guest printed tag(s) {seen} but the staged image tag is {tag}: "
                          f"a DIFFERENT image was booted")
        return res
    res.update(level="fail",
               detail=f"staged image tag {tag} never appeared on serial: the guest did not "
                      f"execute the staged image")
    return res


def stage_iso_root(elf: pathlib.Path, stage_dir: pathlib.Path, limine_dir: str) -> None:
    """Rebuild the boot tree: kernel ELF + BOOTX64.EFI + limine.conf (in both
    places Limine looks)."""
    loader = limine.ensure(ROOT, pathlib.Path(limine_dir) if limine_dir else None)
    if not loader.is_file():
        raise HarnessError("Limine loader unavailable (run: python3 tools/limine.py)")
    shutil.rmtree(stage_dir, ignore_errors=True)
    (stage_dir / "EFI" / "BOOT").mkdir(parents=True)
    shutil.copy2(elf, stage_dir / "pagh.elf")
    # Use the same ordinary userspace tool as normal boot media. Test signing
    # keys are never enabled by this staging path.
    subprocess.run([sys.executable, str(ROOT / "tools/build-ppkg.py")], check=True)
    shutil.copy2(ROOT / "rust-apps/out/ppkg", stage_dir / "ppkg")
    shutil.copy2(loader, stage_dir / "EFI" / "BOOT" / "BOOTX64.EFI")
    conf = (ROOT / "boot" / "limine.conf").read_text(encoding="utf-8")
    conf += "\n    module_path: boot():/ppkg\n"
    (stage_dir / "limine.conf").write_text(conf, encoding="utf-8")
    (stage_dir / "EFI" / "BOOT" / "limine.conf").write_text(conf, encoding="utf-8")
    log(f"staged {rel(stage_dir)}/pagh.elf ({elf.stat().st_size} bytes) "
        f"+ {loader} -> EFI/BOOT/BOOTX64.EFI")
    return stage_dir


class Guest:
    """A QEMU instance with serial -> file and a monitor socket for keyboard input."""

    def __init__(self, argv: list[str], serial_log: pathlib.Path,
                 monitor: pathlib.Path, stderr_log: pathlib.Path) -> None:
        self.argv = argv
        self.serial_log = serial_log
        self.monitor_path = monitor
        self.stderr_log = stderr_log
        self.proc: subprocess.Popen | None = None
        self._stderr_fh = None

    def start(self) -> None:
        for p in (self.serial_log, self.monitor_path):
            try:
                p.unlink()
            except FileNotFoundError:
                pass
        self.stderr_log.parent.mkdir(parents=True, exist_ok=True)
        self._stderr_fh = open(self.stderr_log, "wb")
        log("$ " + " ".join(self.argv))
        self.proc = subprocess.Popen(self.argv, cwd=ROOT, stdout=subprocess.DEVNULL,
                                     stderr=self._stderr_fh)

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    def returncode(self) -> int | None:
        return None if self.proc is None else self.proc.poll()

    def serial(self) -> str:
        return read_text(self.serial_log)

    def stop(self, grace: float = 8.0) -> None:
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                try:
                    self.proc.wait(timeout=grace)
                except subprocess.TimeoutExpired:
                    warn("QEMU did not die after SIGKILL")
        if self._stderr_fh is not None:
            self._stderr_fh.close()
            self._stderr_fh = None
        try:
            self.monitor_path.unlink()
        except FileNotFoundError:
            pass


# ───────────────────────── keyboard input through the monitor ─────────────────────────

# QEMU `sendkey` names. The kernel's PS/2 decoder is set-1, and QEMU translates
# these names to the same scancodes a real keyboard would send.
_KEY_SYMBOLS = {
    " ": "spc", "!": "shift-1", '"': "shift-apostrophe", "#": "shift-3",
    "$": "shift-4", "%": "shift-5", "&": "shift-7", "'": "apostrophe",
    "(": "shift-9", ")": "shift-0", "*": "shift-8", "+": "shift-equal",
    ",": "comma", "-": "minus", ".": "dot", "/": "slash", ":": "shift-semicolon",
    ";": "semicolon", "<": "shift-comma", "=": "equal", ">": "shift-dot",
    "?": "shift-slash", "@": "shift-2", "[": "bracket_left", "\\": "backslash",
    "]": "bracket_right", "^": "shift-6", "_": "shift-minus", "`": "grave_accent",
    "{": "shift-bracket_left", "|": "shift-backslash", "}": "shift-bracket_right",
    "~": "shift-grave_accent", "\n": "ret", "\t": "tab",
}


def key_name(ch: str) -> str:
    if ch.isascii() and ch.isalpha():
        return ch.lower() if ch.islower() else "shift-" + ch.lower()
    if ch.isdigit():
        return ch
    if ch in _KEY_SYMBOLS:
        return _KEY_SYMBOLS[ch]
    raise HarnessError(f"cannot type {ch!r} through the PS/2 keyboard map")


class Keyboard:
    """Types text into the guest via the QEMU monitor `sendkey` command."""

    def __init__(self, monitor_path: pathlib.Path, key_delay: float = 0.15) -> None:
        self.path = monitor_path
        self.key_delay = key_delay
        self.sock: socket.socket | None = None

    def connect(self, timeout: float = 120.0) -> None:
        deadline = time.time() + timeout
        last: Exception | None = None
        while time.time() < deadline:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(5.0)
            try:
                s.connect(str(self.path))
            except OSError as exc:
                last = exc
                s.close()
                time.sleep(0.5)
                continue
            self.sock = s
            self._drain()
            return
        raise HarnessError(f"QEMU monitor socket unreachable ({self.path}): {last}")

    def _drain(self, wait: float = 0.05) -> str:
        assert self.sock is not None
        out = b""
        self.sock.settimeout(wait)
        try:
            while True:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                out += chunk
                self.sock.settimeout(0.02)
        except (socket.timeout, TimeoutError):
            pass
        self.sock.settimeout(5.0)
        return out.decode("utf-8", "replace")

    def cmd(self, line: str) -> str:
        if self.sock is None:
            raise HarnessError("QEMU monitor not connected")
        try:
            self.sock.sendall((line + "\n").encode())
        except OSError as exc:
            raise HarnessError(f"QEMU monitor send failed: {exc}")
        time.sleep(0.02)
        return self._drain()

    def key(self, name: str, delay: float | None = None) -> None:
        self.cmd(f"sendkey {name}")
        time.sleep(self.key_delay if delay is None else delay)

    def text(self, text: str) -> None:
        for ch in text:
            self.key(key_name(ch))

    def close(self) -> None:
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None


class QmpClient:
    """Minimal QMP client for input events the HMP monitor cannot send.

    The wheel is the motivating case: HMP has `sendkey`/`mouse_move`/
    `mouse_button` but no relative wheel axis, while QMP's `input-send-event`
    carries `{"type": "rel", "data": {"axis": "wheel", "value": N}}`. One
    connection per run; QMP greets with a banner and expects
    `qmp_capabilities` before any command.
    """

    def __init__(self, path: pathlib.Path) -> None:
        self.path = path
        self.sock: socket.socket | None = None
        self.buf = b""

    def _read_message(self) -> dict:
        while True:
            while b"\n" not in self.buf:
                assert self.sock is not None
                chunk = self.sock.recv(4096)
                if not chunk:
                    raise HarnessError(f"QMP socket {self.path} closed")
                self.buf += chunk
            line, self.buf = self.buf.split(b"\n", 1)
            line = line.strip()
            if not line:
                continue
            message = json.loads(line)
            if "event" in message:
                continue  # async events are not replies
            return message

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(10.0)
        sock.connect(str(self.path))
        self.sock = sock
        self._read_message()  # greeting
        reply = self._command({"execute": "qmp_capabilities"})
        if "return" not in reply:
            raise HarnessError(f"QMP capabilities refused: {reply}")

    def _command(self, command: dict) -> dict:
        assert self.sock is not None
        self.sock.sendall((json.dumps(command) + "\n").encode())
        return self._read_message()

    def wheel(self, delta: int) -> None:
        """Send `delta` wheel notches (positive = away from the user).

        QEMU models a wheel notch as a button pair, not a relative axis: the QAPI
        `InputButton` enum has `wheel-up`/`wheel-down`, and the emulated PS/2
        mouse turns the press into the fourth IntelliMouse packet byte. The
        release follows the press so the next notch is a fresh edge.
        """
        button = "wheel-up" if delta > 0 else "wheel-down"
        for _ in range(abs(int(delta))):
            for down in (True, False):
                reply = self._command({
                    "execute": "input-send-event",
                    "arguments": {"events": [{"type": "btn",
                                              "data": {"down": down, "button": button}}]},
                })
                if "return" not in reply:
                    raise HarnessError(f"QMP input-send-event refused: {reply}")
                # Pacing matters: QEMU's PS/2 mouse drops a notch whose
                # press/release pair lands inside one emulated packet interval,
                # which made a 3-notch burst deliver as one.
                time.sleep(0.05)

    def _input(self, events: list[dict]) -> None:
        reply = self._command({
            "execute": "input-send-event",
            "arguments": {"events": events},
        })
        if "return" not in reply:
            raise HarnessError(f"QMP input-send-event refused: {reply}")

    def rel(self, dx: int, dy: int) -> None:
        """Relative pointer motion (PS/2 mouse path)."""
        events = []
        if dx:
            events.append({"type": "rel", "data": {"axis": "x", "value": int(dx)}})
        if dy:
            events.append({"type": "rel", "data": {"axis": "y", "value": int(dy)}})
        if events:
            self._input(events)

    def button(self, button: str, down: bool) -> None:
        self._input([{"type": "btn", "data": {"down": bool(down), "button": button}}])

    def key(self, key: str) -> None:
        """Press one QKeyCode (e.g. ``f10``, ``esc``, ``a``) via QMP send-key."""
        reply = self._command({
            "execute": "send-key",
            "arguments": {"keys": [{"type": "qcode", "data": key}], "hold-time": 50},
        })
        if "return" not in reply:
            raise HarnessError(f"QMP send-key refused: {reply}")

    def keys(self, keys: list[str]) -> None:
        """Press a QKeyCode chord (e.g. ``["shift", "bracket_left"]`` -> ``{``).

        Needed because the HMP monitor client (tools/qemu_shot.KEY_NAMES) has no
        mapping for ``{``/``}``, and its ``send_key`` only accepts one-character
        or named keys — the launch-target placeholder needs the shifted brackets.
        """
        reply = self._command({
            "execute": "send-key",
            "arguments": {
                "keys": [{"type": "qcode", "data": key} for key in keys],
                "hold-time": 50,
            },
        })
        if "return" not in reply:
            raise HarnessError(f"QMP send-key refused: {reply}")

    def release_modifiers(self) -> None:
        """Force key-up for Ctrl/Shift/Alt after a chord.

        QMP `send-key` holds a chord and releases it on a timer; under TCG load
        the release can be lost or reordered relative to HMP `sendkey`
        characters (two monitor paths into one emulated keyboard). A stuck Ctrl
        turns a later `c` into the terminal's ^C: the kernel's PS/2 tracker
        sends SIGINT to the *foreground* group, which killed the real Files
        client right after its window appeared (serial:
        `[signal] pid=9 sig=2 tick-delivered default-terminate`). An explicit
        key-up plus a settle makes the modifier state deterministic before the
        harness types a command line.
        """
        # SETTLE FIRST. QMP `send-key` presses the chord and releases it from a
        # hold-timer in QEMU's main loop; a modifier reset sent immediately after
        # the command can be delivered BEFORE the chord's own key events. That
        # cleared Ctrl before `T` arrived (`mods=0x4` at T instead of 0x6) and the
        # compositor hotkey never fired. 0.5 s is well past the 50 ms hold.
        time.sleep(0.5)
        # A bare key-up is not enough: QEMU skips a break event for a key it
        # already considers released, so a break the GUEST missed (PS/2 packet
        # loss) stays missed. A full tap (make + break) forces both edges through
        # QEMU and clears the guest's modifier state. Alt is sent up only: a
        # synthetic Alt tap opens the compositor launcher and would cover the
        # desktop under test; a stuck Alt does not turn a `c` into ^C.
        for qcode in ("ctrl", "shift"):
            for down in (True, False):
                self._input([{
                    "type": "key",
                    "data": {"down": down,
                             "key": {"type": "qcode", "data": qcode}},
                }])
                time.sleep(0.03)
        self._input([{
            "type": "key",
            "data": {"down": False, "key": {"type": "qcode", "data": "alt"}},
        }])
        time.sleep(0.5)

    def close(self) -> None:
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None


class QemuShotKeyboard:
    """Monitor client for the `usb` mode, backed by `tools/qemu_shot.py`.

    WHY NOT `Keyboard`: the USB acceptance scenario needs a little more than
    `sendkey` — it captures the framebuffer as evidence and wants every monitor
    command validated, and both are what `qemu_shot.Monitor` already does (it is
    also the client the docs point users at). Growing a second copy of the
    protocol here would be the thing the repo keeps deleting. This adapter only
    exposes the surface the shared helpers use (`key`/`text`, so `wait_for_shell`
    can take it) and translates qemu_shot's `SystemExit` into `HarnessError`, so a
    dead monitor is reported as a harness failure with the run's own summary
    instead of escaping through the top level.

    ONE CLIENT AT A TIME: QEMU's monitor chardev answers one connection; the
    harness's own `Keyboard` is not used in this mode for that reason.
    """

    def __init__(self, monitor_path: pathlib.Path, key_delay: float = 0.15) -> None:
        self.path = monitor_path
        self.key_delay = key_delay
        self.mon: qemu_shot.Monitor | None = None

    def connect(self, timeout: float = 120.0) -> None:
        try:
            self.mon = qemu_shot.Monitor(str(self.path), timeout=timeout)
        except SystemExit as exc:
            raise HarnessError(f"QEMU monitor unreachable ({self.path}): {exc}") from exc

    def _guard(self, what: str, call, *args, **kwargs):
        if self.mon is None:
            raise HarnessError("QEMU monitor not connected")
        try:
            return call(*args, **kwargs)
        except SystemExit as exc:
            raise HarnessError(f"QEMU monitor command failed ({what}): {exc}") from exc

    def key(self, name: str, delay: float | None = None) -> None:
        """Press one named QEMU key (`down`, `ret`, `esc`, or a single character)."""
        self._guard("sendkey", self.mon.send_key, name,
                    delay=self.key_delay if delay is None else delay)

    def text(self, text: str) -> None:
        """Type text one `sendkey` per character."""
        self._guard("sendkey", self.mon.send_keys, text, delay=self.key_delay)

    def screenshot(self, path: pathlib.Path) -> None:
        self._guard("screendump", self.mon.screendump, pathlib.Path(path))

    def screenshot_raw(self, path: pathlib.Path) -> None:
        """Capture the framebuffer as binary PPM (raw RGB) for pixel assertions.

        The PNG path above is the human evidence; comparing two PNGs byte-wise
        cannot tell an overlay from a moved cursor (the cursor alone changed
        ~250 pixels and produced a false PASS). PPM is header + raw RGB, so a
        count of changed pixels inside the selection area is exact.
        """
        if self.mon is None:
            raise HarnessError("QEMU monitor not connected")
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_name(f".{path.name}.qemu_shot.tmp")
        if tmp.exists():
            tmp.unlink()
        cmd = f"screendump {tmp} -f ppm"
        reply = self._guard("screendump ppm", self.mon.command, cmd)
        qemu_shot.Monitor._check(reply, cmd)
        deadline = time.time() + 20
        while time.time() < deadline:
            if tmp.exists() and tmp.stat().st_size > 0:
                time.sleep(0.2)  # let QEMU finish flushing the file
                tmp.replace(path)
                return
            time.sleep(0.2)
        raise HarnessError(f"screendump ppm produced no file at {path}")

    def close(self) -> None:
        if self.mon is not None:
            self.mon.close()
            self.mon = None


def ppm_rgb(path: pathlib.Path) -> tuple[int, int, bytes]:
    """Decode a binary PPM (P6) framebuffer dump into raw RGB bytes."""
    data = path.read_bytes()
    match = re.match(rb"P6\s+(\d+)\s+(\d+)\s+(\d+)\s", data)
    if not match:
        raise HarnessError(f"{path}: not a P6 PPM dump")
    width, height, maxval = (int(v) for v in match.groups())
    body = data[match.end():]
    if maxval != 255 or len(body) < width * height * 3:
        raise HarnessError(f"{path}: unsupported PPM maxval/truncated body")
    return width, height, body[: width * height * 3]


def ppm_changed_inside(a: pathlib.Path, b: pathlib.Path,
                       x0: int, y0: int, x1: int, y1: int) -> int:
    """Count changed pixels in a rectangle of two same-size PPM dumps."""
    wa, ha, ra = ppm_rgb(a)
    wb, hb, rb = ppm_rgb(b)
    if (wa, ha) != (wb, hb):
        raise HarnessError(f"PPM size mismatch: {wa}x{ha} vs {wb}x{hb}")
    x0, y0 = max(0, x0), max(0, y0)
    x1, y1 = min(wa, x1), min(ha, y1)
    changed = 0
    for y in range(y0, y1):
        row = y * wa * 3
        for x in range(x0, x1):
            off = row + x * 3
            if ra[off:off + 3] != rb[off:off + 3]:
                changed += 1
    return changed


# ───────────────────────── serial waiting ─────────────────────────


def wait_for(guest: Guest, patterns, timeout: float, *, tick: float = 1.5,
             on_tick=None, label: str = "marker", start: int = 0) -> str | None:
    """Poll the serial log until one of `patterns` matches (returns it) or the
    timeout expires (returns None). Fails fast when QEMU exits (a panic/abort
    stops the log growing, so waiting out the full timeout would just waste it).
    ``start`` ignores earlier evidence when a command repeats the same marker."""
    deadline = time.time() + timeout
    compiled = [re.compile(p) for p in patterns]
    while time.time() < deadline:
        text = guest.serial()[start:]
        for pat in compiled:
            if pat.search(text):
                return pat.pattern
        if guest.proc is not None and not guest.alive():
            time.sleep(1.0)  # let the last buffered bytes land
            text = guest.serial()[start:]
            for pat in compiled:
                if pat.search(text):
                    return pat.pattern
            raise HarnessError(
                f"QEMU exited (rc={guest.returncode()}) before the {label} appeared; "
                f"serial tail:\n{tail(text)}")
        if on_tick is not None:
            on_tick(text)
        time.sleep(tick)
    return None


def wait_for_shell(guest: Guest, kb: Keyboard, a, boot_timeout: float) -> bool:
    """Get to the interactive shell prompt: answer the first-boot provisioning
    question when it appears, then wait for the banner/prompt."""
    deadline = time.time() + boot_timeout
    answered = False
    while time.time() < deadline:
        text = guest.serial()
        if PROVISION_MARK in text and not answered:
            answered = True
            key = {"skip": "n", "yes": "y", "ask": "ret"}.get(a.provision, "ret")
            log(f"provisioning prompt seen; answering '{key}' "
                f"({'skip the python3 download' if key == 'n' else 'install in the background'})")
            kb.key(key)
        if SHELL_MARK in text or SHELL_PROMPT in text:
            return True
        if guest.proc is not None and not guest.alive():
            raise HarnessError(f"QEMU exited (rc={guest.returncode()}) before the shell "
                               f"prompt; serial tail:\n{tail(guest.serial())}")
        time.sleep(1.5)
    return False


# ───────────────────────── background mirror ─────────────────────────


def port_free(port: int) -> bool:
    s = socket.socket()
    s.settimeout(0.5)
    try:
        s.connect(("127.0.0.1", port))
        return False
    except OSError:
        return True
    finally:
        s.close()


class Mirror:
    """`tools/mini_repo.py serve|bigindex` as a child process, with an HTTP
    readiness probe (a fixed `sleep 2` is what made the PowerShell harnesses
    flaky)."""

    def __init__(self, args: list[str], port: int, out_log: pathlib.Path) -> None:
        self.args = args
        self.port = port
        self.out_log = out_log
        self.proc: subprocess.Popen | None = None
        self._fh = None

    def start(self, ready_path: str = "/dists/stable/main/binary-amd64/Packages.gz",
              timeout: float = 180.0) -> None:
        if not port_free(self.port):
            raise SetupError(
                f"TCP port {self.port} is already in use: another e2e run (possibly in a "
                f"different worktree — see {DEFAULT_LOCK_PATH}) or a stray "
                f"`mini_repo.py serve` holds it. Stop it and retry: the guest's in-kernel "
                f"URL is hard-coded to http://10.0.2.2:{self.port}")
        self.out_log.parent.mkdir(parents=True, exist_ok=True)
        self._fh = open(self.out_log, "wb")
        cmd = [sys.executable, str(TOOLS / "mini_repo.py")] + self.args
        log("$ " + " ".join(cmd))
        self.proc = subprocess.Popen(cmd, cwd=ROOT, stdout=self._fh, stderr=self._fh)
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise HarnessError(f"mini_repo.py exited ({self.proc.returncode}); log:\n"
                                   f"{read_text(self.out_log)[-2000:]}")
            try:
                s = socket.socket()
                s.settimeout(2.0)
                s.connect(("127.0.0.1", self.port))
                s.sendall(f"GET {ready_path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n".encode())
                data = s.recv(64)
                s.close()
                if b"200" in data.split(b"\r\n", 1)[0]:
                    log(f"mirror ready on 127.0.0.1:{self.port} ({ready_path})")
                    return
            except OSError:
                pass
            time.sleep(0.5)
        raise HarnessError(f"mirror did not become ready on port {self.port} within "
                           f"{timeout:.0f}s")

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self._fh is not None:
            self._fh.close()
            self._fh = None


class OneShotServer:
    """A TCP server that answers once and closes **in the same burst**.

    WHY THIS EXISTS. slirp hands the guest the reply and the FIN together, so the
    kernel-side socket goes SYN-SENT → ESTABLISHED → CLOSE-WAIT inside a single
    poll pass. Any code that waits for `state == Established` (rather than "the
    handshake happened") never observes the window and fails the connect with a
    timeout, throwing away a peer that had already answered. That was a real bug
    in `sys_connect_tcp` and in the shell's `nc`; this server is the smallest
    deterministic reproduction of the shape, and it is not synthetic — an
    HTTP/1.0 `Connection: close` peer behaves exactly like this.
    """

    def __init__(self, port: int, payload: bytes, out_log: pathlib.Path) -> None:
        self.port = port
        self.payload = payload
        self.out_log = out_log
        self.srv: socket.socket | None = None
        self.thread: threading.Thread | None = None
        self.accepted = 0
        self.error: str | None = None
        self._stop = threading.Event()

    def start(self) -> None:
        if not port_free(self.port):
            raise SetupError(
                f"TCP port {self.port} is already in use; the guest reaches the host "
                f"as 10.0.2.2:{self.port}, so a stale listener would silently "
                f"answer this test. Stop it and retry.")
        self.srv = socket.socket()
        self.srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.srv.bind(("0.0.0.0", self.port))
        self.srv.listen(4)
        self.srv.settimeout(0.5)
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()
        log(f"one-shot TCP server listening on 0.0.0.0:{self.port}")

    def _serve(self) -> None:
        assert self.srv is not None
        while not self._stop.is_set():
            try:
                conn, _peer = self.srv.accept()
            except socket.timeout:
                continue
            except OSError as exc:
                self.error = str(exc)
                return
            self.accepted += 1
            try:
                # Reply and close immediately: the payload and the FIN leave in
                # one write+close, which is what puts the peer into CLOSE-WAIT.
                conn.sendall(self.payload)
                conn.close()
                self._log(f"accept #{self.accepted}: sent {len(self.payload)}B and closed")
            except OSError as exc:
                self._log(f"accept #{self.accepted}: send failed: {exc}")

    def _log(self, line: str) -> None:
        self.out_log.parent.mkdir(parents=True, exist_ok=True)
        with open(self.out_log, "a") as fh:
            fh.write(line + "\n")

    def stop(self) -> None:
        self._stop.set()
        if self.thread is not None:
            self.thread.join(timeout=5)
        if self.srv is not None:
            try:
                self.srv.close()
            except OSError:
                pass
            self.srv = None


# ───────────────────────── the harness ─────────────────────────


class Harness:
    def __init__(self, a: argparse.Namespace, mode: str) -> None:
        self.a = a
        self.mode = mode
        d = MODE_DEFAULTS.get(mode, {"timeout": 300.0, "serial": f"serial_{mode}.log"})
        self.timeout = a.timeout if a.timeout is not None else d["timeout"]
        self.serial_log = pathlib.Path(a.serial_log) if a.serial_log else ROOT / d["serial"]
        if not self.serial_log.is_absolute():
            self.serial_log = ROOT / self.serial_log
        self.monitor = CACHE / f"e2e_{mode.replace('-', '_')}_monitor.sock"
        # QMP exists for input the HMP monitor cannot express: `sendkey` types
        # keys, but a mouse wheel is a relative axis event that only the QMP
        # `input-send-event` command carries. One socket per run, like the monitor.
        self.qmp_path = CACHE / f"e2e_{mode.replace('-', '_')}_qmp.sock"
        self.qmp: "QmpClient | None" = None
        self.qemu_stderr = CACHE / f"e2e_{mode.replace('-', '_')}_qemu_stderr.log"
        self.qemu_log = ROOT / f"qemu_{mode.replace('-', '_')}_debug.log"
        self.mirror_out = CACHE / f"e2e_{mode.replace('-', '_')}_mirror.log"
        self.json_path = (pathlib.Path(a.json) if a.json
                          else CACHE / f"e2e_{mode.replace('-', '_')}_summary.json")
        self.stage_dir = pathlib.Path(a.stage_dir) if a.stage_dir else ROOT / "iso_root"
        if not self.stage_dir.is_absolute():
            self.stage_dir = ROOT / self.stage_dir
        self.features: list[str] = []
        self.elf: pathlib.Path | None = None
        self.elf_sha = ""
        self.guest: Guest | None = None
        self.kb: Keyboard | None = None
        self.mirror: Mirror | None = None
        self.artifacts = Artifacts(keep=a.keep_artifacts)
        self.mini_repo_snapshot = TreeSnapshot(MINI_REPO, MINI_REPO_BACKUP)
        # Per-run private NVRAM: firmware must never inherit boot state.
        self.run_dir = CACHE / f"e2e_run_{mode.replace('-', '_')}_{os.getpid()}"
        if mode in ("opencode", "rustc") and not a.stage_dir:
            self.stage_dir = self.run_dir / "esp"
        self.vars_path = self.run_dir / "OVMF_VARS.fd"
        self.tag: str | None = None
        self.boot_patch: dict | None = None
        self.boot_record: dict | None = None
        self.ovmf_args: list[str] = []
        self.started_at = time.time()
        self.checks: list[dict] = []
        self.metrics: dict = {}
        self.extra_evidence: list[str] = list(a.extra_wait or [])

    # ── checks / report ──
    def check(self, label: str, ok: bool, evidence: str = "") -> bool:
        self.checks.append({"label": label, "status": "passed" if ok else "failed",
                            "evidence": evidence})
        colour = "\033[32m" if ok else "\033[31m"
        print(f"  {colour}{'PASS' if ok else 'FAIL'}\033[0m  {label}"
              + (f": {evidence}" if evidence else ""), flush=True)
        return ok

    def info_check(self, label: str, evidence: str) -> None:
        """A check that ran but could not be decided (e.g. pre-BOOTID kernel):
        recorded as `unverified` — never as green — so a summary reader sees it."""
        self.checks.append({"label": label, "status": "unverified", "evidence": evidence})
        print(f"  \033[33mWARN\033[0m  {label}: {evidence}", flush=True)

    def verify_boot(self) -> None:
        """Post-run boot-identity gate. Called before the report is written."""
        text = self.guest.serial() if self.guest else ""
        info = boot_integrity(text, self.tag)
        self.boot_record = info
        if info["level"] == "verified":
            self.check("guest booted the staged image (BOOTID)", True, info["detail"])
        elif info["level"] == "fail":
            raise BootIdentityError(info["detail"])
        else:
            msg = info["detail"]
            if self.a.require_boot_proof:
                raise BootIdentityError(msg + " (--require-boot-proof)")
            warn("BOOT IDENTITY UNVERIFIED: " + msg)
            self.info_check("guest booted the staged image (BOOTID)", msg + " (see docs)")

    def evidence_lines(self) -> list[str]:
        patterns = self.a.evidence_regex or list(MODE_EVIDENCE.get(self.mode, ()))
        if not patterns:
            return []
        rx = re.compile("|".join(f"(?:{p})" for p in patterns))
        seen, out = set(), []
        for line in self.guest.serial().splitlines() if self.guest else []:
            if rx.search(line) and line.strip() and line not in seen:
                seen.add(line)
                out.append(line.rstrip())
        return out

    def write_summary(self, verdict: str, exit_code: int) -> None:
        self.json_path.parent.mkdir(parents=True, exist_ok=True)
        summary = {
            "mode": self.mode,
            "verdict": verdict,
            "exit_code": exit_code,
            "features": self.features,
            "profile": "debug" if self.a.debug else "release",
            "timeout_s": self.timeout,
            "duration_s": round(time.time() - self.started_at, 1),
            "serial_log": str(self.serial_log),
            "qemu_returncode": self.guest.returncode() if self.guest else None,
            "elf": str(self.elf) if self.elf else None,
            "elf_sha256": self.elf_sha,
            "boot": self.boot_record,
            "boot_patch": self.boot_patch,
            "git_head": git_head(),
            "checks": self.checks,
            "metrics": self.metrics,
            "evidence": self.evidence_lines()[:400],
        }
        self.json_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")

    def print_report(self, verdict: str) -> None:
        print("\n================ SERIAL EVIDENCE (filtered) ================", flush=True)
        lines = self.evidence_lines()
        limit = self.a.evidence_limit
        for line in lines[:limit]:
            print(line)
        if len(lines) > limit:
            print(f"... ({len(lines) - limit} more lines; full log: {self.serial_log})")
        print("\n================ RESULT ================", flush=True)
        print(f"mode        : {self.mode}")
        print(f"verdict     : {verdict}")
        print(f"serial log  : {self.serial_log}")
        print(f"summary json: {self.json_path}")
        print(f"duration    : {time.time() - self.started_at:.1f} s")
        for key, value in self.metrics.items():
            print(f"{key:<11} : {value}")
        if self.boot_record is not None:
            print(f"boot identity: {self.boot_record['level']}"
                  + (f" (tag {self.boot_record['tag_expected']})"
                     if self.boot_record.get("tag_expected")
                     else " (no BOOTID support in the staged kernel)"))
            print(f"  {self.boot_record['detail']}")

    # ── lifecycle ──
    def build_and_stage(self) -> None:
        a = self.a
        required = list(MODE_REQUIRED_FEATURES.get(self.mode, []))
        if self.mode == "bigindex" and a.in_ram:
            required.append("lx_bigindex_inram")
        extra = [f.strip() for f in (a.features or "").split(",") if f.strip()]
        seen, self.features = set(), []
        for f in required + extra:
            if f not in seen:
                seen.add(f)
                self.features.append(f)
        log(f"building kernel ({'debug' if a.debug else 'release'}"
            + (f", features: {','.join(self.features)}" if self.features else "") + ")")
        self.elf = build_driver.build("debug" if a.debug else "release",
                                     ",".join(self.features))
        log(f"linked: {self.elf} ({self.elf.stat().st_size} bytes)")
        self.elf_sha = sha256_file(self.elf)
        log(f"elf sha256: {self.elf_sha}")
        # Back up what staging overwrites, BEFORE overwriting it.
        profile = "debug" if a.debug else "release"
        self.artifacts.backup([self.stage_dir / "pagh.elf",
                               ROOT / "target" / TARGET / profile / "pagh.elf"])
        stage_iso_root(self.elf, self.stage_dir, a.limine_dir)
        # Boot-identity: patch ONLY the staged copy, never the build artifact.
        tag = make_boot_tag(self.elf_sha)
        self.boot_patch = patch_boot_tag(self.stage_dir / "pagh.elf", tag)
        if self.boot_patch.get("patched"):
            self.tag = self.boot_patch["tag"]
            log(f"boot tag {self.tag} patched into the staged ELF at file offset "
                f"{self.boot_patch['offset']} (inside a PT_LOAD segment; "
                f"{self.boot_patch['diff_bytes']} bytes changed, size "
                f"{self.boot_patch['size_before']}->{self.boot_patch['size_after']}, "
                f"sha256 {self.boot_patch['sha256_before'][:16]}->"
                f"{self.boot_patch['sha256_after'][:16]})")
        else:
            warn("BOOT IDENTITY UNVERIFIED: " + self.boot_patch.get("reason", "no reason")
                 + " — a green verdict from this run does NOT prove which image the guest ran; "
                   "apply tools/e2e_bootid_kernel.patch and re-run")

    def boot(self, *, net: bool = True, need_keyboard: bool = False,
             usb_hid: bool = False, rndis: bool = False,
             usb_storage_disk: pathlib.Path | None = None,
             disk: pathlib.Path | None = None) -> None:
        """Start one headless QEMU instance.

        `usb_hid=True` attaches the device set the USB-input scenario needs — an
        emulated xHCI controller with a USB keyboard and mouse on it; the kernel
        drives that controller itself. PS/2 is still emulated by the q35 machine
        and cannot be removed, so the mode proves the USB path with the xHCI HID
        report counters, not with an absence of PS/2.

        `disk` overrides the data image (`prepare_disk` is skipped): the `usb`
        mode supplies its own deterministic MBR-partitioned image so the boot
        menu always has a row to drive.
        """
        a = self.a
        if not shutil.which("qemu-system-x86_64"):
            raise SetupError("qemu-system-x86_64 not found in PATH")
        disk = (pathlib.Path(disk) if disk is not None
                else prepare_disk(a.disk, a.reuse_scratch_disk))
        self.run_dir.mkdir(parents=True, exist_ok=True)
        _, ovmf_args = resolve_ovmf(a.ovmf, self.vars_path)
        self.ovmf_args = [str(arg) for arg in ovmf_args]
        argv = ["qemu-system-x86_64", "-cpu", a.cpu, "-m", a.memory]
        if getattr(a, "accel", None):
            argv += ["-accel", a.accel]
        argv += ovmf_args
        # An explicit EDID preferred mode makes a geometry run resolution-explicit:
        # Limine picks it, so `--vga 1280x720` gives the guest a real 16:9
        # framebuffer (and `/dev/fb0` reports it) instead of QEMU's 1280x800.
        vga = getattr(a, "vga", "")
        if vga:
            mode = re.fullmatch(r"(\d+)x(\d+)", vga.strip().lower())
            if not mode:
                raise SetupError(f"--vga expects WxH (e.g. 1280x720), got {vga!r}")
            argv += ["-device",
                     f"VGA,edid=on,xres={mode.group(1)},yres={mode.group(2)}"]
        # NVMe is opt-in: the normal path stays virtio-blk (fast under TCG and
        # what the image layout is sized for), while `--nvme` exercises the
        # driver's PRP-list/queue-depth data path in the same harness.
        data_device = ("nvme,drive=hd0,serial=pagh0001" if getattr(a, "nvme", False)
                       else "virtio-blk-pci,drive=hd0")
        esp = f"file=fat:rw:{self.stage_dir},format=raw"
        if self.mode in ("opencode", "rustc"):
            # При повторной загрузке с vvfat под нагрузкой может зависнуть OVMF/Limine.
            esp = f"file={self.run_dir / 'esp.img'},format=raw,snapshot=on"
        if self.mode == "rustc":
            # OVMF can stall for minutes reading the kernel via emulated IDE.
            # Keep the ESP on a separate SCSI bus: Pagh attaches the first
            # virtio-blk device, which must remain the writable ext2 disk.
            argv += ["-device", "virtio-scsi-pci,id=scsi", "-drive", f"if=none,id=esp,{esp}",
                     "-device", "scsi-hd,drive=esp,bootindex=1"]
        else:
            argv += ["-drive", esp]
        argv += ["-drive", f"file={disk},format=raw,if=none,id=hd0",
                 "-device", data_device]
        if usb_hid:
            # Physical-machine shape: a controller the kernel owns, with the two
            # boot-protocol HID devices a keyboard and a mouse present. QEMU's
            # `sendkey` (and the monitor generally) then feeds the emulated USB
            # devices; the boot menu polls the controller synchronously because it
            # runs before interrupts are enabled.
            argv += ["-device", "qemu-xhci,id=xhci",
                     "-device", "usb-kbd,bus=xhci.0",
                     "-device", "usb-mouse,bus=xhci.0"]
        if rndis:
            # Only the USB path: no e1000, so a green run cannot be explained by
            # the Intel NIC. `msos-desc=on` is QEMU's default and selects the
            # RNDIS configuration (bConfigurationValue 2) rather than CDC ECM.
            argv += ["-device", "qemu-xhci,id=xhci",
                     "-netdev", "user,id=net0",
                     "-device", "usb-net,netdev=net0,bus=xhci.0,msos-desc=on"]
        elif net:
            # QEMU user-net: the guest reaches a host-side mirror on 10.0.2.2:8000
            # and, for the live mode, the outside world.
            argv += ["-netdev", "user,id=net0", "-device", "e1000,netdev=net0"]
        elif self.mode in ("opencode", "rustc"):
            # Без -nic none QEMU создаёт сетевой адаптер даже при net=False.
            argv += ["-nic", "none"]
        if usb_storage_disk is not None:
            # A real QEMU USB mass-storage block device, attached through the
            # kernel-owned xHCI controller. The generated image is never backed
            # by the host's physical block devices or developer disk.img.
            if not any(token.startswith("qemu-xhci") for token in argv):
                argv += ["-device", "qemu-xhci,id=xhci"]
            argv += ["-drive", f"file={usb_storage_disk},format=raw,if=none,id=usbdrive",
                     "-device", "usb-storage,bus=xhci.0,drive=usbdrive"]
        if a.rtc:
            # Guest-visible wall clock. Needed for the negative TLS clock-gate case:
            # `--rtc base=2020-01-01` boots before the committed certificate's
            # validity window, which must make the fail-closed verifier refuse.
            argv += ["-rtc", a.rtc]
        try:
            self.qmp_path.unlink()
        except FileNotFoundError:
            pass
        argv += ["-serial", f"file:{self.serial_log}",
                 "-monitor", f"unix:{self.monitor},server,nowait",
                 "-qmp", f"unix:{self.qmp_path},server,nowait",
                 "-display", "none", "-no-reboot",
                 "-d", "guest_errors", "-D", str(self.qemu_log)]
        self.guest = Guest(argv, self.serial_log, self.monitor, self.qemu_stderr)
        self.boot_record = None  # a previous VM's BOOTID cannot prove this boot
        self.guest.start()
        if need_keyboard:
            self.kb = Keyboard(self.monitor, a.key_delay)
            self.kb.connect()

    def cleanup(self, keep: bool | None = None) -> None:
        keep = self.a.keep_artifacts if keep is None else keep
        if self.mirror is not None:
            self.mirror.stop()
        if self.kb is not None:
            self.kb.close()
        if self.qmp is not None:
            self.qmp.close()
            self.qmp = None
        if self.guest is not None:
            self.guest.stop()
        if self.run_dir.is_dir():
            shutil.rmtree(self.run_dir, ignore_errors=True)  # NVRAM never survives a run
        self.mini_repo_snapshot.restore()
        if not keep:
            restored = self.artifacts.restore()
            if restored:
                log("restored default artifacts: " + ", ".join(restored))
        elif self.artifacts.active:
            warn("--keep-artifacts: the feature ELF is left in place; "
                 "run 'python3 tools/e2e.py restore' to put the default ELF back")

    def mirror_start(self, args: list[str], port: int,
                     ready_path: str | None = None) -> None:
        self.mirror = Mirror(args, port, self.mirror_out)
        if ready_path is None:
            self.mirror.start()
        else:
            self.mirror.start(ready_path=ready_path)


# ───────────────────────── modes ─────────────────────────


def mode_selftest(h: Harness) -> tuple[str, int]:
    """Run the in-guest `selftest` shell command and collect PASS/FAIL.

    This is the check the PowerShell harnesses never covered: the kernel's
    in-QEMU self-test suite (`src/test.rs`, 60+ routines) is only reachable from
    the interactive shell, and the suite's machine-readable verdict is
    `SELFTEST SUMMARY: <n> routines, <m> failed checks`."""
    a = h.a
    h.boot(need_keyboard=True)
    assert h.kb is not None and h.guest is not None
    if not wait_for_shell(h.guest, h.kb, a, a.boot_timeout):
        raise HarnessError(f"the shell prompt never appeared within {a.boot_timeout:.0f}s; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    log("shell prompt reached; typing the selftest command")
    commands = a.cmd or ["selftest"]
    for cmd in commands:
        h.kb.text(cmd)
        h.kb.key("ret")
    pattern = wait_for(h.guest, [r"SELFTEST SUMMARY: (\d+) routines, (\d+) failed checks"],
                       h.timeout, label="selftest summary")
    text = h.guest.serial()
    summary = regex_first(r"SELFTEST SUMMARY: \d+ routines, \d+ failed checks", text)
    m = re.search(r"SELFTEST SUMMARY: (\d+) routines, (\d+) failed checks", text)
    routines = int(m.group(1)) if m else 0
    failed = int(m.group(2)) if m else -1
    h.metrics["routines"] = routines
    h.metrics["failed"] = failed
    h.metrics["ok lines"] = len(re.findall(r"^ok\s", text, re.M))
    ok = h.check("in-guest `selftest` produced a summary", bool(pattern or summary),
                 summary or "no SELFTEST SUMMARY line")
    ok &= h.check("0 failed checks", failed == 0, f"{failed} failed" if failed >= 0 else "unknown")
    extras = re.findall(r"^FAIL.*$", text, re.M)
    ok &= h.check("no FAIL lines on serial", not extras,
                  extras[0] if extras else "none")
    for pattern_extra in a.expect or []:
        found = re.search(pattern_extra, text)
        ok &= h.check(f"expected /{pattern_extra}/", bool(found),
                      found.group(0).strip() if found else "not found")
    # The in-kernel suite has its own summary, but an `lx_selftest` build runs a
    # SEPARATE LXSELFTEST harness whose failures only appear as
    # `[ERROR] LXSELFTEST <case> FAIL ...` lines. Without this check a run with a
    # failing LXSELFTEST case still reported PASS (observed in t10: `getcwd FAIL`
    # slipped through) — exactly the false-green class this harness must not emit.
    lx_fails = re.findall(r"LXSELFTEST \S+ FAIL[^\r\n]*", text)
    ok &= h.check("no LXSELFTEST case failures", not lx_fails,
                  lx_fails[0] if lx_fails else "none")
    # `/dev/vtinput` ABI: во время self-test kernel-cli пишет команду в
    # `/dev/vtinput`; после возврата shell обязан выполнить её обычным путём
    # (set-1 scancodes → line editor → echo). Строка вывода `vtinput-ok`
    # отличается от эха набранной команды (`echo vtinput-ok`) и доказывает, что
    # ввод реально дошёл до shell, а не только до очереди драйвера.
    vt_marker = wait_for(h.guest, [r"(?:^|\n)vtinput-ok\r?\n"], 15,
                         label="vtinput shell reaction")
    ok &= h.check(
        "vtinput bytes reached the shell (echo ran after selftest)",
        bool(vt_marker), vt_marker or "vtinput-ok output line not observed")
    for extra in h.extra_evidence:
        found = re.search(extra, text)
        h.check(f"extra marker /{extra}/ (best effort)", bool(found),
                found.group(0).strip() if found else "not observed")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def ppkg_if_check_errors(text: str) -> list[str]:
    """Validate every observed IfStage boundary and require both operations.

    Match apt.rs's begin/end formats, including repeated stages/operations from
    the trust-chain cases. A later PASS must never hide an earlier bad boundary.
    Short individual stages need not advance ticks; each total operation must.
    """
    errors: list[str] = []
    pending: dict[tuple[str, str], int] = {}
    totals: set[str] = set()
    pattern = re.compile(
        r"PPKG_IF_CHECK cmd=(update|install) stage=(\w+) "
        r"boundary=(begin|end) if=(true|false) ticks=(\d+)"
        r"(?: ticks_advanced=(true|false) status=(\w+))?")
    for line in text.splitlines():
        if "PPKG_IF_CHECK" not in line:
            continue
        marker = line[line.index("PPKG_IF_CHECK"):].strip()
        match = pattern.fullmatch(marker)
        if match is None:
            errors.append(f"malformed marker: {marker}")
            continue
        cmd, stage, boundary, enabled, ticks, advanced, status = match.groups()
        key = (cmd, stage)
        if enabled != "true":
            errors.append(f"IF disabled: {marker}")
        if boundary == "begin":
            if advanced is not None or status is not None:
                errors.append(f"unexpected end fields on begin: {marker}")
            pending[key] = pending.get(key, 0) + 1
            continue
        if status != "PASS" or advanced is None:
            errors.append(f"end requires status=PASS and ticks_advanced: {marker}")
        if pending.get(key, 0) == 0:
            errors.append(f"end without begin: {marker}")
        else:
            pending[key] -= 1
        if stage == f"{cmd}_total":
            totals.add(cmd)
            if advanced != "true":
                errors.append(f"total requires ticks_advanced=true: {marker}")
    for (cmd, stage), count in pending.items():
        if count:
            errors.append(f"cmd={cmd} stage={stage}: {count} begin marker(s) without end")
    for cmd in ("update", "install"):
        if cmd not in totals:
            errors.append(f"missing cmd={cmd} stage={cmd}_total boundary=end")
    return errors


def mode_local_mirror(h: Harness) -> tuple[str, int]:
    """Deterministic local-mirror apt E2E (port of e2e_local_mirror.ps1)."""
    a = h.a
    if a.port != 8000:
        warn(f"--port {a.port}: the in-guest harness hard-codes http://10.0.2.2:8000, "
             f"so a non-default port can only work for a mirror on 8000")
    h.mini_repo_snapshot.take()
    run_checked([sys.executable, str(TOOLS / "mini_repo.py"), "build"], "mini_repo build")
    h.boot()
    assert h.guest is not None
    h.mirror_start(["serve", str(a.port)], a.port)
    answered = False

    def on_tick(text: str) -> None:
        nonlocal answered
        if not answered and PROVISION_MARK in text and h.kb is not None:
            answered = True
            h.kb.key("n")
        m = re.findall(r"LXSELFTEST apt_e2e: index loaded \((\d+) packages\)", text)
        if m:
            log(f"... index loaded ({m[-1]} packages)")

    if h.kb is None:  # local-mirror needs no prompt interaction, but a 'n' keeps the
        h.kb = Keyboard(h.monitor, a.key_delay)  # shell from starting a python download
        try:
            h.kb.connect()
        except HarnessError:
            h.kb = None
    found = wait_for(h.guest, [r"LXSELFTEST apt_e2e (?:PASS|FAIL)"], h.timeout,
                     on_tick=on_tick, label="apt_e2e verdict")
    if found:
        time.sleep(a.settle)  # let "hello from apt" land before teardown
    if h.kb is not None:
        h.kb.close()
    text = h.guest.serial()
    idx = re.search(r"LXSELFTEST apt_e2e: index loaded \((\d+) packages\)", text)
    h.metrics["index packages"] = int(idx.group(1)) if idx else "n/a"
    ok = h.check("apt_e2e verdict marker reached", bool(found),
                 regex_first(r"LXSELFTEST apt_e2e (?:PASS|FAIL)[^\r\n]*", text) or "timeout")
    ok &= h.check("index loaded (>0 packages)", bool(idx))
    get = regex_first(r"ppkg: Get http://10\.0\.2\.2(?::\d+)?/\S*Packages\S*", text)
    ok &= h.check("index fetch from the local mirror (R5.2)", bool(get), get or "")
    unpacked = regex_first(r"ppkg: \[\d+/\d+\] Unpacked \S+ \(\d+ files,", text)
    ok &= h.check("install wrote files onto ext2 /mnt", bool(unpacked), unpacked or "")
    ok &= h.check("apt_e2e PASS", bool(re.search(r"LXSELFTEST apt_e2e PASS[^\r\n]*", text)),
                  regex_first(r"LXSELFTEST apt_e2e PASS[^\r\n]*", text) or "no PASS line")
    ok &= h.check("installed static binary ran ('hello from apt')", "hello from apt" in text)
    ok &= h.check("no FAIL marker on serial",
                  not re.search(r"LXSELFTEST apt_e2e FAIL", text))
    if_errors = ppkg_if_check_errors(text)
    ok &= h.check("ppkg update/install IF boundaries and total tick progress",
                  not if_errors, "; ".join(if_errors) if if_errors else
                  "both totals ended; all stages if=true status=PASS; total ticks advanced")
    for extra in h.extra_evidence:
        found_extra = re.search(extra, text)
        h.check(f"extra marker /{extra}/ (best effort)", bool(found_extra),
                found_extra.group(0).strip() if found_extra else "not observed")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_bench(h: Harness) -> tuple[str, int]:
    """apt performance benchmark (`lx_apt_bench`): signed local benchmark repo,
    in-guest two `apt update` rounds + one multi-package `apt install`.

    The mode itself is the **after** regression gate: it requires the streaming
    install to keep `heap_peak_kib` for the large package below
    `--max-heap-kib` (0 disables the bound, for baseline measurements), and it
    asserts the exact `ppkg: timings` phase-line surface exists. The before/after
    numeric comparison lives in the task report; the harness preserves every
    timings line in the serial log this mode prints.
    """
    a = h.a
    cache_root = pathlib.Path(CACHE)
    out = (pathlib.Path(a.bench_out) if a.bench_out
           else cache_root / f"apt_bench_{a.stanzas}_{a.size_mib}")
    out = out.resolve()
    if a.bench_out:
        if not str(out).startswith(str(cache_root.resolve())):
            raise SetupError(f"--bench-out must live under {cache_root}: {out}")
    # Rebuild from scratch so a stale signed index can never be measured.
    if out.exists():
        shutil.rmtree(out)
    run_checked(
        [sys.executable, str(TOOLS / "mini_repo.py"), "bench", str(out),
         "--stanzas", str(a.stanzas), "--size-mib", str(a.size_mib)],
        "mini_repo bench",
    )

    h.boot()
    assert h.guest is not None
    h.mirror_start(["serve-dir", str(out), str(a.port)], a.port,
                   ready_path="/dists/bench/main/binary-amd64/Packages.gz")

    def on_tick(text: str) -> None:
        last = re.findall(r"ppkg: (?:reading package lists[^\r\n]*|index ready[^\r\n]*)", text)
        if last:
            log(f"... {last[-1]}")

    found = wait_for(h.guest, [r"LXSELFTEST apt_bench (?:PASS|FAIL)"], h.timeout,
                     on_tick=on_tick, label="apt_bench verdict")
    text = h.guest.serial()

    timings = re.findall(r"ppkg: timings cmd=(\w+)[^\r\n]*", text)
    full_lines = re.findall(r"ppkg: timings cmd=\w+[^\r\n]*", text)
    for line in full_lines:
        log(f"timing: {line}")
    update_lines = [l for l in full_lines if "cmd=update" in l]
    install_lines = [l for l in full_lines if "cmd=install" in l]
    round_markers = re.findall(
        r"LXSELFTEST apt_bench update round=(\d+) pkgs=(\d+) total_ms=(\d+)", text)
    install_marker = re.search(
        r"LXSELFTEST apt_bench install pkgs=(\d+) total_ms=(\d+)", text)
    payload = regex_first(r"LXSELFTEST apt_bench payload [^\r\n]*", text)
    spool = re.search(
        r"LXSELFTEST apt_bench spool probe_bytes=(\d+) write_ms=(\d+) read_ms=(\d+)", text)
    if spool:
        h.metrics["spool write ms/8MiB"] = spool.group(2)
        h.metrics["spool read ms/8MiB"] = spool.group(3)
    install_line = install_lines[-1] if install_lines else ""
    heap_m = re.search(r"heap_peak_kib=(\d+)", install_line)
    files_m = re.search(r"files=(\d+)", install_line)
    heap_kib = int(heap_m.group(1)) if heap_m else -1
    files = int(files_m.group(1)) if files_m else 0

    h.metrics["stanzas"] = a.stanzas
    h.metrics["size MiB"] = a.size_mib
    h.metrics["update rounds"] = len(update_lines)
    h.metrics["install pkgs"] = install_marker.group(1) if install_marker else "n/a"
    h.metrics["install files"] = files
    h.metrics["install heap KiB"] = heap_kib
    h.metrics["install line"] = install_line
    for m in round_markers:
        h.metrics[f"update r{m[0]} pkgs"] = m[1]
        h.metrics[f"update r{m[0]} ms"] = m[2]

    ok = h.check("apt_bench verdict marker reached", bool(found),
                 regex_first(r"LXSELFTEST apt_bench (?:PASS|FAIL)[^\r\n]*", text)
                 or "timeout")
    ok &= h.check("apt_bench PASS", bool(re.search(r"LXSELFTEST apt_bench PASS", text)),
                  regex_first(r"LXSELFTEST apt_bench PASS[^\r\n]*", text) or "no PASS line")
    ok &= h.check("two ppkg: timings update phase lines", len(update_lines) >= 2,
                  f"{len(update_lines)} update timing line(s)")
    ok &= h.check("one ppkg: timings install phase line", bool(install_lines), install_line)
    ok &= h.check("install timing carries phase fields & heap_peak_kib",
                  heap_kib >= 0 and files > 0, install_line)
    ok &= h.check("install payload verified in guest", bool(payload), payload or "")
    ok &= h.check("temp-file spool cost probe ran", bool(spool),
                  spool.group(0) if spool else "no probe line")
    ok &= h.check("install planned the multi-package transaction",
                  bool(install_marker) and int(install_marker.group(1)) >= 2,
                  install_marker.group(0) if install_marker else "no marker")
    if a.max_heap_kib > 0:
        ok &= h.check(f"install heap_peak_kib <= {a.max_heap_kib} (streaming bound)",
                      heap_kib >= 0 and heap_kib <= a.max_heap_kib,
                      f"heap_peak_kib={heap_kib}")
    ok &= h.check("no FAIL marker on serial",
                  not re.search(r"LXSELFTEST apt_bench FAIL", text))
    for extra in h.extra_evidence:
        found_extra = re.search(extra, text)
        h.check(f"extra marker /{extra}/ (best effort)", bool(found_extra),
                found_extra.group(0).strip() if found_extra else "not observed")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_live_update(h: Harness) -> tuple[str, int]:
    """Live `apt update` against deb.debian.org (port of e2e_live_update.ps1).

    Network-dependent and slow under TCG: the timeout is SOFT (per resolved open
    question Q-A), so a still-progressing run reports partial evidence instead of
    pretending the check failed on its merits. Only an explicit
    `LXSELFTEST live_update PASS` exits 0 unless --allow-partial is given."""
    a = h.a
    h.boot()
    assert h.guest is not None

    def on_tick(text: str) -> None:
        last = re.findall(r"ppkg: reading package lists\.\.\. [^\r\n]*", text)
        if last:
            log(f"... {last[-1]}")

    found = wait_for(h.guest, [r"LXSELFTEST live_update (?:PASS|FAIL)"], h.timeout,
                     on_tick=on_tick, label="live_update verdict")
    text = h.guest.serial()
    progress = re.findall(r"ppkg: reading package lists\.\.\. \S+ / (\d+) pkgs", text)
    seq = [int(p) for p in progress]
    mono = all(seq[i] >= seq[i - 1] for i in range(1, len(seq)))
    terminal = re.search(r"ppkg: index ready - (\d+) packages", text)
    count = re.search(r"LIVE_APT_UPDATE: count=(\d+)", text)
    footprint = re.search(r"Resident_Index_Footprint = (\d+) bytes", text)
    live_pass = bool(re.search(r"LXSELFTEST live_update PASS", text))
    live_fail = regex_first(r"LXSELFTEST live_update FAIL[^\r\n]*", text)
    refusals = re.findall(r"Package_Fetcher\(tls\): stage=verify cause=[^\r\n]*", text)
    h.metrics.update({
        "progress lines": len(progress),
        "parsed pkgs monotonic": mono if progress else "vacuous (none)",
        "index ready": f"{terminal.group(1)} packages" if terminal else "not reached",
        "LIVE_APT_UPDATE count": count.group(1) if count else "not reached",
        "index footprint": f"{footprint.group(1)} bytes" if footprint else "n/a",
        "TLS verifier refusals": len(refusals),
    })
    if refusals:
        log(f"TLS fail-closed path active: x{len(refusals)} refusal(s); first: {refusals[0]}")
    if live_pass:
        ok = h.check("LXSELFTEST live_update PASS", True,
                     regex_first(r"LXSELFTEST live_update PASS[^\r\n]*", text) or "")
        if count:
            ok &= h.check("LIVE_APT_UPDATE count >= 50000", int(count.group(1)) >= 50000,
                          count.group(1))
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    if live_fail:
        h.check("LXSELFTEST live_update PASS", False, live_fail)
        return "FAIL", EXIT_FAIL
    if found is None and (progress or terminal):
        h.check("live update still progressing at the soft timeout (Q-A: acceptable "
                "partial evidence)", True,
                f"{len(progress)} progress lines, "
                f"last={seq[-1] if seq else 'n/a'} pkgs, terminal="
                f"{'yes' if terminal else 'no'}")
        return ("PARTIAL", EXIT_PASS) if a.allow_partial else ("PARTIAL", EXIT_FAIL)
    h.check("LXSELFTEST live_update PASS", False, "no verdict marker and no progress")
    return "INCONCLUSIVE", EXIT_FAIL


def mode_bigindex(h: Harness) -> tuple[str, int]:
    """Big-index apt parse repro/regression (port of e2e_bigindex.ps1).

    Default (regression gate): requires `LXSELFTEST bigindex PASS` and NO
    `[EXC #14]`. `--expect-crash` inverts it into a repro check (exit 0 iff the
    #14 page fault is observed) for issue #17's before/after evidence."""
    a = h.a
    if a.port != 8000:
        warn(f"--port {a.port}: the in-guest harness hard-codes http://10.0.2.2:8000")
    h.mini_repo_snapshot.take()
    h.boot()
    assert h.guest is not None
    h.mirror_start(["bigindex", str(a.stanzas), str(a.port)], a.port)
    found = wait_for(h.guest, [r"EXC #14", r"LXSELFTEST bigindex (?:PASS|FAIL)"],
                     h.timeout, label="bigindex verdict")
    time.sleep(a.settle)
    text = h.guest.serial()
    crash = regex_first(r"EXC #14[^\r\n]*", text)
    passed = regex_first(r"LXSELFTEST bigindex PASS[^\r\n]*", text)
    failed = regex_first(r"LXSELFTEST bigindex FAIL[^\r\n]*", text)
    pkgs = re.findall(r"(\d+) packages", text)
    h.metrics.update({
        "stanzas served": a.stanzas,
        "crash marker": crash or "none",
        "terminal marker": passed or failed or "none",
        "packages parsed": pkgs[-1] if pkgs else "n/a",
        "in-ram variant": bool(a.in_ram),
    })
    if a.expect_crash:
        ok = h.check("[EXC #14] crash reproduced (repro mode)", bool(crash),
                     crash or "no crash marker")
        if not crash and passed:
            h.check("big index parsed cleanly (the bug is not present in this build)", True,
                    passed)
        return ("CRASH-REPRODUCED" if ok else "NO-CRASH"), (EXIT_PASS if ok else EXIT_FAIL)
    ok = h.check("no [EXC #14] page fault", not crash, crash or "absent")
    ok &= h.check("LXSELFTEST bigindex PASS", bool(passed), passed or (failed or "no marker"))
    ok &= h.check("no bigindex FAIL marker", not failed, failed or "absent")
    # Scale check (issue #17 follow-up): a bare PASS marker is not evidence that a
    # LARGE index parsed. `--stanzas 1` yields "PASS (streaming; 1 packages)" and
    # exit 0, which is indistinguishable from a real 60k regression pass — the gate
    # would silently stop detecting the very crash class it exists for. Compare the
    # parsed count against what the run actually asked for.
    if not a.expect_crash:
        expected = 12_000 if a.in_ram else a.stanzas
        label = "in-RAM variant (fixed 12000 stanzas)" if a.in_ram else f"--stanzas {a.stanzas}"
        counts = [int(c) for c in
                  re.findall(r"(\d+) packages", passed or "") + re.findall(r"(\d+) packages", text)]
        parsed = max(counts) if counts else None
        ok &= h.check(
            f"parsed scale >= {expected} packages ({label})",
            parsed is not None and parsed >= expected,
            f"parsed={parsed if parsed is not None else 'n/a'} (expected >= {expected})"
            + ("" if parsed is None else
               " - a below-scale index cannot prove the #14 parse path at size"),
        )
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_rndis(h: Harness) -> tuple[str, int]:
    """USB RNDIS acceptance: phone-style tethering over one emulated usb-net.

    The claim: with NO e1000 attached, the kernel enumerates QEMU's RNDIS device
    on xHCI, performs INITIALIZE/QUERY(MAC)/SET(packet filter), brings up the
    net stack over the bulk pair, leases 10.0.2.15 from slirp, answers ping to
    10.0.2.2 and completes an HTTP GET. Each step is asserted from serial, so a
    driver that only stores the MAC (the classic false positive) fails at DHCP.
    """
    a = h.a
    h.boot(net=False, rndis=True, need_keyboard=True)
    assert h.guest is not None and h.kb is not None
    if not wait_for_shell(h.guest, h.kb, a, a.boot_timeout):
        raise HarnessError(f"the shell prompt never appeared within {a.boot_timeout:.0f}s; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    if wait_for(h.guest, [r"usb-rndis: iface=\d+ data=\d+ mac=(?:[0-9a-f]{2}:){5}[0-9a-f]{2} link=up"],
                h.timeout, label="RNDIS link-up") is None:
        raise HarnessError("no usb-rndis link-up line with a MAC; serial tail:\n"
                           + tail(h.guest.serial()))

    # DHCP starts as soon as the link attaches; wait for the lease before
    # asking ifconfig (the one-shot command prints "no interface" until then).
    if wait_for(h.guest, [r"net: DHCP lease acquired: 10\.0\.2\.15/24"],
                h.timeout, label="DHCP lease") is None:
        raise HarnessError("no 10.0.2.15 lease over RNDIS; serial tail:\n"
                           + tail(h.guest.serial()))
    log("lease acquired; asking ifconfig")
    h.kb.text("ifconfig")
    h.kb.key("ret")
    if wait_for(h.guest, [r"eth0  inet 10\.0\.2\.15/24"], h.timeout,
                label="ifconfig") is None:
        raise HarnessError("ifconfig did not show the lease; serial tail:\n"
                           + tail(h.guest.serial()))

    log("lease acquired; pinging the slirp gateway")
    h.kb.text("ping 10.0.2.2")
    h.kb.key("ret")
    if wait_for(h.guest, [r"ping: reply from 10\.0\.2\.2"], h.timeout,
                label="ICMP reply") is None:
        raise HarnessError("no ping reply over RNDIS; serial tail:\n"
                           + tail(h.guest.serial()))

    log("ping works; fetching README.md over HTTP via `pkg`")
    httpd = None
    try:
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(ROOT))
        httpd = http.server.ThreadingHTTPServer(("127.0.0.1", a.port), handler)
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        h.kb.text(f"pkg 10.0.2.2 /README.md {a.port}")
        h.kb.key("ret")
        if wait_for(h.guest, [r"pkg: downloaded \d+ bytes"], h.timeout,
                    label="HTTP body") is None:
            raise HarnessError("HTTP GET over RNDIS did not complete; serial tail:\n"
                               + tail(h.guest.serial()))
    finally:
        if httpd is not None:
            httpd.shutdown()

    time.sleep(a.settle)
    text = h.guest.serial()
    link = regex_first(r"usb-rndis:[^\r\n]*", text)
    lease = regex_first(r"eth0  inet [^\r\n]*", text)
    ping = regex_first(r"ping: reply from [^\r\n]*", text)
    http_get = regex_first(r"pkg: downloaded \d+ bytes", text)
    h.metrics.update({
        "usb-rndis link": link or "missing",
        "DHCP lease": lease or "missing",
        "ping": ping or "missing",
        "HTTP": http_get or "missing",
    })
    ok = h.check("usb-rndis link up with MAC", bool(link), link or "missing")
    ok &= h.check("DHCP lease 10.0.2.15", bool(lease), lease or "missing")
    ok &= h.check("ICMP reply from 10.0.2.2", bool(ping), ping or "missing")
    ok &= h.check("HTTP GET completed", bool(http_get), http_get or "missing")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_usb(h: Harness) -> tuple[str, int]:
    """USB-input acceptance: the emulated USB HID devices drive menu AND shell.

    THE CLAIM THIS PINS DOWN: `src/drivers/README.md` (USB xHCI + HID) and the
    AGENTS 2.18.x notes say the whole input path works in QEMU with `-device
    qemu-xhci -device usb-kbd`, but the harness that showed it lived outside the
    repository, so CI and a contributor from a clean checkout could not re-run the
    claim. This mode is that harness, committed:

    1. boot the staged image with an emulated xHCI controller plus a USB keyboard
       and mouse (`Harness.boot(usb_hid=True)`) and a deterministic MBR data disk
       (`prepare_usb_menu_disk`) that gives the boot-time disk menu two rows;
    2. as soon as the menu is drawn, drive it over the emulated USB keyboard:
       Down/Up (both arrows), Enter on the blank row (must be refused), `F` (opens
       the typed confirmation), Esc (must cancel it), `F` again, type the exact
       device name, Enter — the only menu path that formats;
    3. wait for `operator chose to format <device>p1` + `ext2 mounted at /mnt`,
       then for the shell prompt;
    4. type `usb` in the shell over the same USB keyboard and assert the driver's
       own evidence: `input: usb: ... 2 HID, kbd N reports`, `xhci: HID device on
       port ...` with protocol=1 (keyboard) and protocol=2 (mouse), and the `usb`
       command's port table showing both devices connected/enabled at high speed;
    5. reboot the same disk: the menu must NOT come back. `#136` skipped it on a
       provisioned volume, which is what this boot now proves was the wrong key —
       the skip must come from the RECORDED CHOICE (`fs::mount_choice`), so the
       marker has to be on the volume after step 3 and the serial must say
       `boot disk menu skipped`;
    6. rebuild the reported disk — the image from step 5 with the recorded choice
       erased (`wipe_mount_choice`), i.e. "a pagh volume arrives provisioned and
       nobody ever answered". First boot: the menu SHOWS (the user's bug was that
       it never did), Enter mounts the volume, `fs: mount choice recorded` lands
       before the next boot. Second boot of the same disk: `boot disk menu
       skipped`, no reformat, volume mounted, shell without a menu timeout.

    WHY THE REPORT COUNTERS ARE THE PROOF: q35 always emulates i8042 (`ps2: yes`
    in the banner) and QEMU cannot be told to remove it, so a keystroke could in
    principle travel the PS/2 route. The xHCI HID report counters move only when
    the kernel's own driver consumes a boot-protocol report from the emulated USB
    device, so `kbd reports` growing across the menu AND again after typing in the
    shell is evidence the USB path carried them. The typed device name is a
    second, independent check: a wrong or dropped character would format nothing.
    """
    a = h.a
    device = "virtio-blk0"  # main() refuses --nvme for this mode (see there)
    disk = prepare_usb_menu_disk(CACHE / "e2e_usb_disk.img")
    h.boot(usb_hid=True, disk=disk)
    assert h.guest is not None
    guest = h.guest
    kb = QemuShotKeyboard(h.monitor, a.key_delay)
    menu_shot = CACHE / "e2e_usb_menu.png"
    menu_driven_shot = CACHE / "e2e_usb_menu_driven.png"
    shell_shot = CACHE / "e2e_usb_shell.png"
    timeout = h.timeout
    try:
        kb.connect(timeout=min(a.boot_timeout, 180.0))
        # The disk menu is drawn to the framebuffer only, so the serial line that
        # immediately precedes it is the readiness signal: init_fs registers the
        # partitions (`part:` lines), then calls boot_menu::run, which polls the
        # xHCI controller synchronously for at most 20 s. Keys sent after this
        # marker therefore land in the menu, not before it.
        menu_marker = rf"part: MBR on {re.escape(device)}: 2 partition\(s\)"
        if wait_for(guest, [menu_marker], min(a.boot_timeout, 180.0),
                    label="boot disk menu") is None:
            raise HarnessError(
                f"the boot disk menu never appeared: no partition report for {device} "
                f"on serial; serial tail:\n{tail(guest.serial())}")
        log("disk menu up; waiting for its first xHCI enumeration poll")
        # The menu's first poll enumerates the controller synchronously — that is
        # the design point being tested (the menu must work before interrupts).
        # Waiting for the mouse's HID line is a deterministic "the menu is polling
        # USB now" signal, and it makes the baseline screenshot show the devices.
        if wait_for(guest, [r"xhci: HID device on port \d+: .*protocol=2"],
                    min(a.boot_timeout, 120.0), label="USB HID enumeration in the menu") is None:
            raise HarnessError(
                "the disk menu never enumerated the USB HID devices; serial tail:\n"
                + tail(guest.serial()))
        log("USB HID devices enumerated; driving the menu over the emulated keyboard")
        time.sleep(0.3)  # let the frame with the enumeration line land
        kb.screenshot(menu_shot)
        # Down: selection moves to row 2, and the menu's own input summary gains
        # keyboard reports — the screenshot below is the kept evidence for it.
        kb.key("down")
        time.sleep(1.2)  # the menu redraws once a second
        kb.screenshot(menu_driven_shot)
        # Up: both arrow keys must reach the menu. Selection is back on row 1,
        # which the typed name below proves (a stale row 2 would mismatch).
        kb.key("up")
        time.sleep(0.2)
        # Enter on the blank row must be REFUSED (it never formats); the menu
        # stays up with "nothing to mount here".
        kb.key("ret")
        time.sleep(0.2)
        # F opens the typed confirmation, Esc must cancel it without formatting.
        kb.key("f")
        time.sleep(0.2)
        kb.key("esc")
        time.sleep(0.2)
        # F again + the EXACT device name + Enter: the only menu action that
        # formats. Every character below travels over the emulated USB keyboard.
        kb.key("f")
        time.sleep(0.2)
        kb.text(f"{device}p1")
        kb.key("ret")
        log(f"typed {device}p1 in the menu; waiting for the format/mount pair")
        if wait_for(guest, [r"ext2 mounted at /mnt"], timeout,
                    label="partition formatted from the menu") is None:
            raise HarnessError(
                "the partition chosen in the menu was not formatted and mounted "
                f"(the typed confirmation did not go through?); serial tail:\n"
                f"{tail(guest.serial())}")
        if not wait_for_shell(guest, kb, a, a.boot_timeout):
            raise HarnessError(f"the shell prompt never appeared within "
                               f"{a.boot_timeout:.0f}s; serial tail:\n{tail(guest.serial())}")
        if wait_for(guest, [r"input: usb:"], timeout, label="USB input summary") is None:
            raise HarnessError("the shell banner never reported the USB input summary; "
                               f"serial tail:\n{tail(guest.serial())}")
        log("shell prompt reached; typing `usb` over the same USB keyboard")
        kb.text("usb")
        kb.key("ret")
        if wait_for(guest, [r"usb: key reports \d+, mouse reports \d+"], timeout,
                    label="`usb` command output") is None:
            raise HarnessError("the in-guest `usb` command produced no report counters; "
                               f"serial tail:\n{tail(guest.serial())}")
        # RING-WRAP REGRESSION. The HID transfer ring holds RING_TRBS-1 = 63
        # usable TRBs; the wrap-around Link TRB has to be written with the
        # *current* producer cycle and TRB_TOGGLE (the controller skips a link
        # tagged with the next cycle). The old code got that wrong, so the
        # endpoint went silent after 63 reports — a mouse dying after a minute of
        # movement and a keyboard after a few dozen keystrokes. Type enough keys
        # to cross the wrap and prove the counters keep growing.
        long_before = len(guest.serial())
        kb.text("x" * 90)
        kb.key("ret")
        time.sleep(0.4)  # let the unknown-command line and the next prompt land
        kb.text("usb")
        kb.key("ret")
        long_deadline = time.time() + timeout
        long_text = ""
        while time.time() < long_deadline:
            text = guest.serial()
            if len(text) > long_before:
                long_text = text[long_before:]
                if re.search(r"usb: key reports \d+, mouse reports \d+", long_text):
                    break
            time.sleep(0.2)
        else:
            raise HarnessError("the post-wrap `usb` command produced no report "
                               f"counters; serial tail:\n{tail(guest.serial())}")
        time.sleep(a.settle)  # let the port-table lines land before the screenshot
        kb.screenshot(shell_shot)
    finally:
        kb.close()

    text = guest.serial()

    # ── the run really used the USB device set ──
    argv = guest.argv
    ok = h.check(
        "QEMU command line carries qemu-xhci + usb-kbd + usb-mouse",
        any(token.startswith("qemu-xhci") for token in argv)
        and "usb-kbd,bus=xhci.0" in argv
        and "usb-mouse,bus=xhci.0" in argv,
        "-device qemu-xhci,id=xhci -device usb-kbd,bus=xhci.0 "
        "-device usb-mouse,bus=xhci.0")

    # ── enumeration (boot log): the controller configured both HID devices ──
    kbd_hid = regex_first(
        r"xhci: HID device on port \d+: iface=0 subclass=1 protocol=1[^\r\n]*", text)
    mouse_hid = regex_first(
        r"xhci: HID device on port \d+: iface=0 subclass=1 protocol=2[^\r\n]*", text)
    ok &= h.check("xHCI enumerated the USB keyboard (boot-protocol HID)", bool(kbd_hid),
                  kbd_hid or "not found")
    ok &= h.check("xHCI enumerated the USB mouse too (boot-protocol HID)",
                  bool(mouse_hid), mouse_hid or "not found")

    # ── the 2.22.7 field fixes, pinned in the committed scenario ──
    # SET_PROTOCOL(0) = boot: the old driver sent wValue=1 (report protocol)
    # while claiming boot. QEMU's usb-kbd/usb-mouse accept boot, so `mode=boot`
    # is the positive evidence that the request and its result check work.
    ok &= h.check(
        "both HID interfaces negotiated boot protocol (SET_PROTOCOL 0)",
        bool(kbd_hid and "mode=boot" in kbd_hid)
        and bool(mouse_hid and "mode=boot" in mouse_hid),
        f"kbd: {kbd_hid or 'not found'}; mouse: {mouse_hid or 'not found'}")
    # The transfer buffer is sized from wMaxPacketSize (floor 8B), not the old
    # hard-coded 4B mouse buffer that turned the field mouse's 7-byte report into
    # a babble. Both emulated endpoints declare <= 8B, so 8B is the expected size
    # and anything below 7B would be the bug.
    report_sizes = [int(n) for n in re.findall(
        r"xhci: HID device on port \d+: .* report=(\d+)B", text)]
    ok &= h.check(
        "interrupt-IN buffers are packet-sized (>= 8B, not the old 4B mouse buffer)",
        len(report_sizes) >= 2 and min(report_sizes) >= 8,
        f"report buffer sizes: {report_sizes}")
    # A transfer error must not end in the old permanent-disable line in this
    # clean run: QEMU's devices are well-behaved, so any such line is a recovery
    # regression (the recovery path itself is exercised by host properties and
    # the in-QEMU report-mode selftests, not by a babble this emulation can make).
    ok &= h.check(
        "no HID endpoint was disabled after a transfer error",
        "input from it is off until reboot" not in text,
        "endpoint-disabled line present" if "input from it is off until reboot" in text
        else "no endpoint-disabled line")
    # Ring wrap: after >63 reports the endpoint must still be alive. This is the
    # regression for the Link-TRB cycle/TOGGLE bug; without the fix the driver
    # stops consuming reports at the wrap and the shell stops seeing keys.
    wrap_reports = [int(n) for n in re.findall(
        r"usb: key reports (\d+), mouse reports", long_text)]
    ok &= h.check(
        "HID ring wrap: keyboard keeps reporting across >63 transfer TRBs",
        bool(wrap_reports) and max(wrap_reports) > 90,
        f"post-wrap key reports: {wrap_reports[-1] if wrap_reports else 'none'}")
    ok &= h.check(
        "HID ring wrap: no endpoint gave up after the wrap",
        "gave up" not in long_text and "input from it is off" not in long_text,
        "no endpoint-disabled line after wrap")

    # ── the menu decision: only the typed confirmation can format ──
    chose = regex_first(
        rf"fs: operator chose to format {re.escape(device)}p1[^\r\n]*", text)
    ok &= h.check("the menu's typed confirmation selected the format path",
                  bool(chose), chose or "not found")
    mounted = regex_first(r"ext2 mounted at /mnt", text)
    ok &= h.check("/mnt mounted on the partition formatted from the menu",
                  bool(mounted), mounted or "not found")

    # ── the shell banner's input summary ──
    banner = re.search(
        r"input: usb: (\d+) ctrl, (\d+) ports, device on \[([0-9,]*)\], "
        r"(\d+) HID, kbd (\d+) / mouse (\d+) reports(?:, (\d+) unmapped)? \| ps2: (yes|no)",
        text)
    ok &= h.check("shell banner prints the USB input summary", bool(banner),
                  banner.group(0) if banner else "no `input: usb:` line")
    kbd_before = -1
    if banner:
        hid, kbd_before = int(banner.group(4)), int(banner.group(5))
        ok &= h.check("two HID devices configured (USB keyboard + mouse)", hid == 2,
                      f"{hid} HID device(s)")
        ok &= h.check(
            "xHCI received keyboard reports before the shell typed anything "
            "(the menu keystrokes took the USB path)",
            kbd_before > 0, f"{kbd_before} key report(s) at the shell banner")

    # ── the `usb` command typed over USB in the shell ──
    summary = re.search(
        r"usb: (\d+) controller\(s\), active one (\d+) ports, (\d+) HID device\(s\), "
        r"(\d+) report\(s\)", text)
    stats = re.search(
        r"usb: key reports (\d+), mouse reports (\d+), unmapped usages (\d+)", text)
    ok &= h.check("in-guest `usb` command reported the controller", bool(summary),
                  summary.group(0) if summary else "not found")
    ok &= h.check("in-guest `usb` command reported the HID report counters", bool(stats),
                  stats.group(0) if stats else "not found")
    if summary:
        ok &= h.check("the xHCI controller was found and started",
                      int(summary.group(1)) >= 1, f"{summary.group(1)} controller(s)")
        ok &= h.check("two HID devices are attached to the active controller",
                      int(summary.group(3)) == 2, f"{summary.group(3)} HID device(s)")
    if stats:
        final_kbd = int(stats.group(1))
        ok &= h.check("keyboard reports > 0", final_kbd > 0, f"{final_kbd} report(s)")
        if banner:
            ok &= h.check(
                "the shell command's keystrokes also arrived over the USB path",
                final_kbd > kbd_before,
                f"{kbd_before} -> {final_kbd} report(s) after typing `usb`")
    enabled = re.findall(r"^\s*\d+\s+0x[0-9a-f]+\s+true\s+true\s+true\s+high\s+U0\s*$",
                         text, re.M)
    ok &= h.check("the `usb` port table shows both devices connected/enabled at high "
                  "speed", len(enabled) >= 2, f"{len(enabled)} enabled high-speed port row(s)")

    # ── screenshot evidence (framebuffer; serial is the verdict) ──
    ok &= h.check("boot menu screenshot captured",
                  menu_shot.is_file() and menu_shot.stat().st_size > 0, rel(menu_shot))
    ok &= h.check("menu screenshot after a USB keypress captured",
                  menu_driven_shot.is_file() and menu_driven_shot.stat().st_size > 0,
                  rel(menu_driven_shot))
    ok &= h.check("shell screenshot captured",
                  shell_shot.is_file() and shell_shot.stat().st_size > 0, rel(shell_shot))

    # ── clean second boot: a provisioned volume must not re-run the menu ──
    # The disk now carries the pagh volume the menu just formatted. Before the
    # fix, `boot_menu::run` returned a menu on EVERY boot (20 s timeout, mount
    # and format rows) — the "first launch" ritual. A second boot must instead
    # mount the existing volume and go straight to the shell.
    log("usb: rebooting the same disk (provisioned) to prove the menu is skipped")
    guest.stop()
    h.guest = None
    h.boot(need_keyboard=False, disk=disk, net=False)
    assert h.guest is not None
    second = h.guest
    second_text = ""
    if wait_for(second, [r"Welcome to pagh OS Shell!"], a.boot_timeout,
                label="clean second boot") is not None:
        second_text = second.serial()
    skipped = "boot disk menu skipped" in second_text
    skip_line = regex_first(r"fs: [^\r\n]*boot[^\r\n]*menu[^\r\n]*", second_text)
    ok &= h.check("second boot skips the disk menu on a provisioned volume",
                  skipped, skip_line or "no skip marker")
    reformatted = bool(re.search(r"fs: formatting|operator chose to format",
                                 second_text))
    ok &= h.check("second boot performs no format/mount ritual", not reformatted,
                  "format line present" if reformatted else "none")
    mounted_again = "ext2 mounted at /mnt" in second_text
    ok &= h.check("second boot auto-mounts the existing pagh volume",
                  mounted_again,
                  regex_first(r"ext2 mounted at /mnt[^\r\n]*", second_text)
                  or "not mounted")
    ok &= h.check("second boot reached the shell without a menu timeout",
                  bool(second_text),
                  "shell banner seen" if second_text else "no banner")
    h.metrics["second boot"] = skip_line or "no skip marker"

    # ── the reported bug: provisioned disk, choice never recorded ──
    # The second boot above skipped because THIS run answered the question (the
    # menu formatted p1). The user's disk is the other shape: it carries a pagh
    # volume but no recorded choice — `#136` skipped the menu on the volume alone,
    # so it was never shown, and before that it was shown on every boot. Both
    # halves are tested by wiping the marker and booting twice more.
    legacy = wipe_mount_choice(disk, CACHE / "e2e_usb_disk_unchosen.img")
    unchosen_shot = CACHE / "e2e_usb_menu_unchosen.png"
    after_choice_shot = CACHE / "e2e_usb_menu_unchosen_shell.png"
    evidence = {"menu_shot": False, "chose_mount": False, "recorded": False,
                "mounted": False, "skipped": False, "second_mounted": False}

    second.stop()
    h.guest = None
    log("usb: first boot of a provisioned disk with NO recorded choice — the menu "
        "must appear here")
    h.boot(need_keyboard=False, disk=legacy, net=False)
    assert h.guest is not None
    third = h.guest
    kb3 = QemuShotKeyboard(h.monitor, a.key_delay)
    kb3.connect(timeout=min(a.boot_timeout, 180.0))
    if wait_for(third, [rf"part: MBR on {re.escape(device)}: 2 partition\(s\)"], timeout,
                label="menu on a provisioned disk without a recorded choice") is not None:
        evidence["menu_shot"] = True
        time.sleep(0.6)  # let a redrawn frame land before the screenshot
        kb3.screenshot(unchosen_shot)
        # Enter on row 1 = the pagh volume: mount, never format, and it is exactly
        # the one-time answer the operator would give.
        kb3.key("ret")
        evidence["chose_mount"] = wait_for(
            third, [rf"fs: operator chose to mount {re.escape(device)}p1"], timeout,
            label="the one-time menu choice") is not None
        evidence["recorded"] = wait_for(
            third, [rf"fs: mount choice recorded on {re.escape(device)}p1 \(mount\)"], timeout,
            label="the recorded mount choice") is not None
        evidence["mounted"] = wait_for(third, [r"ext2 mounted at /mnt"], timeout,
                                       label="mount after the one-time choice") is not None
        if wait_for_shell(third, kb3, a, a.boot_timeout):
            kb3.screenshot(after_choice_shot)
    third_text = third.serial()
    ok &= h.check("a provisioned disk with no recorded choice still SHOWS the mount menu",
                  evidence["menu_shot"], "menu drawn" if evidence["menu_shot"]
                  else regex_first(r"fs: [^\r\n]*boot[^\r\n]*menu[^\r\n]*", third_text)
                  or "no menu, no skip line")
    ok &= h.check("the menu's mount choice went through", evidence["chose_mount"],
                  regex_first(r"fs: operator chose to mount[^\r\n]*", third_text)
                  or "no choice line")
    ok &= h.check("the choice is recorded on the volume before the next boot",
                  evidence["recorded"],
                  regex_first(r"fs: mount choice recorded[^\r\n]*", third_text)
                  or "no record line")
    ok &= h.check("the volume mounted after the one-time choice", evidence["mounted"],
                  regex_first(r"ext2 mounted at /mnt[^\r\n]*", third_text) or "not mounted")
    ok &= h.check("first boot of the unchosen disk captured",
                  unchosen_shot.is_file() and unchosen_shot.stat().st_size > 0,
                  rel(unchosen_shot))
    ok &= h.check("shell after the one-time choice captured",
                  after_choice_shot.is_file() and after_choice_shot.stat().st_size > 0,
                  rel(after_choice_shot))

    third.stop()
    h.guest = None
    log("usb: second boot of the SAME disk — the menu must never come back")
    h.boot(need_keyboard=False, disk=legacy, net=False)
    assert h.guest is not None
    fourth = h.guest
    fourth_text = ""
    if wait_for(fourth, [r"Welcome to pagh OS Shell!"], a.boot_timeout,
                label="boot after the choice was recorded") is not None:
        fourth_text = fourth.serial()
    evidence["skipped"] = "boot disk menu skipped" in fourth_text
    evidence["second_mounted"] = "ext2 mounted at /mnt" in fourth_text
    choice_line = regex_first(r"fs: mount choice already recorded[^\r\n]*", fourth_text)
    ok &= h.check("the same disk never asks again (menu skipped by the recorded choice)",
                  evidence["skipped"], choice_line or "no skip marker")
    ok &= h.check("the second boot of the unchosen disk auto-mounts the volume",
                  evidence["second_mounted"],
                  regex_first(r"ext2 mounted at /mnt[^\r\n]*", fourth_text) or "not mounted")
    ok &= h.check("the second boot of the unchosen disk does not reformat",
                  not re.search(r"fs: formatting|operator chose to format", fourth_text),
                  "format line present" if re.search(r"fs: formatting|operator chose to format",
                                                     fourth_text) else "none")
    h.metrics["unchosen disk"] = choice_line or "no skip marker"
    h.metrics["unchosen disk menu screenshot"] = rel(unchosen_shot)
    try:
        kb3.close()
    except Exception:  # a closed monitor socket at teardown is not a verdict
        pass

    h.metrics.update({
        "keyboard reports (banner)": kbd_before if kbd_before >= 0 else "n/a",
        "keyboard reports (after `usb`)": int(stats.group(1)) if stats else "n/a",
        "mouse": "enumerated as boot-protocol HID; reports stay 0 because q35 routes "
                 "the monitor's pointer to the PS/2 mouse",
        "menu screenshots": f"{rel(menu_shot)}, {rel(menu_driven_shot)}",
        "shell screenshot": rel(shell_shot),
    })
    for pattern in a.expect or []:
        found = re.search(pattern, text)
        ok &= h.check(f"expected /{pattern}/", bool(found),
                      found.group(0).strip() if found else "not found")
    for extra in h.extra_evidence:
        found = re.search(extra, text)
        h.check(f"extra marker /{extra}/ (best effort)", bool(found),
                found.group(0).strip() if found else "not observed")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def parse_script(path: pathlib.Path) -> list[dict]:
    steps: list[dict] = []
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        head, _, rest = line.partition(" ")
        head, rest = head.lower(), rest.strip()
        if head == "type":
            steps.append({"op": "type", "text": rest})
        elif head == "cmd":
            steps.append({"op": "cmd", "text": rest})
        elif head == "key":
            steps.append({"op": "key", "name": rest})
        elif head == "sleep":
            steps.append({"op": "sleep", "sec": float(rest)})
        elif head == "wait":
            pat, _, tmo = rest.rpartition(" ")
            try:
                seconds = float(tmo)
                steps.append({"op": "wait", "regex": pat.strip(), "timeout": seconds})
            except ValueError:
                steps.append({"op": "wait", "regex": rest, "timeout": None})
        elif head == "wheel":
            # Relative wheel event through QMP: positive scrolls away from the
            # user (console history / older text).
            try:
                delta = int(rest)
            except ValueError:
                raise SetupError(f"{path}:{lineno}: wheel wants an integer delta, got {rest!r}")
            steps.append({"op": "wheel", "delta": delta})
        elif head == "expect":
            steps.append({"op": "expect", "regex": rest})
        elif head == "note":
            steps.append({"op": "note", "text": rest})
        else:
            raise SetupError(f"{path}:{lineno}: unknown script op {head!r}")
    return steps


def mode_scroll(h: Harness) -> tuple[str, int]:
    """Console scroll regression: wheel, PageUp/PageDown and the reset rules.

    THE CLAIM THIS PINS DOWN: the framebuffer console keeps scrolled-off rows and
    shows them again when the PS/2 wheel (or PageUp/PageDown) moves the view, and
    any ordinary key returns to the live bottom. Two things could silently rot:
    the IntelliMouse negotiation (without it QEMU only sends 3-byte packets and
    the wheel never reaches the view) and the view/offset bookkeeping (a scroll
    that moves pixels without a matching model, or a caret left painted into
    history).

    The wheel cannot be sent through the HMP monitor (it has `sendkey` and
    `mouse_move`, not a wheel axis), so this mode drives QEMU's QMP
    `input-send-event` with `InputButton wheel-up/wheel-down`; the emulated PS/2
    mouse turns those into the fourth IntelliMouse byte. Assertions are the
    kernel's own `[DIAG] console scroll` lines plus two framebuffer screenshots
    that must differ between the live and scrolled views.
    """
    a = h.a
    h.boot()
    assert h.guest is not None
    guest = h.guest
    kb = QemuShotKeyboard(h.monitor, a.key_delay)
    live_shot = CACHE / "e2e_scroll_live.png"
    history_shot = CACHE / "e2e_scroll_history.png"
    ok = True
    try:
        kb.connect(timeout=min(a.boot_timeout, 180.0))
        if not wait_for_shell(guest, kb, a, a.boot_timeout):
            raise HarnessError(f"the shell prompt never appeared within "
                               f"{a.boot_timeout:.0f}s; serial tail:\n{tail(guest.serial())}")
        # The wheel negotiation is reported at mouse init; without this line the
        # rest of the run would test PageUp only.
        if wait_for(guest, [r"\[PS2MOUSE\] wheel: IntelliMouse"],
                    a.boot_timeout, label="IntelliMouse wheel negotiation") is None:
            raise HarnessError("the PS/2 mouse never negotiated IntelliMouse wheel mode; "
                               f"serial tail:\n{tail(guest.serial())}")
        log("typing `help` to fill the screen and scroll some rows into history")
        kb.text("help")
        kb.key("ret")
        time.sleep(2.0)
        kb.screenshot(live_shot)
        # Wheel up: three notches. QEMU models a notch as a button press/release
        # pair; the decoded IntelliMouse delta must reach the console view.
        if h.qmp is None:
            h.qmp = QmpClient(h.qmp_path)
            h.qmp.connect()
        log("sending 3 wheel-up notches through QMP")
        h.qmp.wheel(3)
        wheel_line = wait_for(guest, [r"\[DIAG\] console scroll wheel view=(\d+)"],
                              h.timeout, label="wheel scroll diagnostic")
        ok &= h.check("wheel moved the console view", wheel_line is not None,
                      wheel_line or "no [DIAG] console scroll wheel line")
        m = re.search(r"\[DIAG\] console scroll wheel view=(\d+)", guest.serial())
        if m:
            ok &= h.check("view offset is non-zero after scrolling", int(m.group(1)) > 0,
                          f"view={m.group(1)}")
        time.sleep(1.0)
        kb.screenshot(history_shot)
        # The two frames must differ: a scroll that only changed a counter and not
        # the pixels is the failure mode the model tests cannot see.
        same = (live_shot.read_bytes() == history_shot.read_bytes()
                if live_shot.exists() and history_shot.exists() else True)
        ok &= h.check("scrolled view repainted the framebuffer", not same,
                      f"{history_shot.name} differs from {live_shot.name}" if not same
                      else "screenshots are byte-identical")
        # PageUp scrolls further back, PageDown returns; both are pure keyboard
        # paths and would not be exercised by the wheel.
        kb.key("pgup")
        ok &= h.check("PageUp scrolled the view", wait_for(
            guest, [r"\[DIAG\] console scroll pageup view=(\d+)"], 30.0,
            label="PageUp scroll") is not None)
        kb.key("pgdn")
        ok &= h.check("PageDown moved the view back", wait_for(
            guest, [r"\[DIAG\] console scroll pagedown view=(\d+)"], 30.0,
            label="PageDown scroll") is not None)
        # Leave the view scrolled back before testing the reset rule; PageDown is
        # allowed to have returned it to the live bottom already.
        h.qmp.wheel(1)
        time.sleep(0.5)
        # An ordinary key is input: it must return the view to the live bottom and
        # the shell must still accept the next command.
        kb.key("esc")
        ok &= h.check("Escape reset the view to the live bottom", wait_for(
            guest, [r"\[DIAG\] console scroll reset"], 30.0,
            label="scroll reset") is not None)
        kb.text("echo SCROLL-OK")
        kb.key("ret")
        ok &= h.check("shell still runs commands after scrolling", wait_for(
            guest, [r"SCROLL-OK"], 30.0, label="post-scroll echo") is not None)
        # Wallpaper path: a scrolled view paints opaque cells (a history row must
        # replace what was there), so returning to the bottom has to put the
        # wallpaper back before the live grid is drawn over it. This is the code
        # path a themed user hits on every wheel notch; a panic or a ghosted
        # wallpaper here would not show up in the console-only checks above.
        wall_hist = CACHE / "e2e_scroll_wallpaper_history.png"
        wall_live = CACHE / "e2e_scroll_wallpaper_live.png"
        kb.text("wallpaper scanlines")
        kb.key("ret")
        ok &= h.check("wallpaper command applied", wait_for(
            guest, [r"wallpaper: scanlines"], 30.0, label="wallpaper switch") is not None)
        time.sleep(0.5)

        def wait_new(pattern: str, before: int, label: str) -> bool:
            """Wait for `pattern` in serial output appended after offset `before`.

            The earlier part of the log already contains scroll diagnostics; a
            plain `re.search` would match those and report a scroll/reset that
            never happened in the wallpaper phase.
            """
            deadline = time.time() + 30.0
            compiled = re.compile(pattern)
            while time.time() < deadline:
                text = guest.serial()
                if len(text) > before and compiled.search(text[before:]):
                    return True
                time.sleep(0.2)
            log(f"timeout waiting for {label}")
            return False

        before = len(guest.serial())
        h.qmp.wheel(2)
        ok &= h.check("wheel scrolls with a wallpaper active",
                      wait_new(r"\[DIAG\] console scroll wheel view=[1-9]\d*", before,
                               "wallpaper wheel scroll"))
        time.sleep(0.8)
        kb.screenshot(wall_hist)
        before = len(guest.serial())
        kb.key("esc")
        ok &= h.check("reset restores the live view over a wallpaper",
                      wait_new(r"\[DIAG\] console scroll reset", before,
                               "wallpaper scroll reset"))
        time.sleep(0.8)
        kb.screenshot(wall_live)
        if wall_hist.exists() and wall_live.exists():
            ok &= h.check("wallpaper view and live view differ",
                          wall_hist.read_bytes() != wall_live.read_bytes(),
                          f"{wall_hist.name} vs {wall_live.name}")
        kb.text("echo WALLPAPER-OK")
        kb.key("ret")
        ok &= h.check("shell works after wallpaper scroll", wait_for(
            guest, [r"WALLPAPER-OK"], 30.0, label="wallpaper echo") is not None)
    finally:
        kb.close()
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_shell(h: Harness) -> tuple[str, int]:
    """Generic interactive mode: type shell commands into the guest and assert on
    the serial output. `--script FILE` supports a small DSL:

        # comment
        cmd lxrun /mnt/usr/bin/hello-pagh     # type + Enter
        type selftest                          # type without Enter
        key ret                                # raw QEMU key name
        wheel 1                                # relative wheel notch via QMP (positive = up)
        wait LXSELFTEST end_to_end_run PASS 30 # block until this regex (timeout s)
        sleep 2
        expect hello from apt                  # asserted at the end
    """
    a = h.a
    h.boot(need_keyboard=True)
    assert h.kb is not None and h.guest is not None
    if not wait_for_shell(h.guest, h.kb, a, a.boot_timeout):
        raise HarnessError(f"the shell prompt never appeared within {a.boot_timeout:.0f}s; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    steps: list[dict] = list(parse_script(pathlib.Path(a.script))) if a.script else []
    steps += [{"op": "cmd", "text": c} for c in (a.cmd or [])]
    expects = [s["regex"] for s in steps if s["op"] == "expect"] + list(a.expect or [])
    declared = 0
    for step in steps:
        if step["op"] == "cmd":
            log(f"type: {step['text']}")
            h.kb.text(step["text"])
            h.kb.key("ret")
        elif step["op"] == "type":
            log(f"type: {step['text']}")
            h.kb.text(step["text"])
        elif step["op"] == "key":
            h.kb.key(step["name"])
        elif step["op"] == "wheel":
            log(f"wheel: {step['delta']:+d}")
            if h.qmp is None:
                h.qmp = QmpClient(h.qmp_path)
                h.qmp.connect()
            h.qmp.wheel(step["delta"])
        elif step["op"] == "sleep":
            time.sleep(step["sec"])
        elif step["op"] == "note":
            log(f"note: {step['text']}")
        elif step["op"] == "wait":
            declared += 1
            tmo = step["timeout"] if step["timeout"] is not None else h.timeout
            log(f"waiting up to {tmo:.0f}s for /{step['regex']}/")
            if not wait_for(h.guest, [step["regex"]], tmo, label=f"/{step['regex']}/"):
                h.check(f"wait /{step['regex']}/", False, "timeout")
                return "FAIL", EXIT_FAIL
    time.sleep(a.settle)
    text = h.guest.serial()
    ok = True
    if not steps:
        # No interaction requested: the run is a boot smoke check.
        ok &= h.check("shell reached", SHELL_MARK in text or SHELL_PROMPT in text)
    if declared == 0:
        h.check("interaction steps executed", True, f"{len(steps)} step(s)")
    for pattern in expects:
        found = re.search(pattern, text)
        ok &= h.check(f"expected /{pattern}/", bool(found),
                      found.group(0).strip() if found else "not found")
    for extra in h.extra_evidence:
        found = re.search(extra, text)
        h.check(f"extra marker /{extra}/ (best effort)", bool(found),
                found.group(0).strip() if found else "not observed")
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def resolve_log(path: str, default: str) -> pathlib.Path:
    p = pathlib.Path(path) if path else ROOT / default
    return p if p.is_absolute() else ROOT / p


def mode_tcp_shot(h: Harness) -> tuple[str, int]:
    """Regression: a peer that answers and closes in ONE burst.

    The guest's `nc` connects, sends, and reads the reply; the host answers and
    closes immediately (see [`OneShotServer`]). Before the fix this failed —
    `sys_connect_tcp` waited for `state == Established`, missed the window the
    reply+FIN skipped through, timed out after 5 s and reported ETIMEDOUT for a
    server that had already delivered its bytes. The test asserts the echoed
    payload reaches the guest AND that no "connection failed" line is printed,
    so it fails on the old behaviour and passes on the new one.
    """
    a = h.a
    port = a.port
    payload = b"PAGH-TCP-SHOT-OK\n"
    out_log = h.run_dir / "tcp_shot_server.log"
    server = OneShotServer(port, payload, out_log)
    server.start()
    try:
        h.boot(need_keyboard=True)
        assert h.kb is not None and h.guest is not None
        if not wait_for_shell(h.guest, h.kb, a, a.boot_timeout):
            raise HarnessError(f"the shell prompt never appeared within {a.boot_timeout:.0f}s; "
                               f"serial tail:\n{tail(h.guest.serial())}")
        cmd = f"nc 10.0.2.2 {port} pagh-shot"
        log(f"type: {cmd}")
        h.kb.text(cmd)
        h.kb.key("ret")
        found = wait_for(h.guest, [r"nc: echoed \d+ bytes:", r"nc: connection failed"],
                         h.timeout, label="nc verdict")
        text = h.guest.serial()
        echoed = re.search(r"nc: echoed (\d+) bytes:", text)
        failed = "nc: connection failed" in text
        ok = h.check("nc reached the one-shot peer", bool(found), found or "no verdict line")
        ok &= h.check("the reply arrived", bool(echoed) and not failed,
                      f"echoed {echoed.group(1)} bytes" if echoed else "no echo")
        ok &= h.check("payload text present", payload.strip().decode() in text,
                      payload.strip().decode())
        ok &= h.check("no connect failure", not failed, "nc: connection failed" if failed else "none")
        ok &= h.check("server accepted exactly one connection", server.accepted == 1,
                      f"{server.accepted} accept(s)")
        ok &= h.check("server error-free", server.error is None, server.error or "none")
        for extra in h.extra_evidence:
            m = re.search(extra, text)
            h.check(f"extra marker /{extra}/ (best effort)", bool(m),
                    m.group(0).strip() if m else "not observed")
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    finally:
        server.stop()


def mode_smoke(h: Harness) -> tuple[str, int]:
    """Log-based smoke criteria R4.1/R4.2/R7.4 (port of smoke_assertions.ps1).

    Runs no QEMU: it reads captured serial logs and (unless skipped) performs the
    debug build+link check with the project's own build driver."""
    a = h.a
    local = resolve_log(a.local_log, "serial_e2e.log")
    live = resolve_log(a.live_log, "serial_live.log")
    h.serial_log = local  # the report/JSON must point at the evidence that was read
    local_text, live_text = read_text(local), read_text(live)
    log(f"reading {local} ({len(local_text)} bytes)"
        + (f" and {live} ({len(live_text)} bytes)" if live_text else " (no live log)"))
    ok = True

    # R4.1 — release build links AND boots (reaches the shell).
    shell = "Welcome to pagh OS Shell!" in local_text
    prompt = SHELL_PROMPT in local_text
    ok &= h.check("R4.1 release build links AND boots (shell reached)", shell or prompt,
                  ("'Welcome to pagh OS Shell!' in " + str(local)) if shell
                  else (f"'{SHELL_PROMPT}' prompt in {local}" if prompt else "unproven"))

    # R4.2 — debug profile compiles+links; the local-mirror log exercises the same
    # index pipeline functionally.
    if a.skip_debug_build:
        h.check("R4.2 debug build link (skipped)", True, "--skip-debug-build")
    else:
        log("R4.2: running the debug build+link check (tools/build.py build) ...")
        proc = subprocess.run([sys.executable, str(TOOLS / "build.py"), "build"],
                              cwd=ROOT, capture_output=True, text=True)
        linked = proc.returncode == 0 and "linked:" in proc.stdout
        ok &= h.check("R4.2 debug build compiles + links", linked,
                      (proc.stdout.strip().splitlines() or ["no output"])[-1]
                      if proc.stdout.strip() else f"exit {proc.returncode}")
        if not linked:
            print(proc.stdout[-2000:], proc.stderr[-2000:], file=sys.stderr)
    idx = re.search(r"(?:ppkg: index ready - (\d+) packages"
                    r"|LXSELFTEST apt_e2e: index loaded \((\d+) packages\))", local_text)
    h.check("R4.2 functional index-pipeline evidence in the local log", bool(idx),
            idx.group(0).strip() if idx else "none (run `local-mirror` first)")

    # R7.4 — HTTPS server authentication evidenced (positive handshake or a
    # refusal that names the verifier check). Plain-HTTP index lines do not count.
    positive = [
        (r"LXSELFTEST https_get PASS", "TLS 1.3 handshake completed (chain + SAN + clock + CertificateVerify) and the body decrypted"),
        (r"Package_Fetcher\(tls\): stage=response host=.*cause=Status\(", "TLS handshake completed; only the HTTP status was non-200"),
    ]
    negative = [
        (r"Package_Fetcher\(tls\): stage=verify cause=InvalidCertificate", "handshake refused: chain/SAN/clock check failed"),
        (r"Package_Fetcher\(tls\): stage=verify cause=InvalidSignatureScheme", "handshake refused: unacceptable CertificateVerify scheme"),
        (r"Package_Fetcher\(tls\): stage=verify cause=InvalidSignature", "handshake refused: CertificateVerify did not verify"),
    ]
    hit, why, where = None, "", ""
    for src, text in ((local, local_text), (live, live_text)):
        for pattern, reason in positive + negative:
            m = re.search(pattern, text)
            if m and hit is None:
                hit, why, where = m.group(0).strip(), reason, str(src)
    ok &= h.check("R7.4 HTTPS server authentication evidenced", bool(hit),
                  f"{hit} ({why}; {where})" if hit else
                  "neither 'LXSELFTEST https_get PASS' nor a 'Package_Fetcher(tls): "
                  "stage=verify cause=...' refusal found")
    h.metrics.update({"local log": str(local), "live log": str(live)})
    if a.soft:
        log("--soft: reporting only, exit code forced to 0")
        return ("PASS" if ok else "UNPROVEN"), EXIT_PASS
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def mode_boot_check(h: Harness) -> tuple[str, int]:
    """Log-only boot-identity check (no QEMU): the guard's own test surface."""
    text = read_text(h.serial_log)
    info = boot_integrity(text, h.a.tag or None)
    print(json.dumps(info, indent=2))
    if info["level"] == "verified":
        return "BOOT-IDENTITY: VERIFIED", EXIT_PASS
    if info["level"] == "fail":
        print(f"[e2e] BOOT IDENTITY FAIL: {info['detail']}", file=sys.stderr, flush=True)
        return "BOOT-IDENTITY: FAIL", EXIT_FAIL
    print(f"[e2e] BOOT IDENTITY UNVERIFIABLE: {info['detail']}", file=sys.stderr, flush=True)
    return "BOOT-IDENTITY: UNVERIFIABLE", EXIT_UNVERIFIED


def mode_restore(_h: Harness) -> tuple[str, int]:
    art = Artifacts(keep=False)
    data = art.stale_manifest()
    if not data:
        warn("no backup manifest in .cache/e2e_backup — nothing to restore "
             "(the backup is removed after every successful run)")
        return "NOTHING-TO-DO", EXIT_PASS
    art.heal_stale()
    return "RESTORED", EXIT_PASS


# The kernel's first SERIAL line is init_serial's `[INFO] serial` (the
# "pagh ... booting (emergency console)" banner goes to the framebuffer only).
# Any kernel log tag therefore proves the ELF was entered; a panic tag counts
# too, so a kernel that dies before init_serial is not reported as "firmware
# never started".
KERNEL_BANNER = r"\[(?:INFO|WARN|ERROR|DEBUG|TRACE)\] |PANIC"
# OVMF/EDK2 debug builds (and some loaders) print this class of line. It is how a
# "firmware ran but never entered the kernel" boot is told apart from a kernel
# that was entered and stayed silent.
OVMF_SERIAL_HINTS = r"BdsDxe|TianoCore|EDK II|UEFI Interactive|EFI stub|TianoCore"


def _require_boot_serial(h: "Harness", label: str, timeout: float) -> None:
    """Fail fast when a booted guest writes nothing to serial.

    The 0-serial first boot (firmware never chain-loaded the staged ESP) used to
    surface only after the full shell timeout (~160 s) as a vague "shell never
    appeared". The kernel writes its first serial line (``[INFO] serial``, right
    after COM1 bring-up) within ~1 s of being entered, so the failure classes are
    distinguishable and are named separately — the operator's next action differs:

    * **firmware-not-started** — not one byte in ``timeout`` seconds: OVMF never
      started the staged ESP (boot entry/NVRAM, the -bios/pflash pair, or the
      staged tree). The OVMF argv and QEMU stderr are printed as evidence.
    * **firmware-ran, kernel absent** — serial has bytes but no kernel banner and
      carries OVMF/loader output: firmware/loader reached something, the kernel
      did not print.
    * **kernel-silent** — bytes but no recognisable loader output either.
    """
    assert h.guest is not None
    guest = h.guest
    deadline = time.time() + timeout
    while time.time() < deadline:
        text = guest.serial()
        if re.search(KERNEL_BANNER, text):
            return
        if guest.proc is not None and not guest.alive():
            raise HarnessError(
                f"desktop: QEMU exited during {label} (rc={guest.returncode()}) before "
                f"the kernel banner appeared; qemu stderr ({rel(guest.stderr_log)}):\n"
                f"{tail(read_text(guest.stderr_log))}")
        time.sleep(1.0)
    text = guest.serial()
    ovmf = " ".join(getattr(h, "ovmf_args", None) or [])
    argv = " ".join(guest.argv)
    stderr_tail = tail(read_text(guest.stderr_log))
    context = (f"\nOVMF args : {ovmf or '(none resolved)'}\n"
               f"QEMU argv : {argv}\n"
               f"qemu stderr ({rel(guest.stderr_log)}): {stderr_tail}")
    if not text:
        raise HarnessError(
            f"desktop: FIRMWARE DID NOT START THE STAGED ESP during {label}: serial "
            f"is empty after {timeout:.0f}s (0 bytes). The kernel writes its first "
            f"serial line within ~1 s of entry, so nothing reached the kernel: check "
            f"the OVMF boot entry/NVRAM, the -bios/pflash pair, and the staged ESP "
            f"tree." +
            context)
    if re.search(OVMF_SERIAL_HINTS, text):
        raise HarnessError(
            f"desktop: firmware ran but never entered the kernel during {label}: "
            f"{len(text)} serial bytes, no kernel log line after {timeout:.0f}s, and "
            f"OVMF/loader output is present. The staged ESP did not boot the kernel." +
            context)
    raise HarnessError(
        f"desktop: KERNEL SILENT during {label}: {len(text)} serial bytes but no "
        f"kernel log line appeared after {timeout:.0f}s (firmware/loader printed, the "
        f"kernel did not).\nserial tail:\n{tail(text)}" + context)


# Binaries the desktop acceptance injects into the pagh-owned ext2. ``pd`` is the
# compositor (also exposed as ../../mnt/pd for the on-disk recipe); ``pagh-files``
# and ``pagh-terminal`` are the REAL userland programs of the ordinary image.
# ``pagh-desktop-demo`` is test-only and injected for ``--legacy-demo`` alone, so
# a green default run also proves the shipped path does not carry the demo client.
_DESKTOP_INJECTED = ("pd", "pagh-desktop-demo", "pagh-files", "pagh-terminal")

# The real scenario's disk: everything except the demo client.
_DESKTOP_REAL_INJECTED = ("pd", "pagh-files", "pagh-terminal")

# The guest shell's line editor caps a command at MAX_CMD_LEN = 256 BYTES
# (src/shell/editor.rs:16, R11.1) and silently drops the rest while the echo
# still shows it. Every command below goes through `_desktop_shell_cap`, which
# refuses to type a truncated one.
SHELL_MAX_CMD_LEN = 256
# Evidence directory of the launched `--launch-target`. Short on purpose: it is
# part of a compositor command line that has to fit the shell cap above.
LAUNCH_EVIDENCE = "/mnt/ev"
# Lifetime of the dedicated type-13 compositor. It must outlive the autostart
# requester (window + focus), the chord, and the spawned target's own PNG run:
# under TCG that is ~40 s typical and the slow-scene path the acceptance already
# documents can take ~90 s, so 180 s keeps a wide margin. `--exit-after-ms` is the
# fallback: the phase normally parks the session with one ^Z for the foreground
# group (see _desktop_type13_phase).
TYPE13_PD_MS = 180_000


def _desktop_bins(skip_build: bool, legacy_demo: bool = False) -> dict[str, pathlib.Path]:
    """Build/locate the static musl binaries the desktop acceptance needs.

    The compositor pair comes from the crate's own ``build-static.sh``. The REAL
    clients (pagh-files, pagh-terminal) are built through the repo's generic
    ``tools/build-rust-app.sh``, which installs them into ``rust-apps/out``:
    building them here is the point of S2 — the acceptance must run the shipped
    Files/Terminal binaries, not the demo client.
    """
    desktop = ROOT / "rust-apps" / "pagh-desktop"
    script = desktop / "build-static.sh"
    if not script.is_file():
        raise SetupError(f"desktop: {script} missing")
    if not skip_build:
        log("desktop: building static pagh-desktop compositor binaries ...")
        proc = subprocess.run([str(script)], cwd=desktop, capture_output=True, text=True)
        if proc.returncode != 0:
            tail_out = (proc.stderr or proc.stdout).strip().splitlines()[-8:]
            raise SetupError("desktop build failed: " + " | ".join(tail_out))
        builder = ROOT / "tools" / "build-rust-app.sh"
        for crate in ("pagh-files", "pagh-terminal"):
            log(f"desktop: building static {crate} client ...")
            proc = subprocess.run([str(builder), str(ROOT / "rust-apps" / crate)],
                                  cwd=ROOT, capture_output=True, text=True)
            if proc.returncode != 0:
                tail_out = (proc.stderr or proc.stdout).strip().splitlines()[-8:]
                raise SetupError(f"desktop: {crate} build failed: " + " | ".join(tail_out))
    out = desktop / "target" / "x86_64-unknown-linux-musl" / "release"
    bins = {
        "pd": out / "pagh-desktop",
        "pagh-desktop-demo": out / "pagh-desktop-demo",
        "pagh-files": ROOT / "rust-apps" / "out" / "pagh-files",
        "pagh-terminal": ROOT / "rust-apps" / "out" / "pagh-terminal",
    }
    # The demo client is required only by --legacy-demo; the ordinary scenario
    # must not depend on it even being present.
    if not legacy_demo:
        bins = {name: path for name, path in bins.items()
                if name in _DESKTOP_REAL_INJECTED}
    for name, path in bins.items():
        if not path.is_file():
            raise SetupError(f"desktop binary missing: {path} ({name})")
    return bins


def _debugfs_stat(image: pathlib.Path, name: str) -> str | None:
    proc = subprocess.run(
        ["debugfs", "-R", f"stat /{name}", str(image)],
        capture_output=True, text=True,
    )
    if proc.returncode != 0 or "File not found" in (proc.stdout + proc.stderr):
        return None
    return proc.stdout


def _desktop_inject(image: pathlib.Path, bins: dict[str, pathlib.Path]) -> None:
    """Write every static binary into the kernel-owned ext2 as an 0755 file."""
    for name, src in bins.items():
        proc = subprocess.run(
            ["debugfs", "-w", "-R", f"write {src} /{name}", str(image)],
            capture_output=True, text=True,
        )
        if proc.returncode != 0:
            raise SetupError(f"debugfs write {name} failed: {proc.stderr.strip()}")
        proc = subprocess.run(
            ["debugfs", "-w", "-R", f"sif /{name} mode 0100755", str(image)],
            capture_output=True, text=True,
        )
        if proc.returncode != 0:
            raise SetupError(f"debugfs chmod {name} failed: {proc.stderr.strip()}")
        stat = _debugfs_stat(image, name)
        if stat is None or "Mode:  0755" not in stat:
            raise SetupError(f"debugfs: /{name} is not executable after injection")


def _desktop_disk_ready(image: pathlib.Path, bins: dict[str, pathlib.Path]) -> bool:
    """True when a reusable desktop image already carries exactly this scenario's binaries.

    The ordinary path requires the demo client to be ABSENT: a reused image left
    by an earlier ``--legacy-demo`` run is rebuilt, so a green default run is
    evidence that the real desktop does not carry the demo binary at all.
    """
    if not image.is_file():
        return False
    for name in bins:
        stat = _debugfs_stat(image, name)
        if stat is None or "Mode:  0755" not in stat:
            return False
    if "pagh-desktop-demo" not in bins and _debugfs_stat(image, "pagh-desktop-demo") is not None:
        return False
    return True


def _desktop_prepare_disk(h: "Harness", image: pathlib.Path,
                          bins: dict[str, pathlib.Path],
                          size_mb: int = 64) -> None:
    """Create a pagh-owned ext2 volume, then inject the binaries with debugfs.

    The kernel only mounts a volume carrying its WAL superblock, and a host
    ``mkfs.ext2`` image does not have one. So the first boot lets the kernel
    format a blank whole-disk image itself (the normal first-boot path), QEMU is
    stopped, and the static binaries are written into that already-owned ext2
    with debugfs. The second boot mounts it without any prompt.

    The first boot is also where the 0-serial failure class shows up, so it is
    guarded by the fail-fast serial check (instead of waiting the full shell
    timeout for a firmware that never started the staged ESP).
    """
    if not shutil.which("qemu-img") or not shutil.which("debugfs"):
        raise SetupError("desktop: qemu-img and debugfs are required")
    image.parent.mkdir(parents=True, exist_ok=True)
    try:
        image.unlink()
    except FileNotFoundError:
        pass
    run_checked([shutil.which("qemu-img"), "create", "-f", "raw", str(image), f"{size_mb}M"],
                "qemu-img create (desktop format)", timeout=60)
    log("desktop: first boot on a blank disk to let the kernel format ext2+WAL")
    h.boot(need_keyboard=True, disk=image, net=False)
    _require_boot_serial(h, "first boot (blank disk -> ext2 format)",
                         h.a.serial_start_timeout)
    assert h.guest is not None and h.kb is not None
    if not wait_for_shell(h.guest, h.kb, h.a, h.a.boot_timeout):
        raise HarnessError(f"desktop: shell never appeared on the blank disk; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    if wait_for(h.guest, [r"ext2 mounted at /mnt"], 30.0, label="ext2 mount") is None:
        raise HarnessError("desktop: kernel did not mount the freshly formatted volume")
    time.sleep(2.0)
    h.guest.stop()
    h.guest = None
    h.kb.close()
    h.kb = None
    if not image.is_file():
        raise SetupError("desktop: formatted disk image disappeared")
    _desktop_inject(image, bins)
    log("desktop: injected real clients + compositor into " + rel(image))


def mode_desktop(h: "Harness") -> tuple[str, int]:
    """Desktop acceptance on the real kernel ABI.

    Default path (S2): boots a pagh-owned disk carrying the compositor
    (``/mnt/pd``) and the REAL applications ``/mnt/pagh-files`` and
    ``/mnt/pagh-terminal``, then proves with serial markers and the QEMU
    framebuffer that

    * the fbdev backend opened ``/dev/fb0``, read both ioctl structs, mapped the
      scanout and survived its selfcheck; the evdev backend decoded real
      keyboard (F10) and relative-mouse (REL, BTN_LEFT) events;
    * pagh-files connected over PDP/1 and its window was drawn on screen;
    * a real, focused pagh-files client (started by the compositor through
      ``--autostart`` -> ``launch_targets``) sent PDP/1 ``launch`` (type 13) with
      its global Alt+Shift+F4, and the compositor spawned the configured
      ``--launch-target`` — the real pagh-files binary in headless mode, whose
      PNG under /mnt is the evidence. This runs in its own bounded foreground
      compositor; see ``_desktop_type13_phase`` for why;
    * pagh-terminal connected as a second window (the #138 private shell
      session; the ``--vt``/``--vt-input`` VT mirror stays as the fallback) and
      keeps committing frames (cursor blink);
    * the serial shell survives all of it, the kernel console stays suspended
      (fbdev takeover), and no panic/exception/ENOSYS appears.

    ``--legacy-demo`` keeps the previous demo-client scenario (pagh-desktop-demo
    + ``--spawn-demo``) for regression coverage of the test-only fallback; the
    ordinary image recipe in ``rust-apps/pagh-desktop/desktop-autorun`` starts
    real ``--launch-target`` entries and never the demo client.
    """
    a = h.a
    bins = _desktop_bins(a.skip_build, a.legacy_demo)
    disk = CACHE / "e2e_desktop_disk.img"
    if not (a.reuse_desktop_disk and _desktop_disk_ready(disk, bins)):
        if a.reuse_desktop_disk:
            warn(f"--reuse-desktop-disk: {rel(disk)} is missing one of "
                 f"{', '.join(bins)}; preparing it from scratch")
        _desktop_prepare_disk(h, disk, bins)
    else:
        log(f"desktop: reusing {rel(disk)}")

    h.boot(need_keyboard=False, disk=disk, net=False)
    assert h.guest is not None
    _require_boot_serial(h, "desktop boot (prepared image)", a.serial_start_timeout)
    guest = h.guest
    kb = QemuShotKeyboard(h.monitor, a.key_delay)
    try:
        kb.connect(timeout=min(a.boot_timeout, 180.0))
        if not wait_for_shell(guest, kb, a, a.boot_timeout):
            raise HarnessError(f"desktop: shell prompt never appeared; "
                               f"serial tail:\n{tail(guest.serial())}")
        baseline = CACHE / "e2e_desktop_shell.png"
        kb.screenshot(baseline)
        ok = _desktop_abi_phase(h, guest, kb, baseline)
        if a.legacy_demo:
            ok &= _desktop_demo_child_phase(h, guest, kb)
        else:
            ok &= _desktop_real_apps(h, guest, kb)
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    finally:
        kb.close()


# ── terminal UX/lifecycle live acceptance (stage 4) ──────────────────────────


def _termux_ppm(kb: "QemuShotKeyboard", path: pathlib.Path) -> tuple[int, int, bytes]:
    """Framebuffer dump as raw RGB (PPM), for pointer calibration/diffing."""
    if path.exists():
        path.unlink()
    kb._guard("screendump ppm", kb.mon.command, f"screendump {path}")
    deadline = time.time() + 30.0
    while time.time() < deadline:
        if path.exists() and path.stat().st_size > 0:
            time.sleep(0.25)  # QEMU finishes flushing the file
            return ppm_rgb(path)
        time.sleep(0.1)
    raise HarnessError(f"termux: screendump produced no {path}")


class TermuxPointer:
    """Tracked relative pointer over the compositor's absolute pointer.

    QEMU's monitor has no absolute pointing device for PS/2, so the acceptance
    must move the pointer by deltas. The compositor starts its pointer at the
    screen centre; `calibrate` confirms the QEMU-unit -> pixel factor by moving
    once and locating the cursor in two framebuffer dumps, so every later click
    is aimed, not guessed.
    """

    def __init__(self, h: "Harness", kb: "QemuShotKeyboard", w: int, hgt: int) -> None:
        self.h = h
        self.kb = kb
        self.w = w
        self.hgt = hgt
        self.x = w // 2
        self.y = hgt // 2
        self.scale_x = 1.0
        self.scale_y = 1.0

    def _rel(self, dx: float, dy: float) -> None:
        """Move in small chunks.

        One huge `input-send-event` becomes several PS/2 packets (QEMU clamps a
        packet to +-127) and under TCG the 8042 output queue/interrupt path
        drops bytes when they arrive faster than the guest drains them. A human
        mouse never moves 300 px in one report either, so chunking is both the
        honest model and the reliable one.
        """
        if not dx and not dy:
            return
        steps = max(1, int(max(abs(dx), abs(dy)) // 24) + 1)
        for step in range(1, steps + 1):
            x0 = round(dx * (step - 1) / steps)
            x1 = round(dx * step / steps)
            y0 = round(dy * (step - 1) / steps)
            y1 = round(dy * step / steps)
            sx, sy = int(x1 - x0), int(y1 - y0)
            if sx or sy:
                self.h.qmp.rel(sx, sy)
            time.sleep(0.05)

    def calibrate(self) -> tuple[float, float]:
        a = _termux_ppm(self.kb, CACHE / "termux_ptr_a.ppm")
        w, hgt, ra = a
        ox, oy = w // 2, hgt // 2
        # Move UP-LEFT: the new sprite then lands in the upper-left quadrant,
        # where the old sprite (which spans ox..ox+12, oy..oy+18) cannot appear.
        # Taking the minimum x/y of that quadrant gives the arrow tip = pointer,
        # and the observed displacement reveals QEMU's relative-unit scale.
        for req_x, req_y in ((-300, -200), (-600, -400)):
            self._rel(req_x, req_y)
            time.sleep(0.8)
            b = _termux_ppm(self.kb, CACHE / "termux_ptr_b.ppm")
            _, _, rb = b
            far = []
            for y in range(0, max(1, oy - 30), 2):
                row = y * w * 3
                for x in range(0, max(1, ox - 40), 2):
                    off = row + x * 3
                    if ra[off:off + 3] != rb[off:off + 3]:
                        far.append((x, y))
            if not far:
                log(f"termux: pointer calibration: rel({req_x},{req_y}) moved nothing")
                continue
            tip_x = min(x for x, _ in far)
            tip_y = min(y for _, y in far)
            observed = (ox - tip_x, oy - tip_y)
            # NOT a multiplicative scale: the shortfall is random PS/2 packet
            # loss under TCG, so dividing by it would overshoot every later move
            # (observed ~85 px drift after four moves). Keep 1:1 and use
            # `home_pointer` + closed-loop aim where pixel accuracy matters.
            self.scale_x = self.scale_y = 1.0
            self.x, self.y = tip_x, tip_y
            log(f"termux: pointer rel({req_x},{req_y}) -> ({tip_x},{tip_y}) "
                f"(observed {observed}); using 1:1 + closed-loop aim")
            return 1.0, 1.0
        raise HarnessError("termux: the pointer does not move the compositor "
                           "(no changed pixels for rel(-300,-200) or rel(-600,-400))")

    def move_to(self, x: int, y: int) -> None:
        x = max(0, min(self.w - 1, int(x)))
        y = max(0, min(self.hgt - 1, int(y)))
        self._rel((x - self.x) / self.scale_x, (y - self.y) / self.scale_y)
        self.x, self.y = x, y

    def _locate_after_probe(self, before, after) -> tuple[int, int] | None:
        """Return the cursor tip in `after` after a probe moved it +40 px.

        The diff contains BOTH the old and the new sprite. The new one is the
        rightmost cluster (probe direction is +x), so take the rightmost 14 px
        band and its top-left point — the arrow tip. Tracking error does not
        matter: the band is relative to the observed pixels, not to the model.
        """
        w, hgt = before[0], before[1]
        ra, rb = before[2], after[2]
        pts = []
        for y in range(0, hgt - 60, 2):
            row = y * w * 3
            for x in range(0, w, 2):
                off = row + x * 3
                if ra[off:off + 3] != rb[off:off + 3]:
                    pts.append((x, y))
        if not pts:
            return None
        max_x = max(x for x, _ in pts)
        band = [(x, y) for (x, y) in pts if x >= max_x - 14]
        if len(band) < 4:
            return None
        return min(x for x, _ in band), min(y for _, y in band)

    def home_pointer(self) -> None:
        """Push the pointer into the (0,0) clamp, then track from there.

        Relative units lose a few packets under TCG, so an absolute target can
        be dozens of pixels off after a long path. Overshooting into the clamp
        gives an exact known position without reading the screen.
        """
        for _ in range(12):
            self.h.qmp.rel(-400, -300)
            time.sleep(0.03)
        time.sleep(0.2)
        self.x, self.y = 0, 0

    def aim_to(self, x: int, y: int, tries: int = 6) -> bool:
        """Closed-loop move: verify the cursor position from the framebuffer.

        Open-loop tracking drifts (PS/2 drops packets under TCG), and a click on
        the 22x22 title-bar close button must not drift. Each attempt moves,
        probes +40 px, locates the sprite in two dumps, and corrects.
        """
        for _ in range(tries):
            self.move_to(x, y)
            before = _termux_ppm(self.kb, CACHE / "termux_aim_a.ppm")
            self._rel(40, 0)
            after = _termux_ppm(self.kb, CACHE / "termux_aim_b.ppm")
            found = self._locate_after_probe(before, after)
            if found is None:
                continue
            # The probe left the physical pointer +40 px to the right; step back
            # before clicking or correcting, otherwise the click lands on the
            # neighbouring title-bar button.
            self._rel(-40, 0)
            time.sleep(0.15)
            self.x, self.y = found[0] - 40, found[1]
            if abs(self.x - x) <= 9 and abs(self.y - y) <= 9:
                return True
        return False

    def click(self, x: int, y: int) -> None:
        self.move_to(x, y)
        self.h.qmp.button("left", True)
        time.sleep(0.1)
        self.h.qmp.button("left", False)
        time.sleep(0.25)

    def click_aimed(self, x: int, y: int) -> bool:
        aimed = self.aim_to(x, y)
        self.h.qmp.button("left", True)
        time.sleep(0.1)
        self.h.qmp.button("left", False)
        time.sleep(0.3)
        return aimed

    def drag(self, x0: int, y0: int, x1: int, y1: int) -> None:
        self.move_to(x0, y0)
        self.h.qmp.button("left", True)
        time.sleep(0.12)
        # Several intermediate moves: the kernel selection follows every record.
        steps = 6
        for step in range(1, steps + 1):
            self.move_to(x0 + (x1 - x0) * step // steps, y0 + (y1 - y0) * step // steps)
        time.sleep(0.1)
        self.h.qmp.button("left", False)
        time.sleep(0.25)

    def wheel(self, notches: int) -> None:
        self.h.qmp.wheel(notches)
        time.sleep(0.3)


def _termux_line(kb: "QemuShotKeyboard", qmp: "QmpClient", line: str,
                 settle: float = 0.9) -> None:
    """Type one shell line and press Enter (HMP text + QMP for shifted braces)."""
    _desktop_type(kb, qmp, line)
    kb.key("ret")
    time.sleep(settle)


def _termux_wait_stable(kb: "QemuShotKeyboard", timeout: float = 15.0,
                        quiet: float = 0.5) -> tuple[int, int, bytes]:
    """Wait until two consecutive framebuffer dumps are identical.

    `help` prints a screenful under TCG and can outlive a fixed settle; a wheel
    sent mid-command is absorbed by the shell's prompt-boundary reset, which
    looks like "the wheel does nothing". Stability is measurable in the frame,
    so the test waits for it instead of guessing a delay.
    """
    prev = _termux_ppm(kb, CACHE / "termux_stable_a.ppm")
    deadline = time.time() + timeout
    while time.time() < deadline:
        time.sleep(quiet)
        cur = _termux_ppm(kb, CACHE / "termux_stable_b.ppm")
        if _termux_diff_samples(prev, cur) < 20:
            return cur
        prev = cur
    return prev


def _termux_diff_samples(a: tuple[int, int, bytes], b: tuple[int, int, bytes]) -> int:
    """Coarse pixel-difference count between two framebuffer dumps (step 4)."""
    if a[0] != b[0] or a[1] != b[1]:
        raise HarnessError("termux: PPM size mismatch")
    w, hgt = a[0], a[1]
    changed = 0
    # Exclude the bottom status strip: its clock/uptime ticks every second and
    # would make "stable" unreachable (and the wheel diff noisy).
    for y in range(0, max(1, hgt - 60), 4):
        row = y * w * 3
        for x in range(0, w, 4):
            off = row + x * 3
            if a[2][off:off + 3] != b[2][off:off + 3]:
                changed += 1
    return changed


def _termux_shot(kb: "QemuShotKeyboard", path: pathlib.Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    kb.screenshot(path)


def _termux_marker_binary() -> pathlib.Path:
    """Assemble tools/termux_marker.c into a freestanding static ELF.

    The kernel shell has no `>` redirection (it echoes the whole argument list),
    so "the typed command really ran" is proven by this helper: it appends its
    arguments to a file. gcc is only a build tool, as in the groups probe.
    """
    return _freestanding_probe_binary(CACHE, "termux_marker", output_name="termux-marker")


def _termux_debugfs_cat(image: pathlib.Path, name: str) -> str:
    proc = subprocess.run(["debugfs", "-R", f"cat /{name}", str(image)],
                          capture_output=True, text=True)
    if proc.returncode != 0:
        return ""
    return proc.stdout


def _first_line(text: str, needle: str) -> str:
    for line in text.splitlines():
        if needle in line:
            return line.strip()[:160]
    return "not found"


TERMUX_CLOSE_CYCLES = 20


# ── stage 2: the desktop terminal window IS a full kernel-shell session ──────
#
# THE CLAIM THIS MODE PINS DOWN: the window pagh-terminal opens is not a mirror
# and not a userspace shell — it is a second kernel console (session 1, #148)
# whose REPL, command registry, PATH fallback (#158), editor and job handoff are
# the boot shell's own code. So every command in `src/shell/registry.rs` must
# work *in the window*, and `nano`/`fastfetch`/`lxrun nano` must run from a bare
# name because the shell does the PATH search.
#
# Two evidence channels, because one alone cannot falsify a routing bug:
#   * the QEMU framebuffer (one PNG per command) shows the command's OUTPUT in
#     the window, which is what a human sees;
#   * serial carries `[DIAG] window session=1 command=…/done=…` (kernel half in
#     this branch) — the machine-readable proof that the line reached the
#     window's session shell and returned, NOT the boot shell. Kernel-shell
#     commands print nothing on serial, so any of their output appearing there
#     is exactly the leak this mode fails on.
#
# The window API used here is the shipped one: PDP/1 over AF_UNIX for the
# window, `/dev/vtfb1` (+ `mmap`) for pixels and `/dev/vtinput1` for keys.

_TERMWINDOW_INJECTED = ("pd", "pagh-terminal")


def _termwindow_write_text(image: pathlib.Path, guest_path: str, text: str) -> None:
    """Write a small text file into the ext2 image the guest mounts at /mnt."""
    host_tmp = CACHE / ("debugfs-" + guest_path.strip("/").replace("/", "-"))
    host_tmp.write_text(text, encoding="utf-8")
    # A reused image already carries the previous run's copy; debugfs refuses to
    # overwrite, so drop it first (missing file is fine).
    subprocess.run(["debugfs", "-w", "-R", f"rm {guest_path}", str(image)],
                   capture_output=True, text=True)
    proc = subprocess.run(["debugfs", "-w", "-R",
                           f"write {host_tmp} {guest_path}", str(image)],
                          capture_output=True, text=True)
    if proc.returncode != 0 or "File exists" in (proc.stdout + proc.stderr):
        raise SetupError(f"debugfs write {guest_path} failed: "
                         f"{(proc.stdout or '') + (proc.stderr or '')}")


def _termwindow_rm(image: pathlib.Path, path: str) -> None:
    """Remove a guest file from the ext2 image (missing file is fine)."""
    subprocess.run(["debugfs", "-w", "-R", f"rm {path}", str(image)],
                   capture_output=True, text=True)


def _termwindow_read(image: pathlib.Path, path: str) -> str | None:
    """Read one file straight out of the ext2 image the guest just wrote.

    `/mnt` in the guest IS this image, so this is the ground truth for "nano
    saved the file" — stronger than reading pixels, and it needs no guest tool.
    """
    proc = subprocess.run(["debugfs", "-R", f"cat {path}", str(image)],
                          capture_output=True, text=True)
    blob = (proc.stdout or "") + (proc.stderr or "")
    if proc.returncode != 0 or "File not found" in blob:
        return None
    return proc.stdout


def mode_termwindow(h: "Harness") -> tuple[str, int]:
    """Stage-2 acceptance: a full kernel shell, with its output, inside a window.

    Flow: the compositor runs on the real fbdev/evdev ABI (parked in the
    background so the boot shell is not its foreground), then the shipped
    `pagh-terminal` attaches to `/dev/vtfb1` + `/dev/vtinput1`. Everything typed
    afterwards goes through evdev -> PDP/1 -> the client -> `/dev/vtinput1` ->
    the session ring, i.e. exactly the user's path; the harness only clicks the
    window to focus it and then types on the emulated keyboard.
    """
    a = h.a
    bins = _desktop_bins(a.skip_build)
    disk = CACHE / f"e2e_termwindow_disk_{a.disk_mb}mb.img"
    if not (a.reuse_termwindow_disk and _desktop_disk_ready(disk, bins)):
        if a.reuse_termwindow_disk:
            warn("termwindow: --reuse-termwindow-disk is not usable; rebuilding it")
        # The distro step installs Debian packages into this volume; 64 MiB (the
        # desktop-mode default) is only enough for the injected binaries.
        _desktop_prepare_disk(h, disk, bins, size_mb=a.disk_mb)
    else:
        log(f"termwindow: reusing {rel(disk)}")

    # The compositor command goes in through `/mnt/etc/autorun`, not through the
    # emulated keyboard: the launch-target spec contains `{socket}`, whose
    # shifted braces forced a QMP chord, and a chord whose release is lost under
    # TCG leaves Ctrl/Shift stuck on QEMU's keyboard — the guest then turns the
    # next `c` into a real ^C. Autorun is also the shipped desktop recipe
    # (`rust-apps/pagh-desktop/desktop-autorun`).
    autorun = (f"lxrun /mnt/pd --backend fbdev --input evdev --quiet --full-render "
               # `{socket}` is the compositor's placeholder; without it the server
               # appends `--connect <socket>`, which the kernel-session client
               # rejects (that flag belongs to pagh-files).
               f"--launch-target terminal=/mnt/pagh-terminal|--socket|{{socket}}"
               f"|--size|{a.term_size}|--log-file|/mnt/term.log "
               f"--autostart terminal "
               f"--exit-after-ms {a.pd_lifetime_ms} --selfcheck-ms {a.selfcheck_ms}\n")
    _termwindow_write_text(disk, "/etc/autorun", autorun)
    # A previous (possibly interrupted) run leaves nano's lock file and the saved
    # buffers behind; nano then opens with "File ... is being edited by root ...
    # open anyway?" and the editor never reaches its normal loop. Same names are
    # used every run, so clear them before booting.
    for stale in ("/.linux-nano.txt.swp", "/linux-nano.txt",
                  "/win-nano.txt", "/win-nano.txt.bak"):
        _termwindow_rm(disk, stale)
    log(f"autorun: {autorun.strip()}")

    h.boot(need_keyboard=False, disk=disk, net=not a.no_net)
    assert h.guest is not None
    _require_boot_serial(h, "termwindow boot", a.serial_start_timeout)
    guest = h.guest
    kb = QemuShotKeyboard(h.monitor, a.key_delay)
    ok = True
    shots: list[pathlib.Path] = []

    def shot(name: str) -> pathlib.Path:
        path = CACHE / f"termwindow-{name}.png"
        kb.screenshot(path)
        shots.append(path)
        return path

    def mark() -> int:
        return len(guest.serial())

    def wait_new(offset: int, patterns, timeout: float, label: str) -> str | None:
        deadline = time.time() + timeout
        compiled = [re.compile(pat) for pat in patterns]
        while time.time() < deadline:
            text = guest.serial()[offset:]
            for pat in compiled:
                if pat.search(text):
                    return pat.pattern
            if guest.proc is not None and not guest.alive():
                raise HarnessError(f"QEMU exited before the {label}; serial tail:\n"
                                   f"{tail(guest.serial())}")
            time.sleep(0.5)
        return None

    def diag(name: str, phase: str = "done") -> str:
        return rf"\[DIAG\] window session=1 {phase}={re.escape(name)}"

    def run_in_window(slug: str, command: str, name: str,
                      timeout: float | None = None) -> bool:
        """Type one line into the focused window and require its DIAG round trip."""
        limit = a.cmd_timeout if timeout is None else timeout
        offset = mark()
        log(f"window command: {command}")
        kb.text(command)
        kb.key("ret")
        # Two waits, but a failed start must not burn the whole completion
        # budget: the DIAG "command=" line is written by the session shell
        # BEFORE the handler runs, so its absence means the keystrokes never
        # reached the window at all.
        started = wait_new(offset, [diag(name, "command")], min(30.0, limit), f"{slug} start")
        finished = None
        if started is not None:
            finished = wait_new(offset, [diag(name, "done")], limit, f"{slug} completion")
        time.sleep(a.settle_shot)
        shot(slug)
        line = regex_first(diag(name, "done"), guest.serial()[offset:]) or ""
        return h.check(f"{slug}: `{command}` ran in the window session shell",
                       started is not None and finished is not None,
                       line or (f"reached the shell but never returned (timeout {limit:.0f}s)"
                                if started else f"no {name} DIAG round trip"))

    try:
        kb.connect(timeout=min(a.boot_timeout, 180.0))
        if h.qmp is None:
            h.qmp = QmpClient(h.qmp_path)
            h.qmp.connect()
        # Autorun runs before the first prompt, so the marker to wait for is the
        # compositor's own, not `pagh:/>`.
        offset = mark()
        landed = wait_new(offset, [r"\[autorun\] lxrun /mnt/pd"], a.boot_timeout,
                          "autorun compositor")
        ok &= h.check("autorun started the compositor (no typing involved)",
                      landed is not None, "[autorun] lxrun /mnt/pd" if landed else "no autorun line")
        selfcheck = wait_new(offset, [r"pagh-desktop: fbdev selfcheck (PASS|FAIL)"],
                             180.0, "compositor selfcheck")
        text = guest.serial()[offset:]
        # `--quiet` keeps per-client diagnostics off the console (TOSTOP), so the
        # backend/input lines are absent by design; the takeover line and the
        # selfcheck are the fbdev/evdev evidence.
        ok &= h.check("compositor opened /dev/fb0 (takeover) and /dev/input/event0",
                      "/dev/fb0 opened" in text,
                      regex_first(r"\[FB\] /dev/fb0 opened[^\r\n]*", text) or "no /dev/fb0 line")
        ok &= h.check("compositor selfcheck PASS", "fbdev selfcheck PASS" in text,
                      regex_first(r"pagh-desktop: fbdev selfcheck[^\r\n]*", text) or "FAIL")

        shot("00-desktop")
        # ── the shipped kernel-session terminal window ──
        # The compositor's launch-target execve is the serial proof that the
        # configured client (not a demo/stub) started; opening /dev/vtfb1 then
        # spawns kernel-shell session 1.
        started = wait_new(offset, [r"execve pid=\d+ '/mnt/pagh-terminal'"], 120.0,
                           "terminal client exec")
        ok &= h.check("compositor launched the real /mnt/pagh-terminal window",
                      started is not None, started or "no execve line for pagh-terminal")
        # Focus: pointer homing, then a click inside the window content. The
        # window is placed by the compositor (cascade origin, clamped); a click
        # at (500, 350) is inside any content area this scenario creates.
        for _ in range(24):
            h.qmp.rel(-100, -100)
            time.sleep(0.02)
        for _ in range(10):
            h.qmp.rel(50, 35)
            time.sleep(0.02)
        h.qmp.button("left", True)
        time.sleep(0.15)
        h.qmp.button("left", False)
        # The first printable key still reaches the boot ring before the client
        # writes /dev/vtinput1 and claims ownership; burn it on a space so the
        # boot shell's line editor never accumulates a command.
        kb.key("spc")
        time.sleep(a.term_settle)
        window = shot("01-window")

        # ── every kernel-shell command the acceptance names ──
        cases = [
            ("02-df", "df", "df"),
            ("03-ps", "ps", "ps"),
            ("04-ps-ef", "ps -ef", "ps"),
            ("05-id", "id", "id"),
            ("06-id-un", "id -un", "id"),
            ("07-groups", "groups", "groups"),
            ("08-ls-la", "ls -la /mnt", "ls"),
            ("09-disk", "disk list", "disk"),
            ("10-clear", "clear", "clear"),
            ("11-help", "help", "help"),
        ]
        for slug, command, name in cases:
            ok &= run_in_window(slug, command, name)

        # ── kernel `nano`: open, edit, save, quit ──
        offset = mark()
        log("window command: nano /mnt/win-nano.txt")
        kb.text("nano /mnt/win-nano.txt")
        kb.key("ret")
        opened = wait_new(offset, [diag("nano", "command")], 45.0, "nano start")
        time.sleep(a.term_settle)
        shot("12-nano-open")
        kb.text("QTERM-NANO-OK")
        time.sleep(1.0)
        shot("13-nano-typed")
        kb.key("ctrl-s")                    # kernel nano: save (HMP chord)
        time.sleep(a.term_settle)
        shot("14-nano-saved")
        kb.key("ctrl-q")                    # kernel nano: quit (HMP chord)
        closed = wait_new(offset, [diag("nano", "done")], 60.0, "nano exit")
        ok &= h.check("kernel nano opened, edited, saved and returned to the shell",
                      opened is not None and closed is not None,
                      regex_first(diag("nano", "done"), guest.serial()[offset:]) or "no nano round trip")

        # ── distro userland: ppkg + bare-name `nano`/`fastfetch` ──
        linux_nano_exited = False
        if not a.no_distro:
            ok &= run_in_window("15-ppkg-update", "ppkg update", "ppkg",
                                timeout=a.ppkg_timeout)
            # ncurses-base carries the terminfo database nano looks up through
            # the TERMINFO the kernel exports; without it ncurses programs abort
            # with "Error opening terminal: xterm.".
            ok &= run_in_window("16-ppkg-install", "ppkg install nano fastfetch ncurses-base", "ppkg",
                                timeout=a.ppkg_timeout)

            # Cosmetic for the evidence frame: clear first so the compat VT's
            # cursor is at the top of the screen and fastfetch prints top-left
            # like neofetch. Without this, fastfetch starts at the current
            # prompt (normal terminal output lands at the bottom), and the VT's
            # first full repaint hides the console history above it. The
            # positioning itself is not a bug; the cleared screen is simply the
            # honest showcase for the screenshot.
            ok &= run_in_window("18c-clear", "clear", "clear")

            # Bare `fastfetch` first: no `lxrun` prefix, the shell resolves it in
            # PATH. It is independent of the interactive editor below, so a slow
            # TUI cannot starve the evidence for it.
            ok &= run_in_window("19-fastfetch", "fastfetch", "fastfetch",
                                timeout=180.0)
            time.sleep(5.0)
            shot("19b-fastfetch-settled")
            fastfetch_out = guest.serial()[offset:]
            ok &= h.check("bare `fastfetch` produced output (compat stdout on serial)",
                          len(fastfetch_out.strip()) > 120,
                          f"{len(fastfetch_out)} bytes after the command")
            # Identity, not just "it printed something": the OS and Kernel lines
            # name Pagh-OS (the UTS compat release may follow, but the name must
            # not be the Linux kernel's), and the Disk (/) total must be the ext2
            # volume's, not the guest's RAM. The old `statfs` fallback made the
            # disk total equal the Memory total; comparing the two strings is the
            # regression assertion for that bug. ANSI is stripped first: the
            # kernel console mirrors compat stdout to serial byte-for-byte,
            # colour escapes included, and a key is followed by a reset escape
            # before the `:` separator. The `Disk (/)` mount point also arrives
            # wrapped in an OSC-8 hyperlink (`\e]8;;file:///\e\\`), which is not
            # a CSI sequence and would otherwise split the key.
            plain_out = re.sub(
                r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-9;?]*[A-Za-z]",
                "", fastfetch_out)
            ok &= h.check("bare `fastfetch` shows Pagh-OS identity",
                          re.search(r"OS:\s+Pagh-OS\b", plain_out) is not None
                          and re.search(r"Kernel:\s+Pagh-OS\b", plain_out) is not None
                          and re.search(r"Kernel:\s+Linux\b", plain_out) is None,
                          "OS/Kernel lines: "
                          + (regex_first(r"(?m)^(OS|Kernel):.*$", plain_out) or "missing"))
            memory_total = re.search(
                r"Memory:\s+[\d.]+ \w+iB / ([\d.]+ \w+iB)", plain_out)
            disk_total = re.search(
                r"Disk \(/\):\s+[\d.]+ \w+iB / ([\d.]+ \w+iB)", plain_out)
            ok &= h.check("fastfetch Disk (/) is the ext2 volume, not RAM",
                          memory_total is not None and disk_total is not None
                          and memory_total.group(1) != disk_total.group(1),
                          f"memory={memory_total.group(1) if memory_total else '?'} "
                          f"disk={disk_total.group(1) if disk_total else '?'}")
            linux_nano_exited = closed is not None
            ok &= run_in_window("20-sync", "sync", "sync")

            # Linux nano by bare name through lxrun: Ctrl+O saves, Enter keeps the
            # name, Ctrl+X exits — the real ncurses binary, not the kernel editor.
            offset = mark()
            log("window command: lxrun nano /mnt/linux-nano.txt")
            kb.text("lxrun nano /mnt/linux-nano.txt")
            kb.key("ret")
            opened = wait_new(offset, [diag("lxrun", "command")], 60.0, "lxrun nano start")
            # Sync on the kernel's own evidence that the editor reached its raw
            # read loop: until then the tty line discipline (cooked, echoing)
            # owns the keys, and typing early made the whole line disappear into
            # a cooked read instead of the editor. The watchdog line is printed
            # for a compat process parked in read(2), which is exactly nano
            # waiting for a key.
            editor_ready = wait_new(offset, [r"\[WATCHDOG\] pid=\d+ stuck in syscall read"],
                                    240.0, "Linux nano read loop")
            ok &= h.check("Linux nano reached its input loop (kernel watchdog read(2))",
                          editor_ready is not None,
                          editor_ready or "nano never blocked in read(2)")
            time.sleep(3.0)
            shot("17-lxrun-nano-open")
            kb.text("QTERM-LINUX-NANO-OK")
            time.sleep(4.0)
            shot("17b-lxrun-nano-typed")
            kb.key("ctrl-o")                # Linux nano: write out
            time.sleep(4.0)
            kb.key("ret")                   # accept the offered filename
            time.sleep(6.0)
            shot("18-lxrun-nano-saved")
            kb.key("ctrl-x")                # Linux nano: exit
            closed = wait_new(offset, [diag("lxrun", "done")], 180.0, "lxrun nano exit")
            # If nano had aborted, the text typed above would have landed on the
            # shell prompt and been dispatched as a command of its own — that
            # DIAG line is the negative control for "nano really held the input".
            shell_leak = regex_first(diag("QTERM-LINUX-NANO-OK"),
                                     guest.serial()[offset:])
            if closed is not None:
                ok &= h.check("`lxrun nano` (real Linux nano) held the input and exited",
                              shell_leak is None,
                              "typed text never reached the shell prompt"
                              if shell_leak is None
                              else "nano exited early; the typed text became a shell command")
            else:
                # docs/terminal-session.md §6.10 names this: drivers::vt has no
                # alternate screen / DEC modes, so a ncurses editor run through
                # lxrun stays a line-oriented program and its key handling is not
                # part of the stage-2 window-session contract. The editor DID
                # reach read(2) (checked above) — record "could not be decided",
                # never silently green.
                h.info_check(
                    "Linux ncurses editor keystrokes (VT alternate-screen gap, docs §6.10)",
                    "editor reached read(2) but did not accept Ctrl+O/Enter/Ctrl+X; "
                    "stage-2 window-session claims do not depend on it")


        # ── routing assertions on the serial log ──
        text = guest.serial()
        leaked = [needle for needle in ("1K-blocks", "STAT COMMAND", "uid=0(root)",
                                        "Available commands", "DEVICE      SIZE")
                  if needle in text]
        ok &= h.check("no kernel-shell command output leaked into the boot console",
                      not leaked, ", ".join(leaked) if leaked else "serial clean")
        crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE|SIGSEGV", text)
        ok &= h.check("no panic/exception/SIGSEGV in the guest", not crashes,
                      crashes[0] if crashes else "none")

        # Flush the ext2 journal before reading the image from the host.
        run_in_window("21-sync", "sync", "sync")

        # ── files written by nano are read straight from the image ──
        guest.stop()
        for name, needle in (("win-nano", "QTERM-NANO-OK"),
                             ("linux-nano", "QTERM-LINUX-NANO-OK")):
            if a.no_distro and name == "linux-nano":
                continue
            if name == "linux-nano" and not linux_nano_exited:
                continue
            content = _termwindow_read(disk, f"/{name}.txt")
            ok &= h.check(f"nano saved /mnt/{name}.txt (read back from the ext2 image)",
                          bool(content) and needle in (content or ""),
                          (content or "file missing").strip().splitlines()[0][:80]
                          if content else "file missing")
        h.metrics["window screenshots"] = ", ".join(rel(path) for path in shots)
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    finally:
        kb.close()



def mode_termux(h: "Harness") -> tuple[str, int]:
    """Stage-4 acceptance of the terminal window: UX + lifecycle, live.

    Runs the real compositor and the real pagh-terminal on a prepared disk and
    drives the window through QEMU's PS/2 keyboard/pointer. Every interaction
    ends with a command that writes a marker file on the ext2 data disk, so the
    verdict is read from the disk afterwards instead of from "the screen looked
    right": history recall, Home/End/backspace editing, mouse selection +
    Ctrl+Y paste, nano (alternate screen), exit -> notice -> Enter restart, 20
    close/reopen cycles and two-window input isolation all leave files or log
    lines. Screenshots are evidence; the serial must stay free of the typed
    text (that is the boot-VT isolation check).
    """
    a = h.a
    quick = os.environ.get("TERMUX_QUICK") == "1"
    bins = _desktop_bins(a.skip_build)
    disk = CACHE / "e2e_termux_disk.img"
    if not (a.reuse_desktop_disk and _desktop_disk_ready(disk, bins)):
        _desktop_prepare_disk(h, disk, bins)
    else:
        log(f"termux: reusing {rel(disk)}")

    marker = _termux_marker_binary()
    _debugfs_inject_exec(disk, marker, "marker", replace=True)
    # `--reuse-desktop-disk` must not inherit marker files from a previous run:
    # q1/q6/q7 are compared for exact/append counts, and a stale term.log would
    # satisfy the "server closed" count without a single close this run.
    for stale in ("q1", "q2", "q4", "q6", "q7", "q9one", "q9two", "r", "term.log"):
        subprocess.run(["debugfs", "-w", "-R", f"rm /{stale}", str(disk)],
                       capture_output=True, text=True)
    ev = CACHE / "termux_evidence"
    ev.mkdir(parents=True, exist_ok=True)
    h.boot(need_keyboard=False, disk=disk, net=False)
    assert h.guest is not None
    _require_boot_serial(h, "termux boot", a.serial_start_timeout)
    guest = h.guest
    kb = QemuShotKeyboard(h.monitor, 0.1)
    try:
        kb.connect(timeout=min(a.boot_timeout, 180.0))
        if not wait_for_shell(guest, kb, a, a.boot_timeout):
            raise HarnessError(f"termux: shell never appeared; serial tail:\n"
                               f"{tail(guest.serial())}")
        h.qmp = QmpClient(h.qmp_path)
        h.qmp.connect()
        _termux_shot(kb, ev / "00-boot-shell.png")

        pd_cmd = (
            f"rust /mnt/pd --backend fbdev --input evdev --quiet --full-render "
            f"--launch-target terminal=/mnt/pagh-terminal|--socket|{{socket}}"
            f"|--log-file|/mnt/term.log --exit-after-ms 3600000 --selfcheck-ms 500"
        )
        log(f"type: {pd_cmd}")
        _desktop_type(kb, h.qmp, pd_cmd)
        kb.key("ret")
        boot_off = len(guest.serial())
        if wait_for(guest, [r"pagh-desktop: fbdev selfcheck (PASS|FAIL)"], 120.0,
                    label="compositor selfcheck") is None:
            raise HarnessError("termux: compositor never reached its fbdev selfcheck")
        text = guest.serial()[boot_off:]
        h.check("compositor selfcheck PASS", "fbdev selfcheck PASS" in text,
                regex_first(r"pagh-desktop: fbdev selfcheck [^\r\n]*", text) or "")

        # Background the compositor: with a foreground compat process the kernel
        # routes /dev/vtinput writes to that process's stdin instead of the
        # session ring (documented boundary), so the window's input only works
        # once the shell owns the console again.
        _termux_shot(kb, ev / "01-desktop-foreground.png")
        h.qmp.keys(["ctrl", "z"])
        h.qmp.release_modifiers()
        parked = wait_for(guest, [r"\^Z"], 20.0, label="Ctrl+Z")
        h.check("compositor stops on Ctrl+Z", bool(parked), parked or "no ^Z marker")
        _desktop_restart_shell_line(kb)
        kb.text("bg")
        kb.key("ret")
        bg = wait_for(guest, [r"bg: \[\d+\]"], 20.0, label="bg")
        h.check("compositor resumes in the background", bool(bg), bg or "no bg marker")
        time.sleep(1.0)
        _termux_shot(kb, ev / "02-desktop-background.png")
        # Liveness probe: F10 opens the desktop menu. If the frame does not
        # change, the compositor is not running (a stopped job would make every
        # later mouse/keyboard step silently meaningless).
        before_probe = _termux_ppm(kb, CACHE / "termux_alive_a.ppm")
        kb.key("f10")
        time.sleep(0.8)
        _termux_shot(kb, ev / "02b-desktop-menu.png")
        after_probe = _termux_ppm(kb, CACHE / "termux_alive_b.ppm")
        changed_probe = 0
        for y in range(0, after_probe[1] - 60, 4):
            row = y * after_probe[0] * 3
            for x in range(0, after_probe[0], 4):
                off = row + x * 3
                if before_probe[2][off:off + 3] != after_probe[2][off:off + 3]:
                    changed_probe += 1
        h.check("desktop is running after Ctrl+Z/bg (F10 menu changes the frame)",
                changed_probe > 50, f"{changed_probe} changed samples")
        kb.key("esc")
        time.sleep(0.4)
        _termux_shot(kb, ev / "02c-desktop-menu-closed.png")

        # Screen geometry and pointer calibration before any window exists: the
        # terminal's blinking cursor would otherwise pollute the diff.
        w, hgt, _ = _termux_ppm(kb, CACHE / "termux_screen.ppm")
        pointer = TermuxPointer(h, kb, w, hgt)
        sx, sy = pointer.calibrate()
        log(f"termux: screen {w}x{hgt}, pointer scale {sx:.2f}/{sy:.2f}")
        h.check("pointer calibration is sane", 0.5 <= sx <= 2.0 and 0.5 <= sy <= 2.0,
                f"scale {sx:.2f}/{sy:.2f}")

        def open_terminal(tag: str, wait: float = 7.0) -> None:
            h.qmp.keys(["ctrl", "alt", "t"])
            h.qmp.release_modifiers()
            time.sleep(wait)
            pointer.move_to(5, 5)
            _termux_shot(kb, ev / f"{tag}.png")

        def focus_window(index: int) -> None:
            # Title bars do not overlap even when the cascaded frames do: the
            # second window starts 36 px lower, so window 1 is focused by a click
            # on its own title bar (y < second window's top).
            pointer.home_pointer()
            if index == 1:
                pointer.click_aimed(500, 80)
            else:
                pointer.click_aimed(700, 116)
            time.sleep(0.3)

        def close_window(index: int) -> None:
            pointer.home_pointer()
            if index == 1:
                closed = pointer.click_aimed(978, 80)
            else:
                closed = pointer.click_aimed(1020, 116)
            if not closed:
                log("termux: close-button aim did not converge; clicking anyway")
            time.sleep(2.2)

        # Window 1: history, editing, scrollback, selection, nano, exit/restart.
        open_terminal("03-terminal-open")
        _termux_shot(kb, ev / "04-terminal-banner.png")
        focus_window(1)
        _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q1 history-1")
        kb.key("up")
        time.sleep(0.3)
        _termux_shot(kb, ev / "05-history-recalled.png")
        kb.key("ret")
        time.sleep(0.8)
        _termux_shot(kb, ev / "06-history-rerun.png")

        # Home + right/insert + End + backspace: the resulting file NAME proves
        # Home/End (caret moved to start and back to the end) and its content
        # proves the insert position.
        # Type the command WITHOUT its verb, then Home + "lxrun " prefixes it:
        # if Home did not work the line would not start with a command, and the
        # marker file would not appear at all.
        _desktop_type(kb, h.qmp, "/mnt/marker /mnt/q2 B")
        kb.key("home")
        _desktop_type(kb, h.qmp, "lxrun ")
        kb.key("end")
        kb.key("backspace")
        _desktop_type(kb, h.qmp, "CD")
        _termux_shot(kb, ev / "07-editing-line.png")
        kb.key("ret")
        time.sleep(0.8)

        # Scrollback: a screenful of `help`, wheel up, then back to the live view.
        # The pixel diff is the proof: at the live bottom a no-op wheel leaves
        # the frame identical, so "frame changed after wheel-up" is the signal.
        _termux_line(kb, h.qmp, "help", settle=1.0)
        live_ppm = _termux_wait_stable(kb)
        _termux_shot(kb, ev / "08-help-screenful.png")
        pointer.home_pointer()
        pointer.move_to(w // 2, hgt // 2 - 100)
        # QEMU's `wheel-up` button pair is not delivered to the guest in this
        # build (measured: 0 frame change for both client signs), while
        # `wheel-down` scrolls. PageUp/PageDown are the second, independent path.
        pointer.wheel(-4)
        time.sleep(0.8)
        wheel_ppm = _termux_wait_stable(kb)
        _termux_shot(kb, ev / "09-scrollback-wheel.png")
        kb.key("pgup")
        time.sleep(0.5)
        pgup_ppm = _termux_wait_stable(kb)
        _termux_shot(kb, ev / "10-scrollback-pageup.png")
        kb.key("pgdn")
        time.sleep(0.5)
        pgdn_ppm = _termux_wait_stable(kb)
        _termux_shot(kb, ev / "10b-scrollback-pagedown.png")
        moved_wheel = _termux_diff_samples(live_ppm, wheel_ppm)
        moved_pgup = _termux_diff_samples(wheel_ppm, pgup_ppm)
        moved_pgdn = _termux_diff_samples(pgup_ppm, pgdn_ppm)
        h.check("scrollback moves by wheel and by PageUp/PageDown",
                moved_wheel > 500 and moved_pgup > 500 and moved_pgdn > 500,
                f"wheel={moved_wheel} pgup={moved_pgup} pgdn={moved_pgdn}")

        # Selection + Ctrl+Y paste: clear the screen, run an APPENDING command
        # (so a successful paste is visible as the second line of /mnt/q4), then
        # drag over the command line on row 0 and paste it.
        _termux_line(kb, h.qmp, "clear", settle=1.0)
        _termux_shot(kb, ev / "11-cleared-screen.png")
        _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q4 SEL")
        pointer.home_pointer()
        pointer.move_to(5, 5)
        _termux_shot(kb, ev / "12-before-selection.png")
        # Compositor input coordinates are CONTENT-relative (0..900, 0..600),
        # not screen-absolute: surface row 0 sits at the letterbox top
        # (600-562)/2 = 19 plus half a scaled cell.
        row0_y = (600 - 562) // 2 + 6
        pointer.drag(2, row0_y, 320, row0_y)
        _termux_shot(kb, ev / "13-selection.png")
        h.qmp.keys(["ctrl", "y"])
        h.qmp.release_modifiers()
        time.sleep(0.3)
        _termux_shot(kb, ev / "14-paste-ctrl-y.png")
        kb.key("ret")
        time.sleep(0.9)
        _termux_shot(kb, ev / "15-paste-executed.png")

        # nano: full-screen (kernel) editor, cursor keys + typing, Esc back.
        _termux_line(kb, h.qmp, "nano /tmp/qterm-nano.txt", settle=2.0)
        _termux_shot(kb, ev / "16-nano.png")
        for name in ("down", "down", "right", "right"):
            kb.key(name)
        _desktop_type(kb, h.qmp, "XYZ")
        _termux_shot(kb, ev / "17-nano-cursor-keys.png")
        # nano arms the first Esc when the buffer is dirty ("press ^Q again"),
        # so the second Esc leaves; the next shell command proves the return.
        kb.key("esc")
        time.sleep(0.4)
        kb.key("esc")
        time.sleep(1.0)
        _termux_shot(kb, ev / "18-nano-exit.png")
        _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q6 after-nano")

        # exit -> ENODEV notice -> Enter restarts the session in the same window.
        _termux_line(kb, h.qmp, "exit", settle=1.5)
        _termux_shot(kb, ev / "19-session-ended-notice.png")
        kb.key("ret")
        time.sleep(2.5)
        _termux_shot(kb, ev / "20-session-restarted.png")
        _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q7 after-restart")

        # Close/reopen x20: every reopen must run a command, so /mnt/r ends with
        # 20 lines. A crash (#PF/panic) or a failed respawn loses a line.
        # TERMUX_QUICK=1 skips the mouse-driven close/window legs for a shorter
        # UX-marker pass (used while iterating on pointer emulation).
        for cycle in (range(1, TERMUX_CLOSE_CYCLES + 1) if not quick else ()):
            close_window(1)
            if cycle % 5 == 0:
                _termux_shot(kb, ev / f"21-closed-{cycle:02d}.png")
            open_terminal(f"22-reopened-{cycle:02d}", wait=6.0)
            _termux_line(kb, h.qmp, f"echo C{cycle}>>/mnt/r", settle=1.2)
        _termux_shot(kb, ev / "23-after-20-reopens.png")
        time.sleep(0.5)

        # Two windows: each must get its own session; typing in one must not
        # reach the other nor the boot shell (serial check below). Start from a
        # clean slate so the slots are deterministic: close the last cycle
        # window, let its session reap, then open slot 1 and slot 2.
        if not quick:
            close_window(1)
            time.sleep(2.5)
            open_terminal("23b-window1", wait=6.5)
            open_terminal("23c-window2", wait=7.0)
            focus_window(2)
            _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q9two two")
            _termux_shot(kb, ev / "24-two-windows-window2.png")
            focus_window(1)
            # After the raise, window 1's content is on top at its own frame.
            pointer.click(400, 300)
            time.sleep(0.3)
            _termux_line(kb, h.qmp, "lxrun /mnt/marker /mnt/q9one one")
            _termux_shot(kb, ev / "25-two-windows-window1.png")

        # Give the shell/desktop a moment to flush, then stop the guest and read
        # the disk: the verdict is the marker files, not a screenshot.
        time.sleep(1.0)
        _termux_shot(kb, ev / "26-final-desktop.png")
        serial = guest.serial()
        (ev / "serial.log").write_text(serial)
        # Keep `h.guest`: the boot-identity gate reads the serial file through
        # it after the mode returns. Clearing it made every termux run REFUSED
        # ("no kernel boot banner") even though the log existed on disk.
        guest.stop()

        def cat(name: str) -> str:
            return _termux_debugfs_cat(disk, name)

        files = {
            "q1": cat("q1"),
            "q2": cat("q2"),
            "q4": cat("q4"),
            "q6": cat("q6"),
            "q7": cat("q7"),
            "q9one": cat("q9one"),
            "q9two": cat("q9two"),
            "r": cat("r"),
            "term.log": cat("term.log"),
        }
        for name, body in files.items():
            (ev / f"disk-{name.replace('.', '_')}.txt").write_text(body)
        (ev / "markers.json").write_text(json.dumps(files, indent=2))

        ok = True
        ok &= h.check("history: recalled command re-executed (Up + Enter ran it twice)",
                      files["q1"].count("history-1") == 2, files["q1"].strip())
        ok &= h.check("editing: Home prefixed the verb, End+backspace replaced the arg",
                      files["q2"].strip() == "CD", files["q2"].strip() or "q2 missing")
        ok &= h.check("selection + Ctrl+Y pasted and re-ran the command",
                      files["q4"].count("SEL") == 2, files["q4"].strip())
        ok &= h.check("nano exited and the shell continued",
                      files["q6"].strip() == "after-nano", files["q6"].strip())
        ok &= h.check("exit -> notice -> Enter restarted the session",
                      files["q7"].strip() == "after-restart", files["q7"].strip())
        cycles = [line for line in files["r"].splitlines() if line.startswith("C")]
        if quick:
            h.info_check(f"{TERMUX_CLOSE_CYCLES} close/reopen cycles", "skipped (TERMUX_QUICK)")
            h.info_check("two windows are two independent sessions", "skipped (TERMUX_QUICK)")
        ok &= quick or h.check(f"{TERMUX_CLOSE_CYCLES} close/reopen cycles each ran a command",
                      len(cycles) == TERMUX_CLOSE_CYCLES,
                      f"{len(cycles)} of {TERMUX_CLOSE_CYCLES}: {cycles[:3]}…{cycles[-2:]}")
        ok &= quick or h.check("two windows are two independent sessions",
                      files["q9one"].strip() == "one" and files["q9two"].strip() == "two",
                      f"one={files['q9one'].strip()!r} two={files['q9two'].strip()!r}")
        log_text = files["term.log"]
        ok &= h.check("first window attached to slot 1", "in slot 1" in log_text,
                      _first_line(log_text, "in slot"))
        ok &= quick or h.check("second window attached to slot 2", "in slot 2" in log_text,
                               _first_line(log_text, "in slot 2"))
        restarted = ("kernel session restarted in the same window" in log_text
                     or "kernel session reopened" in log_text)
        ok &= h.check("session restart visible in the client log", restarted,
                      _first_line(log_text, "restarted in the same window")
                      or _first_line(log_text, "reopened"))
        closed_count = log_text.count("server closed the window")
        ok &= quick or h.check(f"all {TERMUX_CLOSE_CYCLES} window closes came from the server",
                      closed_count >= TERMUX_CLOSE_CYCLES,
                      f"{closed_count} Close events logged")

        # Isolation from the boot VT: the typed text must never appear on serial.
        leaks = [needle for needle in
                 ("history-1", "q2Z", "SEL >>", "XYZ", "after-restart", "q9one", "q9two",
                  "C20>>/mnt/r")
                 if needle in serial]
        ok &= h.check("window input never leaked into the boot VT (serial)",
                      not leaks, f"leaked: {leaks}" if leaks else "serial is clean")

        crashes = [line for line in serial.splitlines()
                   if re.search(r"EXC #|PAGE FAULT|PANIC|panic|kernel bug", line)]
        ok &= h.check("no #PF / panic across 20 close/reopen cycles and restarts",
                      not crashes, crashes[0] if crashes else "none")
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    finally:
        kb.close()

# ── phase 1 groups: real getgroups/setgroups/VFS decisions from ring 3 ───────


def _groups_probe_binary() -> pathlib.Path:
    """Assemble `tools/group_probe.c` into a freestanding static ELF.

    No libc and no package dependencies: the probe is raw syscalls, so a green
    run cannot be explained by glibc falling back to something else. `gcc` is
    only a build tool here, exactly as the desktop mode needs a cargo target.
    """
    return _freestanding_probe_binary(CACHE, "group_probe", output_name="grpprobe")


def _debugfs_inject_exec(image: pathlib.Path, src: pathlib.Path, name: str,
                         replace: bool = False) -> None:
    """Write `src` as `/{name}` mode 0100755 into an ext2 image, then verify it."""
    if replace:
        subprocess.run(["debugfs", "-w", "-R", f"rm /{name}", str(image)],
                       capture_output=True, text=True)
    for argv in (
        ["debugfs", "-w", "-R", f"write {src} /{name}", str(image)],
        ["debugfs", "-w", "-R", f"sif /{name} mode 0100755", str(image)],
    ):
        proc = subprocess.run(argv, capture_output=True, text=True)
        if proc.returncode != 0:
            raise SetupError(f"debugfs {argv[3]} failed: {proc.stderr.strip()}")
    stat = _debugfs_stat(image, name)
    if stat is None or "Mode:  0755" not in stat:
        raise SetupError(f"debugfs: /{name} is not executable after injection")


def _groups_prepare_disk(h: "Harness", image: pathlib.Path,
                         probe: pathlib.Path, name: str = "grpprobe") -> None:
    """Let the kernel format a blank disk, then inject the probe with debugfs.

    The kernel only mounts a volume carrying its WAL superblock, so the first
    boot must be the kernel's own format path (a host mkfs.ext2 image would be
    refused). After QEMU stops, the probe is written into the already-provisioned
    ext2 and the second boot mounts it without prompting.
    """
    if not shutil.which("qemu-img") or not shutil.which("debugfs"):
        raise SetupError("groups: qemu-img and debugfs are required")
    image.parent.mkdir(parents=True, exist_ok=True)
    try:
        image.unlink()
    except FileNotFoundError:
        pass
    run_checked([shutil.which("qemu-img"), "create", "-f", "raw", str(image), "64M"],
                "qemu-img create (groups format)", timeout=60)
    log("groups: first boot on a blank disk to let the kernel format ext2+WAL")
    h.boot(need_keyboard=True, disk=image, net=False)
    assert h.guest is not None and h.kb is not None
    if not wait_for_shell(h.guest, h.kb, h.a, h.a.boot_timeout):
        raise HarnessError("groups: shell never appeared on the blank disk; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    if wait_for(h.guest, [r"ext2 mounted at /mnt"], 60.0, label="ext2 mount") is None:
        raise HarnessError("groups: kernel did not mount the freshly formatted volume")
    time.sleep(2.0)
    h.guest.stop()
    h.guest = None
    h.kb.close()
    h.kb = None
    if not image.is_file():
        raise SetupError("groups: formatted disk image disappeared")
    _debugfs_inject_exec(image, probe, name)
    log(f"groups: injected {rel(probe)} into {rel(image)} as /{name}")


def mode_groups(h: "Harness") -> tuple[str, int]:
    """Phase 1 acceptance for supplementary groups, group VFS checks and devices.

    Two boots: the first formats a blank disk (the only writable ext2 the kernel
    will mount), the probe is injected with debugfs, and the second boot drives
    the shell. The probe is the part selftest cannot do from ring 0: it passes a
    real user `gid_t*` through getgroups/setgroups and asks access/open for
    group-owned files and /dev nodes as root, as uid 1000 with no groups, as
    uid 1000 with only supplementary video(44), and as the `su oleg` session.
    """
    a = h.a
    probe = _groups_probe_binary()
    disk = CACHE / "e2e_groups_disk.img"
    if not (getattr(a, "reuse_groups_disk", False)
            and _debugfs_stat(disk, "grpprobe") is not None):
        _groups_prepare_disk(h, disk, probe)
    else:
        log(f"groups: reusing {rel(disk)}")

    h.boot(need_keyboard=True, disk=disk, net=False)
    assert h.guest is not None and h.kb is not None
    kb = h.kb
    if not wait_for_shell(h.guest, kb, a, a.boot_timeout):
        raise HarnessError(f"groups: shell never appeared; serial tail:\n"
                           f"{tail(h.guest.serial())}")

    def sh(cmd: str) -> None:
        log(f"type: {cmd}")
        kb.text(cmd)
        kb.key("ret")

    # `root:video 0640` data file: the group-class probe target, created as root
    # by the native shell (which bypasses VFS checks by design).
    sh("write /mnt/groupfile topsecret")
    sh("chmod 0640 /mnt/groupfile")
    sh("chown 0:44 /mnt/groupfile")
    sh("id")
    sh("ls -l /dev/fb0")
    sh("ls -l /dev/null")

    ok = True
    for mode in ("root", "drop", "dropvideo"):
        sh(f"lxrun /mnt/grpprobe {mode}")
        if wait_for(h.guest, [rf"GPROBE mode={mode} "], h.timeout,
                    label=f"grpprobe {mode}") is None:
            ok &= h.check(f"grpprobe {mode} produced a result line", False,
                          "timeout; serial tail: " + tail(h.guest.serial(), 10))
            return ("FAIL", EXIT_FAIL)
        time.sleep(1.0)

    # `/etc/shadow` + `passwd`: a real password prompt (no echo), written to
    # the freshly provisioned `0600 root:root` file and then verified by `su`
    # through the same kernel path the shell uses.
    sh("passwd oleg")
    if wait_for(h.guest, [r"New password: "], 30.0, label="passwd prompt") is None:
        ok &= h.check("passwd asks for a new password", False, "no prompt")
        return ("FAIL", EXIT_FAIL)
    kb.text("opensesame")
    kb.key("ret")
    if wait_for(h.guest, [r"Retype new password: "], 30.0,
                label="passwd retype") is None:
        ok &= h.check("passwd asks to retype", False, "no retype prompt")
        return ("FAIL", EXIT_FAIL)
    kb.text("opensesame")
    kb.key("ret")
    if wait_for(h.guest, [r"passwd: password updated for 'oleg'"], 30.0,
                label="passwd update") is None:
        ok &= h.check("passwd updates /etc/shadow", False, "no success marker")
        return ("FAIL", EXIT_FAIL)

    sh("su oleg")
    if wait_for(h.guest, [r"su: root session: no password required"], 30.0,
                label="su oleg") is None:
        ok &= h.check("su oleg switches the session", False, "no su marker")
        return ("FAIL", EXIT_FAIL)
    sh("whoami")
    sh("su root")
    sh("passwd root")
    # Wrong password must be refused, the right one must authenticate: this is
    # the in-guest proof that SHA-512-crypt verification and the shadow read
    # path both work (not just the host property).
    sh("su -p oleg")
    if wait_for(h.guest, [r"Password for oleg: "], 30.0, label="su password") is None:
        ok &= h.check("su asks for the target password", False, "no prompt")
        return ("FAIL", EXIT_FAIL)
    kb.text("wrongpass")
    kb.key("ret")
    if wait_for(h.guest, [r"su: incorrect password"], 30.0, label="su wrong") is None:
        ok &= h.check("su rejects a wrong password", False, "wrong password accepted?")
        return ("FAIL", EXIT_FAIL)
    sh("su -p oleg")
    if wait_for(h.guest, [r"Password for oleg: "], 30.0, label="su password 2") is None:
        ok &= h.check("su asks again", False, "no prompt")
        return ("FAIL", EXIT_FAIL)
    kb.text("opensesame")
    kb.key("ret")
    if wait_for(h.guest, [r"su: authenticated as oleg"], 30.0, label="su right") is None:
        ok &= h.check("su accepts the right password", False, "not authenticated")
        return ("FAIL", EXIT_FAIL)
    sh("id")
    sh("groups")
    sh("lxrun /mnt/grpprobe file")
    if wait_for(h.guest, [r"GPROBE mode=file "], h.timeout,
                label="grpprobe file") is None:
        ok &= h.check("grpprobe file produced a result line", False,
                      "timeout; serial tail: " + tail(h.guest.serial(), 10))
        return ("FAIL", EXIT_FAIL)
    time.sleep(a.settle)
    text = h.guest.serial()

    expected = [
        ("root: getgroups count/size/EFAULT and setgroups cap+clear",
         r"GPROBE mode=root uid=0 euid=0 gid=0 egid=0 ngroups=0 groups=- "
         r"initial=0 invalid33=22 set=0 count=3 listed=3 vals=0,44,105 "
         r"small=22 badptr=14 cleared=0 after=0"),
        ("uid 1000 with no groups: group file/devices denied, null allowed",
         r"GPROBE mode=drop uid=1000 euid=1000 gid=1000 egid=1000 ngroups=0 groups=- "
         r"rootfile=0 setgroups=0 setgid=0 setuid=0 file=13 read=13 fb0=13 "
         r"event0=13 vtconsole=13 null=0 setgroups_again=1"),
        ("supplementary video(44), egid 1000: group file and fb0 allowed, tty denied",
         r"GPROBE mode=dropvideo uid=1000 euid=1000 gid=1000 egid=1000 ngroups=1 "
         r"groups=44 rootfile=0 setgroups=0 setgid=0 setuid=0 file=0 read=9 "
         r"fb0=0 event0=13 vtconsole=13 null=0 setgroups_again=1"),
        ("su oleg + lxrun: session tty/video/input groups reach the child",
         r"GPROBE mode=file uid=1000 euid=1000 gid=1000 egid=1000 ngroups=3 "
         r"groups=5,44,105 file=0 read=9 fb0=0 event0=0 vtconsole=0 vtinput=0 "
         r"null=0 setgroups=1"),
        ("id after su oleg reports the same groups",
         r"uid=1000\(oleg\) gid=1000\(oleg\) "
         r"groups=1000\(oleg\),5\(tty\),44\(video\),105\(input\)"),
        ("groups after su oleg lists tty/video/input",
         r"(?m)^oleg tty video input\r?$"),
        ("/dev/fb0 is root:video 0660",
         r"-rw-rw----\s+1\s+0\s+44\s+\d+\s+fb0"),
        ("/dev/null is 0666",
         r"-rw-rw-rw-\s+1\s+0\s+0\s+\d+\s+null"),
        ("su prints the loaded supplementary set",
         r"su: groups=1000\(oleg\),5\(tty\),44\(video\),105\(input\)"),
        ("passwd wrote the hash into /etc/shadow",
         r"passwd: password updated for 'oleg'"),
        ("su authenticated oleg with the stored $6$ hash",
         r"su: authenticated as oleg: oleg -> oleg \(uid=1000 gid=1000\)"),
        ("whoami reports the session user", r"(?m)^oleg\r?$"),
        ("su root from a non-root session is refused (root password locked)",
         r"su: 'root' has no password set \(locked in /etc/shadow\)"),
        ("passwd refuses another user from a non-root session",
         r"passwd: permission denied \(only a root session may change another user's password\)"),
    ]
    for label, pattern in expected:
        m = re.search(pattern, text)
        ok &= h.check(label, bool(m), m.group(0).strip() if m else "not found")

    crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE", text)
    ok &= h.check("no panic/exception in guest", not crashes,
                  crashes[0] if crashes else "none")
    h.metrics["probe modes"] = "root, drop, dropvideo, file"
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def _desktop_shell_cap(text: str, label: str) -> str:
    """Return `text` after proving it fits the guest shell's command buffer.

    The dev shell's line editor caps a command at MAX_CMD_LEN = 256 BYTES
    (src/shell/editor.rs:16, requirement R11.1) and silently drops the rest,
    while the screen echo still shows everything typed. Every command this
    harness types goes through that editor, so an over-long command is EXECUTED
    truncated and no check can see it — before this guard the real-apps
    compositor command was 259 bytes and the guest ran `--selfcheck-ms 3`
    instead of `--selfcheck-ms 3000`. A silent truncation is exactly the class of
    defect this harness exists to catch, so refuse it here (the run ends
    SETUP-ERROR) instead of measuring something other than what was written.
    """
    size = len(text.encode())
    if size > SHELL_MAX_CMD_LEN:
        raise SetupError(
            f"{label}: command is {size} bytes, over the guest shell's "
            f"{SHELL_MAX_CMD_LEN}-byte line cap (src/shell/editor.rs:16); it "
            f"would run truncated: {text!r}")
    return text


def _wait_serial_after(guest: "Guest", offset: int, patterns, timeout: float,
                       label: str) -> str | None:
    """`wait_for`, restricted to serial bytes written after `offset`.

    A marker from an earlier phase is not evidence for this one: one run can
    launch the same target twice, so "the marker exists somewhere on serial" and
    "this phase produced the marker" are different claims.
    """
    deadline = time.time() + timeout
    compiled = [re.compile(p) for p in patterns]
    while time.time() < deadline:
        text = guest.serial()[offset:]
        for pat in compiled:
            if pat.search(text):
                return pat.pattern
        if guest.proc is not None and not guest.alive():
            raise HarnessError(f"QEMU exited before the {label}; serial tail:\n"
                               f"{tail(guest.serial())}")
        time.sleep(0.5)
    return None


def _wait_launch_png(guest: "Guest", kb: "QemuShotKeyboard",
                     timeout: float = 90.0) -> bool:
    """Poll `ls <LAUNCH_EVIDENCE>` until a PNG appears.

    The launched pagh-files renders six 1280x800 scenes before it prints the first
    line; under TCG that takes longer than a fixed 6-8 s nap, and its first
    console write is then stopped by TOSTOP (it runs in the compositor's
    background group). The PNG is written before the print, so polling the
    directory is the reliable evidence; a missing file after the timeout is a
    real failure, not a slow frame.
    """
    deadline = time.time() + timeout
    while time.time() < deadline:
        off = len(guest.serial())
        _desktop_restart_shell_line(kb)
        kb.text(f"ls {LAUNCH_EVIDENCE}")
        kb.key("ret")
        # Give `ls` a moment to answer, then look only at the bytes written
        # after this command (an old `files-main` line elsewhere on serial is
        # not evidence for this launch).
        end = time.time() + 6.0
        while time.time() < end:
            if re.search(r"[^\s/]+\.png", guest.serial()[off:]):
                return True
            time.sleep(0.3)
    return False


def _desktop_restart_shell_line(kb: "QemuShotKeyboard") -> None:
    """Discard any keys the compositor/evdev left in the shell line editor.

    Backspaces are used on purpose: Ctrl-U is not a kill-line in the pagh shell
    decoder (scancode 0x15 is the physical ``y`` key, so a "ctrl-u" chord would
    type a letter), and the HMP monitor client only accepts bare sendkey names.
    """
    for _ in range(48):
        kb.key("backspace", delay=0.005)


def _desktop_type(kb: "QemuShotKeyboard", qmp: "QmpClient", text: str) -> None:
    """Type a shell line, spelling the launch-target braces explicitly.

    tools/qemu_shot.KEY_NAMES (the USB/desktop monitor client) has no '{'/'}',
    and its ``send_key`` accepts only one-character or named keys, while
    ``--launch-target`` uses the ``{socket}`` placeholder. QMP ``send-key`` DOES
    take QKeyCode chords, so those two characters go through it as
    shift+bracket_left/shift+bracket_right; everything else stays on sendkey.
    """
    for ch in text:
        if ch == "{":
            qmp.keys(["shift", "bracket_left"])
            time.sleep(kb.key_delay)
        elif ch == "}":
            qmp.keys(["shift", "bracket_right"])
            time.sleep(kb.key_delay)
        else:
            kb.text(ch)


def _desktop_abi_phase(h: "Harness", guest: "Guest", kb: "QemuShotKeyboard",
                       baseline: pathlib.Path) -> bool:
    """Phase 1: compositor ABI acceptance (fbdev + evdev) + one-way takeover.

    The compositor runs with ``--e2e`` (input-trace + full-render + demo window)
    for a bounded lifetime: the trace is what proves evdev decoded F10/REL/BTN,
    and the bounded exit is what lets the one-way console takeover be observed.
    The same phase serves ``--legacy-demo`` and the default real-apps path, which
    then starts a second, quiet compositor for phase 2.
    """
    a = h.a
    ok = True
    desktop = CACHE / "e2e_desktop.png"
    menu = CACHE / "e2e_desktop_menu.png"
    moved = CACHE / "e2e_desktop_pointer.png"
    after_exit = CACHE / "e2e_desktop_after_exit.png"
    after_cmd = CACHE / "e2e_desktop_after_cmd.png"
    cmd = (f"rust /mnt/pd --e2e --exit-after-ms {a.run_ms} "
           f"--selfcheck-ms {a.selfcheck_ms}")
    log(f"type: {cmd}")
    kb.text(cmd)
    kb.key("ret")
    marker = wait_for(guest, [r"pagh-desktop: fbdev selfcheck (PASS|FAIL)"],
                      90.0, label="fbdev selfcheck")
    text = guest.serial()
    selfcheck = regex_first(r"pagh-desktop: fbdev selfcheck [^\r\n]*", text) or ""
    ok &= h.check("fbdev backend opened /dev/fb0", "backend=fbdev" in text,
                  regex_first(r"pagh-desktop: backend=fbdev [^\r\n]*", text) or "")
    ok &= h.check("fbdev reported takeover", "takeover acquired" in text,
                  regex_first(r"pagh-desktop: fbdev takeover[^\r\n]*", text) or "")
    ok &= h.check("evdev backend opened /dev/input/event0", "input=evdev" in text,
                  regex_first(r"pagh-desktop: input=evdev[^\r\n]*", text) or "")
    ok &= h.check("embedded demo window committed", "embedded demo window" in text,
                  regex_first(r"pagh-desktop: embedded demo window[^\r\n]*", text) or "")
    ok &= h.check("fbdev selfcheck PASS (scanout pixels read back)",
                  "fbdev selfcheck PASS" in selfcheck, selfcheck or marker or "not found")
    time.sleep(0.4)
    kb.screenshot(desktop)
    changed = (baseline.is_file() and desktop.is_file()
               and baseline.read_bytes() != desktop.read_bytes())
    ok &= h.check("QEMU framebuffer shows the desktop (differs from shell)",
                  changed, f"{desktop.name} vs {baseline.name}")

    # Keyboard path: F10 is a compositor shortcut -> context menu must repaint.
    kb.key("f10")
    f10 = wait_for(guest, [r"evdev: key code=68 down"], 15.0, label="F10 trace")
    ok &= h.check("evdev delivered F10 (KEY_F10=68)", f10 is not None,
                  f10 or "no evdev F10 trace")
    time.sleep(1.0)
    kb.screenshot(menu)
    if (menu.is_file() and desktop.is_file()
            and menu.read_bytes() == desktop.read_bytes()):
        time.sleep(1.5)
        kb.screenshot(menu)
    menu_changed = (menu.is_file() and desktop.is_file()
                    and menu.read_bytes() != desktop.read_bytes())
    ok &= h.check("F10 opened a menu and repainted the framebuffer",
                  menu_changed, f"{menu.name} differs={menu_changed}")
    kb.key("esc")
    time.sleep(0.4)

    # Pointer path: QMP relative motion + BTN_LEFT -> evdev REL/KEY.
    if h.qmp is None:
        h.qmp = QmpClient(h.qmp_path)
        h.qmp.connect()
    for _ in range(6):
        h.qmp.rel(24, 12)
        time.sleep(0.04)
    rel_ok = wait_for(guest, [r"evdev: rel dx=\d+"], 15.0, label="evdev REL")
    ok &= h.check("evdev decoded relative mouse motion", rel_ok is not None,
                  regex_first(r"evdev: rel[^\r\n]*", guest.serial()) or "")
    h.qmp.button("left", True)
    time.sleep(0.15)
    h.qmp.button("left", False)
    btn = wait_for(guest, [r"evdev: button left (down|up)"], 15.0, label="evdev BTN_LEFT")
    ok &= h.check("evdev delivered BTN_LEFT press/release", btn is not None,
                  " / ".join(re.findall(r"evdev: button left \w+", guest.serial())) or "")
    time.sleep(0.5)
    kb.screenshot(moved)
    pointer_changed = (moved.is_file() and desktop.is_file()
                       and moved.read_bytes() != desktop.read_bytes())
    ok &= h.check("pointer motion/click repainted the framebuffer",
                  pointer_changed, f"{moved.name} differs={pointer_changed}")

    raw_before = CACHE / "e2e_desktop_pointer.ppm"
    kb.screenshot_raw(raw_before)

    # Rubber-band selection: LMB press+drag on empty desktop (not a window,
    # not the panel). PS/2 packets carry an 8-bit delta, so the pointer is
    # homed and moved in small relative steps (one 1000 px event would be
    # clamped and could land on the demo window). Screen is 1280x800; the
    # 640x400 demo window sits at the top-left, so (1000, 640) is empty and
    # (820, 500) stays clear of it and of the 44 px panel.
    for _ in range(15):
        h.qmp.rel(-100, -100)
        time.sleep(0.02)
    for _ in range(25):
        h.qmp.rel(40, 25)
        time.sleep(0.02)
    h.qmp.rel(0, 15)
    time.sleep(0.3)
    h.qmp.button("left", True)
    time.sleep(0.2)
    drag_start = wait_for(guest, [r"pagh-desktop: selection drag start pointer="],
                          15.0, label="selection drag start")
    ok &= h.check("LMB on empty desktop starts rubber-band selection",
                  drag_start is not None, drag_start or "no drag-start trace")
    for _ in range(6):
        h.qmp.rel(-45, -35)
        time.sleep(0.08)
    h.qmp.button("left", False)
    committed = wait_for(
        guest, [r"pagh-desktop: selection committed rect=\(\d+, \d+, \d+x\d+\)"],
        15.0, label="selection committed")
    committed_line = regex_first(
        r"pagh-desktop: selection committed[^\r\n]*", guest.serial()) or ""
    ok &= h.check("release commits the selection rect", committed is not None,
                  committed_line or committed or "no commit trace")

    # The committed frame stays visible until the next click, and the TCG
    # compositor presents at ~1 fps with QEMU exposing the surface later
    # still. Wait for a settled frame, then prove the overlay by pixel count
    # inside the committed rect: a byte-compare against `moved` also changes
    # when only the cursor moved (that false PASS is why PPM is dumped).
    time.sleep(1.0)
    raw_after = CACHE / "e2e_desktop_selection.ppm"
    rect_match = re.search(r"rect=\((\d+), (\d+), (\d+)x(\d+)\)", committed_line)
    painted = 0
    for attempt in range(3):
        if attempt:
            time.sleep(1.5)
        kb.screenshot_raw(raw_after)
        painted = 0
        if rect_match and raw_before.is_file() and raw_after.is_file():
            rx, ry, rw, rh = (int(v) for v in rect_match.groups())
            painted = ppm_changed_inside(
                raw_before, raw_after,
                rx + 2, ry + 2, rx + rw - 2, ry + rh - 2)
        if painted > 500:
            break
    ok &= h.check("selection overlay painted inside the committed rect",
                  painted > 500, f"{painted} changed pixels (cursor excluded)")
    selection = CACHE / "e2e_desktop_selection.png"
    kb.screenshot(selection)
    selection_changed = (selection.is_file() and moved.is_file()
                         and selection.read_bytes() != moved.read_bytes())
    ok &= h.check("QEMU screenshot shows the selection frame",
                  selection_changed, f"{selection.name} differs={selection_changed}")

    # Exit + one-way takeover: shell keeps running on serial, but the kernel
    # console must not repaint the screen over the last desktop frame.
    exited = wait_for(guest, [r"pagh-desktop: exit-after-ms reached"],
                      max(30.0, a.run_ms / 1000.0 + 30.0), label="desktop exit")
    ok &= h.check("desktop exited via --exit-after-ms", exited is not None,
                  exited or "no exit marker")
    time.sleep(2.0)
    kb.screenshot(after_exit)
    kb.text("echo E2E_ALIVE_AFTER_DESKTOP")
    kb.key("ret")
    alive = wait_for(guest, [r"E2E_ALIVE_AFTER_DESKTOP"], 20.0, label="shell after desktop")
    ok &= h.check("serial shell alive after desktop exit", alive is not None,
                  alive or "no echo")
    time.sleep(0.5)
    kb.screenshot(after_cmd)
    same = (after_exit.is_file() and after_cmd.is_file()
            and after_exit.read_bytes() == after_cmd.read_bytes())
    ok &= h.check("kernel console did not repaint after desktop exit (takeover)",
                  same, "frames identical" if same else "console repainted")
    text = guest.serial()
    ok &= h.check("fbdev close reports one-way takeover",
                  "takeover remains armed" in text,
                  regex_first(r"pagh-desktop: fbdev closed[^\r\n]*", text) or "")
    h.metrics["desktop screenshots"] = ", ".join(
        rel(p) for p in (baseline, desktop, menu, moved, after_exit, after_cmd)
    )
    return ok


def _desktop_demo_child_phase(h: "Harness", guest: "Guest",
                              kb: "QemuShotKeyboard") -> bool:
    """Legacy test path: the compositor spawns the DEMO client (`--spawn-demo`).

    Kept behind --legacy-demo to keep the test-only fallback covered. The
    ordinary path never passes ``--spawn-demo``: the shipped recipe configures
    real ``--launch-target`` entries, which the default scenario's PDP/1 launch
    evidence proves.
    """
    ok = True
    child_cmd = ("rust /mnt/pd --backend headless --input none "
                 "--spawn-demo --exit-after-ms 6000")
    log(f"type: {child_cmd}")
    kb.text(child_cmd)
    kb.key("ret")
    launched = wait_for(guest, [r"pagh-desktop: launch terminal ok"], 30.0,
                        label="child launch")
    ok &= h.check("pagh-desktop spawned its child (posix_spawn/vfork)",
                  launched is not None,
                  launched or "no 'launch terminal ok' marker")
    child_win = wait_for(guest, [r"pagh-desktop-demo: window \d+"], 30.0,
                         label="child demo client")
    ok &= h.check("spawned demo client connected over PDP/1",
                  child_win is not None, child_win or "no child window line")
    text = guest.serial()
    enosys = re.search(
        r"pagh-desktop: launch[^\r\n]*(Function not implemented|os error 38)",
        text,
    )
    ok &= h.check("child launch returned no ENOSYS", enosys is None,
                  enosys.group(0) if enosys else "none")
    exited_child = wait_for(
        guest,
        [r"pagh-desktop: backend=headless 1280x720[\s\S]*?"
         r"pagh-desktop: exit-after-ms reached"],
        40.0,
        label="child server exit",
    )
    ok &= h.check("child server exited via --exit-after-ms",
                  exited_child is not None,
                  "second exit marker" if exited_child else "no second exit marker")
    kb.text("echo E2E_ALIVE_AFTER_CHILD")
    kb.key("ret")
    alive_child = wait_for(guest, [r"E2E_ALIVE_AFTER_CHILD"], 20.0,
                           label="shell after child launch")
    ok &= h.check("serial shell alive after child launch", alive_child is not None,
                  alive_child or "no echo")
    return ok


def _desktop_type13_phase(h: "Harness", guest: "Guest",
                          kb: "QemuShotKeyboard") -> bool:
    """REAL PDP/1 ``launch`` (type 13): a real client asks the compositor to launch.

    The request has to come from a CLIENT — ``pagh-files``'s global Alt+Shift+F4
    (``Command::LaunchTerminal`` -> ``Message::Launch{app:"terminal"}``) — so the
    requester must be alive AND FOCUSED when the chord lands. This phase
    therefore owns one compositor run instead of borrowing the real-apps phase's
    background client, for four reasons:

    * the previous shape asked a client from an earlier step to still be alive;
      the phase itself tolerates that client being gone after its click
      (``h.info_check("Files client gone after the pointer click")``), and when
      it is gone the chord lands on a window that has no Alt+Shift+F4 handler and
      nothing can ever send type 13 — a harness lifecycle bug read as a product
      defect;
    * a fresh ``pagh-files --connect`` cannot replace it inside the same
      compositor: window ids are client-chosen from a per-process counter that
      starts at 1 (``pagh-ui/src/client.rs`` ``next_window``) while the
      compositor's namespace is global, and ``create_window`` does not wait for
      an ack — so a second Files keeps an unowned window id, only ever sees
      ``NOT_OWNER``, and never takes focus;
    * ``--autostart files`` makes the COMPOSITOR start the real requester through
      the same ``launch_targets`` registry a PDP launch uses; a newly created
      window takes focus, so no pointer click (and no click coordinate) is
      involved at all;
    * it runs in the FOREGROUND, because the spawn marker
      (``pagh-desktop: launch terminal ok``) and the spawned target's own output
      go to the controlling terminal, and a background writer is stopped by
      TOSTOP (``drivers/tty.rs``, on by default). With ``--quiet`` there would be
      no marker at all and the check would rest on the PNG alone.

    One compositor at a time: ``/dev/input/event0`` has ONE ring shared by its
    readers (``drivers/evdev.rs``), so a second compositor would split the chord.
    The session is parked with one ^Z for the whole foreground group (see the
    comment at the end of the body: letting it exit OR killing it both walk a
    guest die-path that faults), and ``--exit-after-ms`` stays as the fallback.
    """
    ok = True
    ev = LAUNCH_EVIDENCE
    pd_cmd = _desktop_shell_cap(
        "rust /mnt/pd --backend fbdev --input evdev --full-render "
        "--launch-target files=/mnt/pagh-files|--socket|{socket} "
        f"--launch-target terminal=/mnt/pagh-files|--out|{ev}|--shot|all|"
        "--path|{socket} "
        f"--autostart files --exit-after-ms {TYPE13_PD_MS}",
        "type-13 compositor",
    )
    off = len(guest.serial())
    log(f"type (type-13 compositor + real requester): {pd_cmd}")
    _desktop_type(kb, h.qmp, pd_cmd)
    kb.key("ret")
    requester = _wait_serial_after(
        guest, off, [r"pagh-files: окно \d+ \d+x\d+"], 120.0,
        "type-13 requester window")
    ok &= h.check("PDP/1 requester is a live, focused real client "
                  "(--autostart files -> launch_targets)",
                  requester is not None,
                  regex_first(r"pagh-files: окно[^\r\n]*", guest.serial())
                  or "no requester window")
    # Alt+Shift+F4 is pagh-files' own global shortcut: the CLIENT sends type 13.
    chord_off = len(guest.serial())
    h.qmp.keys(["alt", "shift", "f4"])
    time.sleep(0.5)
    h.qmp.release_modifiers()
    spawn = _wait_serial_after(
        guest, chord_off, [r"pagh-desktop: launch terminal ok"], 60.0,
        "type-13 spawn marker")
    ok &= h.check("PDP/1 launch (type 13) spawned the configured --launch-target",
                  spawn is not None,
                  regex_first(r"pagh-desktop: launch terminal ok[^\r\n]*",
                              guest.serial()) or "no spawn marker")
    # The spawned target is the real headless pagh-files: it writes its scenes
    # before it prints, and it runs in this foreground group, so its own line is
    # visible. A missing line is not evidence by itself (TOSTOP could eat it),
    # so the directory listing below is the ground truth on the ext2 volume.
    _wait_serial_after(guest, chord_off, [r"[^\s/]+\.png"], 120.0,
                       "launched target PNG line")
    # End the session by STOPPING the whole foreground group (compositor and the
    # clients it started), not by letting it exit and not by killing it. Both of
    # those die paths currently fault in the guest's Linux-compat layer, with a
    # stale/zero FS.base behind `__errno_location`:
    #   * compositor exits -> client sockets close -> the client's clean exit
    #     path faults ([EXC #13] GP Fault RIP=0x88e15, reproduced with unmodified
    #     product code; the SAME binary exits 0 on the host, so it is kernel-side);
    #   * group SIGINT -> the compositor's per-client read thread dies and faults
    #     the same way ([EXC #14] PAGE FAULT addr=0 FS.base=0, pid=<thread>),
    #     which is what the first merged-tree run showed.
    # A stopped job runs no exit path at all, and the next compositor in phase 2
    # can still take /dev/fb0 (takeover is a flag, not an exclusive open) and
    # /dev/input/event0 (a stopped reader consumes nothing, and the ring is
    # shared). The job stays parked (no `bg`) exactly like the phase-2 compositor
    # is left parked: the run ends with QEMU, so nothing has to be reaped.
    # `--exit-after-ms` stays as the fallback if the chord does not land.
    stop_off = len(guest.serial())
    h.qmp.keys(["ctrl", "z"])
    h.qmp.release_modifiers()
    stopped = _wait_serial_after(guest, stop_off, [r"\^Z"], 45.0,
                                 "type-13 group stop")
    if stopped is not None:
        _wait_serial_after(guest, stop_off, [r"pagh:/> "], 30.0,
                           "shell prompt after the type-13 session")
    else:
        h.info_check("type-13 session did not stop on ^Z",
                     "falling back to the --exit-after-ms lifetime")
        _wait_serial_after(guest, stop_off,
                           [r"pagh-desktop: exit-after-ms reached"],
                           TYPE13_PD_MS / 1000.0 + 60.0,
                           "type-13 compositor exit")
    listing = None
    if stopped is not None:
        listing_off = len(guest.serial())
        _desktop_restart_shell_line(kb)
        kb.text(f"ls {ev}")
        kb.key("ret")
        listing = _wait_serial_after(guest, listing_off, [r"[^\s/]+\.png"], 60.0,
                                     "launch evidence listing")
    else:
        h.info_check("type-13 evidence dir not polled",
                     "the session was still in the foreground")
    ev_line = regex_first(r"[^\r\n]*\.png[^\r\n]*", guest.serial())
    ok &= h.check("launched target is the REAL binary (headless Files PNG on /mnt)",
                  listing is not None and "pagh-desktop-demo" not in guest.serial(),
                  f"{ev}: {ev_line}" if listing is not None
                  else f"no PNG in {ev}")
    return ok


def _desktop_real_apps(h: "Harness", guest: "Guest",
                       kb: "QemuShotKeyboard") -> bool:
    """Phase 2 (default): REAL pagh-files / pagh-terminal windows, PDP launch."""
    a = h.a
    ok = True
    socket = "/tmp/pagh-desktop.sock"
    files_shot = CACHE / "e2e_desktop_files.png"
    files_clicked = CACHE / "e2e_desktop_files_click.png"
    term_a = CACHE / "e2e_desktop_terminal.png"
    term_b = CACHE / "e2e_desktop_terminal_blink.png"
    console_a = CACHE / "e2e_desktop_console_a.png"
    console_b = CACHE / "e2e_desktop_console_b.png"

    def mark() -> int:
        return len(guest.serial())

    def wait_new(offset: int, patterns, timeout: float, label: str) -> str | None:
        deadline = time.time() + timeout
        compiled = [re.compile(p) for p in patterns]
        while time.time() < deadline:
            text = guest.serial()[offset:]
            for pat in compiled:
                if pat.search(text):
                    return pat.pattern
            if guest.proc is not None and not guest.alive():
                raise HarnessError(f"QEMU exited before the {label}; serial tail:\n"
                                   f"{tail(guest.serial())}")
            time.sleep(0.5)
        return None

    if h.qmp is None:
        h.qmp = QmpClient(h.qmp_path)
        h.qmp.connect()

    # ── REAL PDP/1 launch (type 13) gets its own compositor run first ──
    # It needs a live, FOCUSED requester and the shared event ring for itself, so
    # it cannot borrow the background compositor below (see the phase's own
    # docstring). It ends by itself via --exit-after-ms and hands the shell back
    # before the real-apps compositor starts.
    ok &= _desktop_type13_phase(h, guest, kb)
    _desktop_restart_shell_line(kb)

    # Kernel TOSTOP is ON by default (drivers/tty.rs): a BACKGROUND job writing
    # to the console is stopped with SIGTTOU. The compositor therefore runs with
    # --quiet (backend/selfcheck lines are plain stdout and stay): its per-client
    # diagnostics would stop it the moment a real client connects. Consequence:
    # the server-side `hello ... app="pagh-files"` line is NOT on serial here; the
    # client's window line proves the same handshake (Files can only print it
    # after hello -> welcome -> create succeeded).
    pd_cmd = _desktop_shell_cap(
        "rust /mnt/pd --backend fbdev --input evdev --quiet --full-render "
        "--launch-target files=/mnt/pagh-files|--socket|{socket} "
        f"--launch-target terminal=/mnt/pagh-files|--out|{LAUNCH_EVIDENCE}|"
        "--shot|all|--path|{socket} "
        f"--exit-after-ms {a.pd_lifetime_ms} --selfcheck-ms {a.selfcheck_ms}",
        "real-apps compositor",
    )
    off = mark()
    log(f"type: {pd_cmd}")
    _desktop_type(kb, h.qmp, pd_cmd)
    kb.key("ret")
    marker = wait_new(off, [r"pagh-desktop: fbdev selfcheck (PASS|FAIL)"],
                      120.0, "second compositor selfcheck")
    text_new = guest.serial()[off:]
    selfcheck = regex_first(r"pagh-desktop: fbdev selfcheck [^\r\n]*", text_new) or ""
    ok &= h.check("quiet compositor re-opened /dev/fb0 after phase 1 exit",
                  bool(marker),
                  "fbdev selfcheck (only the fbdev backend runs it)")
    ok &= h.check("second compositor selfcheck PASS", "fbdev selfcheck PASS" in selfcheck,
                  selfcheck or marker or "not found")
    ok &= h.check("real-apps compositor drew no demo window",
                  re.search(r"fbdev selfcheck \w+ .*windows=0", selfcheck) is not None,
                  selfcheck or "no selfcheck line")

    # ── put the compositor in the background; TOSTOP-safe because --quiet ──
    off = mark()
    h.qmp.keys(["ctrl", "z"])
    # The chord must not leave Ctrl down: a stuck Ctrl turns the `c` of a later
    # `--connect` line into ^C, and the kernel delivers SIGINT to the
    # foreground group (it killed the real Files window in earlier runs).
    h.qmp.release_modifiers()
    parked = wait_new(off, [r"\^Z"], 20.0, "Ctrl+Z stop marker")
    ok &= h.check("compositor stops on Ctrl+Z (shell gets the terminal back)",
                  parked is not None,
                  (guest.serial()[off:]).strip()[-80:] or "no ^Z marker")
    off = mark()
    _desktop_restart_shell_line(kb)
    kb.text("bg")
    kb.key("ret")
    bg = wait_new(off, [r"bg: \[\d+\]"], 20.0, "bg marker")
    ok &= h.check("compositor resumed in the background (`bg`)", bg is not None,
                  (guest.serial()[off:]).strip().splitlines()[-1]
                  if (guest.serial()[off:]).strip() else "no bg marker")

    # ── one-way takeover: kernel console output stays off the screen ──
    # The shell owns the keyboard here and the compositor owns the framebuffer.
    # The headless Files run below prints kernel console lines ("Compat_Process
    # started/exited") but draws no window, so two frames around it must be
    # identical: a console flush would replace the whole screen with text.
    # (Typing into the shell while a *client* owns the keyboard cannot be used
    # for this: the command goes to the client's stdin, not to the shell.)
    time.sleep(0.4)
    kb.screenshot(console_a)
    # Headless REAL Files under the shell: proves the binary writes its scenes to
    # an ext2 path (ground truth for the launch-target assertion below).
    _desktop_restart_shell_line(kb)
    off = mark()
    headless_cmd = "rust /mnt/pagh-files --out /mnt/evidence-manual"
    log(f"type: {headless_cmd}")
    kb.text(headless_cmd)
    kb.key("ret")
    # Six 1280x800 scenes with PNG compression: the same run takes ~10 s warm and
    # can cross a minute under TCG when the host is busy (observed at 60 s on a
    # loaded host while the scenes did land), so give it the budget the launch
    # poll already uses. This is a time budget, not a weaker claim: the check
    # still needs a real `.png` line on serial.
    manual = wait_new(off, [r"\.png"], 180.0, "headless Files scene line")
    ok &= h.check("REAL pagh-files renders headless PNG scenes on /mnt",
                  manual is not None,
                  regex_first(r"[^\r\n]*\.png[^\r\n]*", guest.serial()[off:]) or
                  "no scene line")
    time.sleep(0.6)
    kb.screenshot(console_b)
    frozen = (console_a.is_file() and console_b.is_file()
              and console_a.read_bytes() == console_b.read_bytes())
    ok &= h.check("kernel console did not repaint (fbdev takeover is one-way)",
                  frozen, "frames identical" if frozen else "console repainted")

    # ── REAL pagh-files window ──
    _desktop_restart_shell_line(kb)
    files_cmd = f"rust /mnt/pagh-files --connect {socket}"
    log(f"type: {files_cmd}")
    kb.text(files_cmd)
    kb.key("ret")
    files_win = wait_for(guest, [r"pagh-files: окно \d+ \d+x\d+"], 45.0,
                         label="Files window")
    ok &= h.check("REAL pagh-files opened a PDP/1 window (hello/create over AF_UNIX)",
                  files_win is not None,
                  regex_first(r"pagh-files: окно[^\r\n]*", guest.serial()) or
                  "no window line")
    ok &= h.check("the demo client was NOT used",
                  "pagh-desktop-demo" not in guest.serial(), "no demo marker")
    time.sleep(1.0)
    kb.screenshot(files_shot)
    desktop_ref = CACHE / "e2e_desktop.png"
    files_drawn = (desktop_ref.is_file() and files_shot.is_file()
                   and files_shot.read_bytes() != desktop_ref.read_bytes())
    ok &= h.check("Files window is drawn on the QEMU framebuffer",
                  files_drawn, f"{files_shot.name} vs {desktop_ref.name}")

    # Input into the live window: click empty CONTENT, not the bottom-right
    # resize grip (a grip press starts a resize and repaints the desktop, which
    # confounds the console-freeze check below) and not a toolbar action (it
    # could legitimately launch the terminal, the *next* check). The window is
    # 1060x640 at a deterministic placement; the content centre is empty grid.
    h.qmp.rel(2000, 2000)
    time.sleep(0.2)
    h.qmp.rel(-680, -400)
    time.sleep(0.3)
    h.qmp.button("left", True)
    time.sleep(0.1)
    h.qmp.button("left", False)
    time.sleep(0.8)
    kb.screenshot(files_clicked)
    survives = (files_clicked.is_file() and desktop_ref.is_file()
                and files_clicked.read_bytes() != desktop_ref.read_bytes())
    ok &= h.check("Files window survives input and is still on screen",
                  survives, f"{files_clicked.name}")

    # ── the shell must own the terminal before the next client starts ──
    # A foreground lxrun job owns the keyboard. The click above can leave the
    # Files client alive (then the job must be stopped and resumed) or remove it
    # (an input artifact; the shell prompt simply returns). Both outcomes are
    # legitimate — decide from the serial prompt, not by assuming which.
    off = mark()
    prompt_back = wait_new(off, [r"pagh:/> "], 3.0, "shell prompt after Files")
    if prompt_back is None:
        h.qmp.keys(["ctrl", "z"])
        h.qmp.release_modifiers()
        files_parked = wait_new(off, [r"\^Z"], 20.0, "Files Ctrl+Z")
        ok &= h.check("Files job stops on Ctrl+Z (shell regains the terminal)",
                      files_parked is not None,
                      "^Z" if files_parked else "no ^Z marker")
        if files_parked is not None:
            off = mark()
            _desktop_restart_shell_line(kb)
            kb.text("bg")
            kb.key("ret")
            files_bg = wait_new(off, [r"bg: \[\d+\]"], 20.0, "bg Files")
            ok &= h.check("Files job resumed in the background (`bg`)",
                          files_bg is not None, "^bg seen on serial")
    else:
        h.info_check("Files client gone after the pointer click",
                     "shell prompt returned; no job to park")

    # ── REAL pagh-terminal as the second window ──
    _desktop_restart_shell_line(kb)
    # `--socket` selects the private shell session of #138 (the `--vt` pair is
    # still passed and is used by the VT-mirror fallback below).
    term_cmd = (f"rust /mnt/pagh-terminal --vt /dev/vtconsole0 "
                f"--vt-input /dev/vtinput --socket {socket} --size 720x420")
    log(f"type: {term_cmd}")
    kb.text(term_cmd)
    kb.key("ret")
    term_win = wait_for(guest, [r"pagh-terminal: (?:session )?connected \(client \d+"], 45.0,
                        label="Terminal window")
    ok &= h.check("REAL pagh-terminal connected as a second PDP/1 window "
                  "(/dev/vtconsole0 + /dev/vtinput)",
                  term_win is not None,
                  regex_first(r"pagh-terminal: (?:session )?connected[^\r\n]*",
                              guest.serial()) or
                  "no connected line")
    vt_error = re.search(r"pagh-terminal: PGVT I/O error: ([^\r\n]+)", guest.serial())
    if vt_error:
        # Findings on this tree: the VT bridge (kernel `/dev/vtconsole0` read)
        # returns EFAULT, so the --vt window never gets a snapshot to render.
        # The window check below is retried on the plain PDP surface so the
        # second-window acceptance still runs; the ABI gap is recorded honestly.
        h.info_check("REAL pagh-terminal --vt failed on the kernel VT bridge",
                     vt_error.group(0))
        _desktop_restart_shell_line(kb)
        retry_cmd = f"rust /mnt/pagh-terminal --socket {socket} --size 720x420"
        log(f"type (VT fallback, window-only): {retry_cmd}")
        kb.text(retry_cmd)
        kb.key("ret")
        term_win = wait_for(guest, [r"pagh-terminal: (?:session )?connected \(client \d+"], 45.0,
                            label="Terminal window (window-only)")
        ok &= h.check("second window still proven on the PDP surface (VT fallback)",
                      term_win is not None,
                      regex_first(r"pagh-terminal: connected[^\r\n]*",
                                  guest.serial()) or "no connected line")
    # The compositor focuses a newly created window; the liveness probe below
    # types into it instead of clicking it (a QMP mouse burst is itself an
    # input artifact while a client owns the keyboard).
    time.sleep(0.6)
    kb.screenshot(term_a)
    # Cursor blink repaints every 500 ms: two dumps must differ if the client
    # really keeps committing frames (window alive, not a stale compositor blit).
    # Liveness by a deterministic input, not by an idle cursor-blink
    # assumption: three frames 2.4 s apart were byte-identical on this kernel
    # (the client's session readers park in `read`, so an idle blink does not
    # guarantee a commit), while the earlier "blink" pass came from the client's
    # initial content frame rather than a blink. Type a command into the focused
    # session and require the client to commit a different frame: that is the
    # property this check exists for (window alive, not a stale compositor blit)
    # and it cannot pass on a static frame.
    h.qmp.release_modifiers()
    kb.text("ls")
    kb.key("ret")
    time.sleep(1.2)
    kb.screenshot(term_b)
    # The settled frame (after the input above) is the baseline for "the window
    # is on screen": the first screendump after create can still return the
    # previous desktop while QEMU lags, which made the earlier order flaky.
    second = (term_b.is_file() and files_clicked.is_file()
              and term_b.read_bytes() != files_clicked.read_bytes())
    ok &= h.check("Terminal window is drawn as a second window",
                  second, f"{term_b.name} vs {files_clicked.name}")
    blinking = (term_a.is_file() and term_b.is_file()
                and term_a.read_bytes() != term_b.read_bytes())
    ok &= h.check("Terminal window commits new frames after input (client alive)",
                  blinking, f"{term_b.name} differs={blinking}")

    # ── stop the terminal, prove the shell still works, then check crashes ──
    off = mark()
    h.qmp.keys(["ctrl", "z"])
    h.qmp.release_modifiers()
    term_parked = wait_new(off, [r"\^Z"], 12.0, "Terminal Ctrl+Z")
    if term_parked is not None:
        ok &= h.check("Terminal job stops on Ctrl+Z", True, "^Z")
        off = mark()
        _desktop_restart_shell_line(kb)
        kb.text("bg")
        kb.key("ret")
        wait_new(off, [r"bg: \[\d+\]"], 20.0, "bg Terminal")
    else:
        # A terminal that already exited (e.g. the --vt EFAULT above) leaves the
        # shell at the prompt: no job to stop is not a failure of the shell.
        h.info_check("Terminal job was already gone before Ctrl+Z",
                     "no ^Z marker (process exited)")
    _desktop_restart_shell_line(kb)
    off = mark()
    kb.text("echo E2E_ALIVE_AFTER_REAL_APPS")
    kb.key("ret")
    alive = wait_new(off, [r"E2E_ALIVE_AFTER_REAL_APPS"], 20.0, "shell after apps")
    ok &= h.check("serial shell alive after both real applications ran",
                  alive is not None, "^echo seen on serial")

    # ── separate: launch_targets spawn from the compositor hotkey ──
    # The PDP/1 type-13 leg ran in its own compositor run at the top of this
    # phase (it needs a live, focused requester and the shared event ring for
    # itself). This check is NOT a substitute for it: it proves the server-side
    # registry/spawn_target path with no client and no PDP message, which is why
    # it kept passing while the client leg was broken. The evidence directory is
    # cleared first so the two are independent.
    _desktop_restart_shell_line(kb)
    off = mark()
    kb.text(f"rm -r {LAUNCH_EVIDENCE}")
    kb.key("ret")
    wait_new(off, [rf"{re.escape(LAUNCH_EVIDENCE)}|rm:"], 10.0,
             "evidence dir removal")
    time.sleep(0.3)
    hotkey_off = mark()
    h.qmp.keys(["ctrl", "alt", "t"])
    h.qmp.release_modifiers()
    time.sleep(8.0)
    hotkey_evidence = _wait_launch_png(guest, kb)
    ok &= h.check("launch_targets spawn the configured target via the compositor "
                  "hotkey (server-side registry, not PDP type 13)",
                  hotkey_evidence,
                  "PNG written" if hotkey_evidence else "no PNG after 90 s of polling")

    text = guest.serial()
    crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE|SIGSEGV|Segmentation fault", text)
    ok &= h.check("no panic/exception/SIGSEGV in guest", not crashes,
                  crashes[0] if crashes else "none")
    enosys = re.findall(r"Function not implemented|os error 38", text)
    ok &= h.check("no ENOSYS for any launched/real client", not enosys,
                  enosys[0] if enosys else "none")
    kernel_enosys = re.findall(r"unsupported syscall nr=(\d+) -> ENOSYS", text)
    if kernel_enosys:
        h.info_check("kernel ENOSYS gaps seen (documented, not launch failures)",
                     "syscall nr " + ", ".join(sorted(set(kernel_enosys))))
    h.metrics["real-app screenshots"] = ", ".join(
        rel(p) for p in (files_shot, files_clicked, term_a, term_b,
                         console_a, console_b)
    )
    return ok


def _net_probe_binary() -> pathlib.Path:
    """Assemble `tools/net_probe.c` into a freestanding static ELF.

    Same discipline as the group probe: raw syscalls, no libc, so a green run
    cannot be explained by glibc falling back to something else.
    """
    return _freestanding_probe_binary(CACHE, "net_probe", output_name="netprobe")


def mode_netperms(h: "Harness") -> tuple[str, int]:
    """AF_INET bind/listen port gate and the SOCK_RAW gate, from ring 3.

    Two boots, as in `groups`: the first lets the kernel format a blank disk (the
    only writable ext2 it will mount), the probe is injected with debugfs, and
    the second boot attaches a NIC — `bind(2)` reserves a port in the stack, so
    the stack must exist. The probe runs twice: as root (privileged port 80,
    duplicate EADDRINUSE, raw gate EOPNOTSUPP) and after `su oleg` as uid 1000
    (port 80 EACCES, the same socket then binds 8080, raw gate EPERM).
    """
    a = h.a
    probe = _net_probe_binary()
    disk = CACHE / "e2e_netperms_disk.img"
    if not (getattr(a, "reuse_netperms_disk", False)
            and _debugfs_stat(disk, "netprobe") is not None):
        _groups_prepare_disk(h, disk, probe, name="netprobe")
    else:
        log(f"netperms: reusing {rel(disk)}")

    h.boot(need_keyboard=True, disk=disk, net=True)
    assert h.guest is not None and h.kb is not None
    kb = h.kb
    if not wait_for_shell(h.guest, kb, a, a.boot_timeout):
        raise HarnessError(f"netperms: shell never appeared; serial tail:\n"
                           f"{tail(h.guest.serial())}")

    def sh(cmd: str) -> None:
        log(f"type: {cmd}")
        kb.text(cmd)
        kb.key("ret")

    ok = True
    sh("lxrun /mnt/netprobe root")
    if wait_for(h.guest, [r"NPROBE mode=root "], h.timeout,
                label="netprobe root") is None:
        ok &= h.check("netprobe root produced a result line", False,
                      "timeout; serial tail: " + tail(h.guest.serial(), 10))
        return ("FAIL", EXIT_FAIL)
    time.sleep(1.0)

    sh("su oleg")
    if wait_for(h.guest, [r"su: no password authentication in phase 1"], 30.0,
                label="su oleg") is None:
        ok &= h.check("su oleg switches the session", False, "no su marker")
        return ("FAIL", EXIT_FAIL)
    sh("lxrun /mnt/netprobe drop")
    if wait_for(h.guest, [r"NPROBE mode=drop "], h.timeout,
                label="netprobe drop") is None:
        ok &= h.check("netprobe drop produced a result line", False,
                      "timeout; serial tail: " + tail(h.guest.serial(), 10))
        return ("FAIL", EXIT_FAIL)
    time.sleep(a.settle)
    text = h.guest.serial()

    expected = [
        ("root: bind :80 and :8080 ok, duplicate :8080 EADDRINUSE, listen ok, "
         "raw gate EOPNOTSUPP, close releases the port",
         r"NPROBE mode=root uid=0 euid=0 bind80=0 bind8080=0 dup8080=98 "
         r"listen8080=0 raw=95 afterclose=0"),
        ("uid 1000: bind :80 EACCES, same socket binds :8080, listen ok, "
         "SOCK_RAW EPERM, close releases the port",
         r"NPROBE mode=drop setgid=0 setuid=0 uid=1000 euid=1000 bind80=13 "
         r"bind8080=0 dup8080=98 listen8080=0 raw=1 afterclose=0"),
    ]
    for label, pattern in expected:
        m = re.search(pattern, text)
        ok &= h.check(label, bool(m), m.group(0).strip() if m else "not found")

    crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE", text)
    ok &= h.check("no panic/exception in guest", not crashes,
                  crashes[0] if crashes else "none")
    h.metrics["probe modes"] = "root, drop"
    return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


# ── USB mass storage: generated FAT32 + real ring-3 read-only probe ─────────


def _freestanding_probe_binary(out_dir: pathlib.Path, name: str, *,
                               output_name: str | None = None) -> pathlib.Path:
    """Rebuild the probe and check the guest ELF before disk injection.

    Shell and USB use private run directories. Older modes keep their documented
    cache names; all modes require a successful compiler invocation on every run.
    """
    host_is_x86_64 = os.uname().machine in ("x86_64", "amd64")
    compiler = ((shutil.which("gcc") or shutil.which("clang")) if host_is_x86_64
                else (shutil.which("clang") or shutil.which("gcc")))
    if not compiler:
        raise SetupError(f"gcc or clang is required to build tools/{name}.c")
    src = TOOLS / f"{name}.c"
    if not src.is_file():
        raise SetupError(f"probe source missing: {src}")
    out_dir.mkdir(parents=True, exist_ok=True)
    out = out_dir / (output_name or name)
    command = [compiler]
    if "clang" in pathlib.Path(compiler).name.lower():
        # Some hosts run the harness on ARM (including Android/Termux) but use
        # the probe inside the x86_64 guest. This code has no libc dependency,
        # so Clang+LLD can cross-link it without a sysroot.
        command += ["--target=x86_64-unknown-linux-gnu", "-fuse-ld=lld"]
    elif not host_is_x86_64:
        raise SetupError("gcc must target x86_64; use clang for cross-compilation")
    run_checked(
        command + ["-static", "-nostdlib", "-ffreestanding", "-fno-stack-protector",
                   "-fno-pie", "-no-pie", "-Os", "-o", out, src,
                   "-Wl,-e,_start", "-Wl,--build-id=none"],
        f"{name} build", timeout=120,
    )
    if not out.is_file():
        raise SetupError(f"{name}: probe build produced no ELF")
    elf = out.read_bytes()
    if len(elf) < 20 or elf[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", elf, 18)[0] != 62:
        raise SetupError(f"{name}: built probe is not an x86_64 ELF")
    return out


def _inject_verified_exec(image: pathlib.Path, binary: pathlib.Path, name: str) -> None:
    _debugfs_inject_exec(image, binary, name)
    actual = subprocess.run(["debugfs", "-R", f"cat /{name}", str(image)],
                            capture_output=True, timeout=30)
    if actual.returncode or actual.stdout != binary.read_bytes():
        raise SetupError(f"/{name} readback failed "
                         f"({len(actual.stdout)} of {binary.stat().st_size} bytes)")
    log(f"verified /{name} ({len(actual.stdout)} bytes) on {image}")


def _format_system_disk(h: "Harness", image: pathlib.Path, size_mib: int) -> None:
    """Pagh создаёт ext2 и журнал до записи файлов через debugfs."""
    if not shutil.which("debugfs"):
        raise SetupError("debugfs is required to inject the guest probe")
    image.parent.mkdir(parents=True, exist_ok=True)
    with image.open("wb") as fh:
        fh.truncate(size_mib * 1024 * 1024)
    log(f"first boot formats a private {size_mib} MiB system ext2 image")
    h.boot(need_keyboard=True, disk=image, net=False)
    assert h.guest is not None and h.kb is not None
    if not wait_for_shell(h.guest, h.kb, h.a, h.a.boot_timeout):
        raise HarnessError("shell never appeared during system-disk format; "
                           f"serial tail:\n{tail(h.guest.serial())}")
    if wait_for(h.guest, [r"ext2 mounted at /mnt"], 90.0,
                label="system ext2 mount") is None:
        raise HarnessError("private system ext2 did not mount; serial tail:\n"
                           + tail(h.guest.serial()))
    h.verify_boot()
    # The shell can appear while the log writer is still committing its first
    # batch. A WAL replay on the next boot could overwrite the inode that
    # debugfs is about to allocate in the same inode-table block.
    if wait_for(h.guest, [r"\d+ line\(s\) written to"], h.a.boot_timeout,
                label="first boot log flush") is None:
        raise HarnessError("first boot log flush did not finish")
    time.sleep(h.a.settle)
    h.guest.stop()
    h.guest = None
    h.kb.close()
    h.kb = None


def _prepare_probe_system_disk(h: "Harness", image: pathlib.Path,
                               probe: pathlib.Path, name: str) -> None:
    _format_system_disk(h, image, 64)
    # An executable mode alone does not prove that the ELF was copied intact.
    _inject_verified_exec(image, probe, name)


def mode_rustc(h: Harness) -> tuple[str, int]:
    """Compile and execute a fresh Rust program inside Pagh."""
    import rustc_e2e
    import tarfile
    from opencode_e2e import make_esp

    image = h.run_dir / "system.img"
    for tool in ("gcc", "ldd", "debugfs", "mcopy", "mformat"):
        if not shutil.which(tool):
            raise SetupError(f"rustc: missing {tool}")
    make_esp(h.stage_dir, h.run_dir / "esp.img")
    _format_system_disk(h, image, 3072)
    marker = os.urandom(8).hex()
    h.metrics["marker"] = marker
    try:
        rustc_e2e.install(image, marker, h.a.kernel)
    except (ValueError, OSError, subprocess.SubprocessError, tarfile.TarError) as exc:
        raise SetupError(f"rustc: {exc}") from exc
    if h.a.keep_artifacts:
        saved = CACHE / f"rustc-{marker}.img"
        image.rename(saved)
        image = saved
        h.metrics["guest disk"] = str(image)
    h.boot(need_keyboard=True, disk=image, net=False)
    guest, kb = h.guest, h.kb
    if not wait_for_shell(guest, kb, h.a, h.a.boot_timeout):
        raise HarnessError("rustc: no kernel shell")
    kb.text("lxrun /mnt/usr/bin/bash /mnt/build.sh")
    kb.key("ret")
    started = time.monotonic()
    cargo_started = None

    def record_start(serial: str) -> None:
        # Wall time on the host: the guest's LAPIC ticks can be delayed by I/O.
        nonlocal cargo_started
        if cargo_started is None and re.search(r"(?m)^RUSTPROBE cargo\r?$", serial):
            cargo_started = time.monotonic()

    failed = r"(?m)^error: could not (?:compile|execute)|RUSTPROBE FAIL|PANIC|\[EXC #|\[PMM\] DOUBLE FREE"
    passed = r"(?m)^RUSTPROBE PASS\r?$"
    if wait_for(guest, [failed, passed], h.timeout, tick=0.25, on_tick=record_start,
                label="guest rustc") != passed:
        raise HarnessError("rustc: guest failed or timed out:\n" + tail(guest.serial(), 40))
    finished = time.monotonic()
    text = guest.serial()
    if not h.check("fresh guest executable", rustc_e2e.check_output(text, marker, h.a.kernel), marker):
        return "FAIL", EXIT_FAIL
    h.metrics["guest script seconds"] = round(finished - started, 2)
    if cargo_started is not None:
        h.metrics["guest cargo and link seconds"] = round(finished - cargo_started, 2)
    if h.a.kernel:
        h.verify_boot()
        kb.close()
        guest.stop()
        h.kb = h.guest = None
        proof = pathlib.Path(tempfile.mkdtemp(prefix="rustc-", dir=CACHE))
        shutil.copyfile(h.serial_log, proof / "build.log")
        h.metrics["build evidence"] = str(proof)
        h.metrics["bootstrap sha256"] = h.elf_sha
        h.metrics["bootstrap BOOTID"] = h.tag
        # No kernel binary or target/ was injected into the data disk. Extract
        # only after QEMU has released the disk, then tag a separate staged copy.
        path = "/pagh/target/x86_64-unknown-none/release/pagh.elf"
        subprocess.run(["debugfs", "-R", f"dump {path} pagh.elf", image],
                       cwd=proof, check=True, timeout=120)
        h.elf = proof / "pagh.elf"
        if not h.elf.is_file() or not _elf_load_ranges(h.elf.read_bytes()):
            raise HarnessError("rustc: missing or invalid guest ELF")
        h.elf_sha = sha256_file(h.elf)
        staged = h.stage_dir / "pagh.elf"
        shutil.copyfile(h.elf, staged)
        h.boot_patch = patch_boot_tag(staged, make_boot_tag(h.elf_sha, guest_build=True))
        if not h.boot_patch["patched"]:
            raise BootIdentityError(h.boot_patch["reason"])
        h.tag = h.boot_patch["tag"]
        make_esp(h.stage_dir, h.run_dir / "esp.img")
        h.boot(need_keyboard=True, disk=image, net=False)
        if not wait_for_shell(h.guest, h.kb, h.a, h.a.boot_timeout):
            raise HarnessError("rustc: guest-built kernel failed to boot")
        h.kb.text("selftest")
        h.kb.key("ret")
        summary = r"SELFTEST SUMMARY: [1-9]\d* routines, 0 failed checks"
        if wait_for(h.guest, [r"(?m)^FAIL|PANIC|\[PMM\] DOUBLE FREE", summary], 300,
                    label="guest-built kernel selftest") != summary:
            raise HarnessError("rustc: guest-built kernel selftest failed")
        h.check("guest-built kernel selftest", True, regex_first(summary, h.guest.serial()))
    return "PASS", EXIT_PASS


def mode_opencode(h: Harness) -> tuple[str, int]:
    """Проверяет запуск CLI и восстановление сессии после перезапуска QEMU."""
    import opencode_e2e as oc

    try:
        assets = pathlib.Path(h.a.runtime_dir).resolve()
        runtime = oc.prepare(assets, h.a.fetch)
        output = pathlib.Path(tempfile.mkdtemp(prefix="opencode-", dir=CACHE))
        h.metrics["screenshots"] = str(output)
        h.metrics["opencode_sha256"] = oc.CLI_SHA256
        log(f"OpenCode screenshots and first serial log: {output}")
        image = h.run_dir / "system.img"
        oc.make_esp(h.stage_dir, h.run_dir / "esp.img")
        _format_system_disk(h, image, 1024)
        oc.install(image, runtime)
        marker = "pagh" + os.urandom(5).hex()
        h.metrics["marker"] = marker
        session = None
        for phase in ("first", "resume"):
            h.boot(net=False, disk=image)
            kb = h.kb = QemuShotKeyboard(h.monitor, h.a.key_delay)
            kb.connect()
            guest = h.guest
            if not wait_for_shell(guest, kb, h.a, h.a.boot_timeout):
                kb.screenshot(output / f"{phase}-boot-failed.png")
                raise HarnessError(f"{phase}: no shell prompt")
            if wait_for(guest, [r"(?m)^pagh:/>"], 30, tick=0.2) is None:
                raise HarnessError(f"{phase}: shell did not finish starting")
            if phase == "first":
                h.qmp = QmpClient(h.qmp_path)
                h.qmp.connect()
            session = oc.interact(h, output, marker, session)
            if h.qmp is not None:
                h.qmp.close()
                h.qmp = None
            kb.close()
            h.kb = None
            guest.stop()
            oc.check_serial(guest.serial())
            if phase == "first":
                shutil.copyfile(h.serial_log, output / "first.log")
                h.verify_boot()
                h.guest = None
            oc.check_database(image, marker, session)
            h.metrics["session_id"] = session
            h.check(f"{phase}: SQLite integrity, version and user message", True, session)
        return "PASS", EXIT_PASS
    except (oc.SetupFailure, ImportError) as exc:
        raise SetupError(f"opencode: {exc}") from exc
    except (oc.Failure, OSError, subprocess.TimeoutExpired) as exc:
        h.check("OpenCode", False, str(exc))
        raise HarnessError(str(exc)) from exc


def mode_pagh_sh(h: "Harness") -> tuple[str, int]:
    """Run the real static-musl Command/spawn/wait path, then a console REPL."""
    a = h.a
    run_checked(["bash", TOOLS / "build-rust-app.sh", ROOT / "rust-apps/pagh-sh"],
                "pagh-sh musl build", timeout=600)
    binary = ROOT / "rust-apps/out/pagh-sh"
    run_checked(["cargo", "build", "--manifest-path", ROOT / "rust-apps/pagh-sh/Cargo.toml",
                 "--release", "--locked", "--target", "x86_64-unknown-linux-musl",
                 "-Zbuild-std=std,panic_abort", "--example", "reap_probe"],
                "shell parent wait probe build", timeout=600)
    reaper = ROOT / "rust-apps/pagh-sh/target/x86_64-unknown-linux-musl/release/examples/reap_probe"
    h.metrics["shell sha256"] = sha256_file(binary)
    with tempfile.TemporaryDirectory(prefix="pagh-sh-") as temp_name:
        temp = pathlib.Path(temp_name)
        image = temp / "system-ext2.img"
        probe = _freestanding_probe_binary(temp, "sh_probe")
        try:
            _prepare_probe_system_disk(h, image, probe, "sh_probe")
            _inject_verified_exec(image, binary, "pagh-sh")
            _inject_verified_exec(image, reaper, "sh_reap")
            for name, mode in (("sh_noexec", "0100644"), ("sh_badelf", "0100755")):
                bad = temp / name
                bad.write_text("not an executable ELF\n")
                _debugfs_inject_exec(image, bad, name)
                run_checked(["debugfs", "-w", "-R", f"sif /{name} mode {mode}", image],
                            f"set {name} mode", timeout=30)
                stat = _debugfs_stat(image, name) or ""
                if f"Mode:  {mode[-4:]}" not in stat:
                    raise SetupError(f"{name}: unexpected mode after injection: {stat}")
            h.boot(need_keyboard=True, disk=image, net=False)
            assert h.guest is not None and h.kb is not None
            guest, kb = h.guest, h.kb
            if not wait_for_shell(guest, kb, a, a.boot_timeout):
                raise HarnessError("pagh-sh: kernel shell did not appear; serial tail:\n"
                                   + tail(guest.serial()))
            kb.text("lxrun /mnt/sh_probe suite")
            kb.key("ret")
            passed = r"(?m)^SPROBE suite PASS\r?$"
            failed = r"(?m)^SPROBE .* FAIL\r?$|PANIC|\[EXC #"
            result = wait_for(guest, [failed, passed], h.timeout, label="musl shell suite")
            if result != passed:
                raise HarnessError("pagh-sh: acceptance suite failed or timed out; serial tail:\n"
                                   + tail(guest.serial()))
            text = guest.serial()
            cases = ("absolute", "path", "relative", "empty-component", "empty-path",
                     "argv", "real-127", "missing", "noexec", "bad-elf", "stdin", "cwd",
                     "recovery", "eof-status", "syntax", "reap")
            ok = True
            for case in cases:
                marker = regex_first(rf"(?m)^SPROBE case={case} status=\d+ expected=\d+ PASS\r?$", text)
                ok &= h.check(f"musl shell: {case}", bool(marker), marker or "missing")
            # Separately exercise a real controlling terminal, not a pipe-backed
            # script: one prompt, canonical backspace, child stdin, then return
            # to the untouched kernel console.
            offset = len(guest.serial())
            kb.text("lxrun /mnt/pagh-sh")
            kb.key("ret")
            if wait_for(guest, [r"pagh-sh\$ "], 30.0, start=offset,
                        label="userspace prompt") is None:
                raise HarnessError("pagh-sh: no interactive prompt")
            kb.text("/mnt/sh_probe code 70")
            kb.key("backspace")
            kb.key("ret")
            if wait_for(guest, [r"SPROBE child exit=7"], 30.0, start=offset,
                        label="canonical backspace") is None:
                raise HarnessError("pagh-sh: interactive command/backspace failed")
            time.sleep(a.settle)
            kb.text("/mnt/sh_probe read")
            kb.key("ret")
            kb.text("payload")
            kb.key("ret")
            if wait_for(guest, [r"SPROBE stdin PASS"], 30.0, start=offset,
                        label="interactive child stdin") is None:
                raise HarnessError("pagh-sh: child did not inherit console stdin")
            time.sleep(a.settle)
            kb.text("exit")
            kb.key("ret")
            time.sleep(a.settle)
            kb.text("echo SH_E2E_RETURNED")
            kb.key("ret")
            if wait_for(guest, [r"(?m)^SH_E2E_RETURNED\r?$"], 30.0, start=offset,
                        label="kernel console returned") is None:
                raise HarnessError("pagh-sh: exit did not return to the kernel console")
            console = guest.serial()[offset:]
            ok &= h.check("exactly one prompt per interactive command",
                          console.count("pagh-sh$ ") == 3,
                          f"prompts={console.count('pagh-sh$ ')} expected=3")
            crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE|PAGE FAULT", guest.serial())
            ok &= h.check("no panic or exception", not crashes, str(crashes))
            return ("PASS", EXIT_PASS) if ok else ("FAIL", EXIT_FAIL)
        finally:
            if h.guest is not None:
                h.guest.stop()


def mode_coreutils(h: "Harness") -> tuple[str, int]:
    """Real musl utilities, launched through pagh-sh/PATH on private ext2."""
    run_checked(["bash", TOOLS / "build-coreutils.sh"], "coreutils musl build", timeout=600)
    run_checked(["bash", TOOLS / "build-rust-app.sh", ROOT / "rust-apps/pagh-sh"],
                "pagh-sh musl build", timeout=600)
    run_checked(["cargo", "build", "--manifest-path", ROOT / "rust-apps/pagh-coreutils/Cargo.toml",
                 "--release", "--locked", "--target", "x86_64-unknown-linux-musl",
                 "-Zbuild-std=std,panic_abort", "--example", "guest_probe"],
                "coreutils probe build", timeout=600)
    binary = ROOT / "rust-apps/out/pagh-coreutils"
    probe = ROOT / "rust-apps/pagh-coreutils/target/x86_64-unknown-linux-musl/release/examples/guest_probe"
    h.metrics["coreutils sha256"] = sha256_file(binary)
    with tempfile.TemporaryDirectory(prefix="pagh-coreutils-") as temp_name:
        image = pathlib.Path(temp_name) / "system-ext2.img"
        try:
            _prepare_probe_system_disk(h, image, probe, "coreutils_probe")
            _inject_verified_exec(image, binary, "pagh-coreutils")
            _inject_verified_exec(image, ROOT / "rust-apps/out/pagh-sh", "pagh-sh")
            # Prepare the ext2 symlink fixtures before starting the guest.
            for directory in ("/coreutils-fixtures", "/coreutils-fixtures/bin"):
                run_checked(["debugfs", "-w", "-R", f"mkdir {directory}", image],
                            "coreutils fixture directory")
            links = {f"bin/{name}": "/mnt/pagh-coreutils" for name in
                     ("ls", "cat", "echo", "mkdir", "touch", "rm", "cp", "mv")}
            links["alias"] = "work/original"
            links["alias-dir"] = "work/dir"
            links["dangling"] = "work/absent"
            for name, target in links.items():
                path = f"coreutils-fixtures/{name}"
                run_checked(["debugfs", "-w", "-R", f"symlink /{path} {target}", image],
                            "coreutils fixture symlink")
                stat = _debugfs_stat(image, path) or ""
                if "Type: symlink" not in stat or f'"{target}"' not in stat:
                    raise SetupError(f"coreutils: fixture /{path} is not a symlink to {target}")
            h.boot(need_keyboard=True, disk=image, net=False)
            assert h.guest is not None and h.kb is not None
            guest, kb = h.guest, h.kb
            if not wait_for_shell(guest, kb, h.a, h.a.boot_timeout):
                raise HarnessError("coreutils: kernel shell did not appear")
            kb.text("lxrun /mnt/coreutils_probe /mnt/pagh-coreutils")
            kb.key("ret")
            passed = r"(?m)^COREUTILS suite PASS\r?$"
            failed = r"panicked at|PANIC|\[EXC #"
            if wait_for(guest, [failed, passed], h.timeout, label="coreutils suite") != passed:
                raise HarnessError("coreutils: suite failed or timed out; serial tail:\n"
                                   + tail(guest.serial()))
            ok = h.check("utilities through pagh-sh + PATH and real ext2", True,
                         "argv0, stdin, output, file contents, errors, symlinks, same-file refusal")
            text = guest.serial()
            ok &= h.check("touch updates ext2 timestamps", "COREUTILS touch-existing times PASS" in text,
                          "read the changed atime and mtime through stat/fstat")
            ok &= h.check("musl abort delivers SIGABRT", "COREUTILS musl abort PASS" in text and
                          re.search(r"\[signal\] pid=\d+ sig=6 default-terminate", text) is not None,
                          "waited for the aborted child without a ring-3 exception")
            offset = len(text)
            kb.text("echo COREUTILS_RETURNED")
            kb.key("ret")
            ok &= h.check("kernel console remains usable",
                          wait_for(guest, [r"(?m)^COREUTILS_RETURNED\r?$"], 30.0,
                                   start=offset, label="kernel console") is not None,
                          "returned to kernel shell")
            return ("PASS", EXIT_PASS) if ok else ("FAIL", EXIT_FAIL)
        finally:
            if h.guest is not None:
                h.guest.stop()


def mode_usb_storage(h: "Harness") -> tuple[str, int]:
    """Exercise USB BOT/SCSI discovery and a real read-only FAT32 mount.

    The system ext2 volume and the USB image are independent temporary files.
    The second one is generated by ``usb_fat32.py`` and attached through QEMU's
    ``usb-storage`` device on xHCI. The guest-side probe makes the actual
    ``/dev/uevent`` read, ``mount(vfat, MS_RDONLY)``, file read, ``statfs``,
    write rejection and ``umount`` syscalls; the host only prepares/injects the
    probe and compares the image hash around QEMU teardown.
    """
    a = h.a
    with tempfile.TemporaryDirectory(prefix="pagh-usb-storage-") as temp_name:
        temp = pathlib.Path(temp_name)
        system_disk = temp / "system-ext2.img"
        usb_image = temp / "usb-fat32-mbr.img"
        probe = _freestanding_probe_binary(temp, "usb_probe")
        image_info = usb_fat32.create_usb_fat32_image(usb_image)
        before_sha = sha256_file(usb_image)
        h.metrics["USB image"] = f"temporary FAT32 MBR ({image_info['volume_bytes']} bytes)"
        h.metrics["USB image sha256 before"] = before_sha

        try:
            _prepare_probe_system_disk(h, system_disk, probe, "usb_probe")
            h.boot(need_keyboard=True, disk=system_disk, net=False,
                   usb_storage_disk=usb_image)
            assert h.guest is not None and h.kb is not None
            guest, kb = h.guest, h.kb
            if not wait_for_shell(guest, kb, a, a.boot_timeout):
                raise HarnessError("usb-storage: shell never appeared with USB image; "
                                   f"serial tail:\n{tail(guest.serial())}")

            if wait_for(guest, [r"usb-msc: dev=usb0 "], h.timeout,
                        label="USB mass-storage enumeration") is None:
                raise HarnessError("usb-storage: no usb-msc enumeration marker; serial tail:\n"
                                   + tail(guest.serial()))
            if wait_for(guest, [r"part: MBR on usb0: 1 partition\(s\)"], h.timeout,
                        label="USB MBR partition") is None:
                raise HarnessError("usb-storage: usb0 MBR partition was not registered; "
                                   f"serial tail:\n{tail(guest.serial())}")

            command = ("lxrun /mnt/usb_probe ro-fat usb0p1 /usb0p1 "
                       f"/usb0p1/{image_info['filename']} {image_info['payload']}")
            log(f"usb-storage: typing real probe: {command}")
            kb.text(command)
            kb.key("ret")
            pass_marker = r"(?m)UPROBE ro-fat result=pass\r?$"
            fail_marker = r"(?m)UPROBE (?:ro-fat result=fail|usage|unknown mode)\r?$"
            launch_error = r"lxrun: /mnt/usb_probe: [^\r\n]+"
            result = wait_for(guest, [launch_error, fail_marker, pass_marker],
                              h.timeout, label="USB FAT32 read-only probe")
            if result != pass_marker:
                reason = ("could not launch probe" if result == launch_error else
                          "probe failed" if result == fail_marker else "probe timed out")
                raise HarnessError(f"usb-storage: {reason}; serial tail:\n"
                                   + tail(guest.serial())[-1800:])
            time.sleep(a.settle)
            text = guest.serial()
            ok = h.check(
                "QEMU command line carries xHCI USB mass storage",
                any(token.startswith("qemu-xhci") for token in guest.argv)
                and any(token.startswith("usb-storage,") for token in guest.argv),
                "-device qemu-xhci + -device usb-storage")
            ok &= h.check("USB BOT/SCSI enumeration registered usb0",
                          bool(re.search(r"usb-msc: dev=usb0 ", text)),
                          regex_first(r"usb-msc:[^\r\n]*", text) or "not found")
            ok &= h.check("MBR registered usb0p1", "part: MBR on usb0: 1 partition(s)" in text,
                          regex_first(r"part: MBR on usb0[^\r\n]*", text) or "not found")
            ok &= h.check("/dev/uevent reported a FAT32 ADD record",
                          bool(re.search(r"UPROBE uevent add dev=usb0p1 fs=6 read_only=1\b", text)),
                          regex_first(r"UPROBE uevent add[^\r\n]*", text) or "not found")
            ok &= h.check("mount(vfat, MS_RDONLY) succeeded",
                          "UPROBE ro-fat mount rc=0" in text,
                          regex_first(r"UPROBE ro-fat mount[^\r\n]*", text) or "not found")
            expected_len = int(image_info["payload_bytes"])
            read_line = regex_first(r"UPROBE ro-fat read rc=-?\d+ match=(?:yes|no)", text)
            ok &= h.check("known FAT32 test file was read and compared",
                          bool(re.search(rf"UPROBE ro-fat read rc={expected_len} match=yes", text)),
                          read_line or "not found")
            ok &= h.check("statfs returned FAT32 magic 0x4d44",
                          bool(re.search(r"UPROBE ro-fat statfs rc=0 type=19780 hex=0x0*4d44", text)),
                          regex_first(r"UPROBE ro-fat statfs[^\r\n]*", text) or "not found")
            ok &= h.check("statfs reported ST_RDONLY",
                          bool(re.search(r"UPROBE ro-fat statfs rc=0[^\r\n]* read_only=1\b", text)),
                          regex_first(r"UPROBE ro-fat statfs[^\r\n]*", text) or "not found")
            ok &= h.check("write attempt was rejected with EROFS=30",
                          bool(re.search(r"UPROBE ro-fat (?:write open=-30|write open=-?\d+ write=-30)", text)),
                          regex_first(r"UPROBE ro-fat write[^\r\n]*", text) or "not found")
            ok &= h.check("read-only USB volume unmounted cleanly",
                          "UPROBE ro-fat umount rc=0" in text,
                          regex_first(r"UPROBE ro-fat umount[^\r\n]*", text) or "not found")
            ok &= h.check("probe completed without an internal failure marker",
                          "UPROBE ro-fat result=fail" not in text,
                          "no UPROBE failure line")
            crashes = re.findall(r"PANIC|\[EXC [^\]]+\]|DOUBLE FREE|PAGE FAULT", text)
            ok &= h.check("no panic/exception during USB storage run", not crashes,
                          crashes[0] if crashes else "none")
            h.metrics["probe"] = "ro-fat /dev/uevent + mount + read + statfs + EROFS + umount"
        finally:
            # Hash only after QEMU has stopped. A RO mount must leave the
            # generated FAT32 medium byte-identical, even if the probe failed.
            if h.guest is not None:
                h.guest.stop()
            after_sha = sha256_file(usb_image)
            h.metrics["USB image sha256 after"] = after_sha
            image_unchanged = h.check("USB image unchanged across QEMU", after_sha == before_sha,
                                      f"before={before_sha} after={after_sha}")
        # Keep exceptions from setup/probing intact; only a completed probe can
        # reach this verdict, and its result includes the post-stop image hash.
        ok &= image_unchanged
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)


def _ppkg_command_result(output: str, marker: str) -> bool | None:
    """Return a verdict only after a fresh prompt, never the echoed input line."""
    prompt = r"(?:\r?\n)" + re.escape(SHELL_PROMPT) + r"[ \t]*(?:$|\r?\n)"
    if re.search(prompt, output) is None:
        return None
    return re.search(marker, output) is not None


def _ppkg_probe_repository(directory: pathlib.Path, udp_port: int) -> pathlib.Path:
    """Add an ABI probe to a private, explicitly test-key-signed repository."""
    import mini_repo
    directory.mkdir(parents=True, exist_ok=True)
    compiler = shutil.which("gcc") or shutil.which("clang")
    if not compiler:
        raise SetupError("ppkg-userspace: gcc or clang is required for the ring-3 probe")
    executable = directory / "ppkg-probe"
    run_checked([compiler, "-static", "-nostdlib", "-ffreestanding", "-fno-stack-protector",
                 f"-DPPKG_UDP_PORT={udp_port}",
                 "-fno-pie", "-no-pie", "-Os", "-o", str(executable),
                 str(TOOLS / "ppkg_probe.c"), "-Wl,-e,_start", "-Wl,--build-id=none"],
                "ppkg filesystem probe build", timeout=120)
    repository = directory / "mirror"
    shutil.copytree(MINI_REPO, repository)
    control = mini_repo.make_tar_gz([{"name": "control", "data":
        b"Package: ppkg-probe\nVersion: 1.0\nArchitecture: amd64\n"}])
    payload = mini_repo.make_tar_gz([{"name": "usr/bin/ppkg-probe", "mode": 0o755,
                                        "data": executable.read_bytes()}])
    deb = mini_repo.build_deb(control, payload)
    pool = repository / "pool/main/p/ppkg-probe"
    pool.mkdir(parents=True)
    (pool / "ppkg-probe_1.0_amd64.deb").write_bytes(deb)
    suite = repository / "dists/stable"
    index = suite / "main/binary-amd64/Packages"
    packages = index.read_bytes() + mini_repo.stanza("ppkg-probe", "stable", deb, "1.0", "filesystem ABI probe")
    compressed = mini_repo.gzip_bytes(packages)
    index.write_bytes(packages)
    index.with_name("Packages.gz").write_bytes(compressed)
    release = mini_repo.suite_release("stable", packages, compressed)
    (suite / "Release").write_bytes(release)
    mini_repo.sign_release(str(suite), release, "test")
    return repository


def mode_ppkg_userspace(h: Harness) -> tuple[str, int]:
    """Exercise actual ring-3 ppkg with the ordinary kernel.

    This mode explicitly stages the separate test-key executable into a private
    boot tree and a fresh temporary system disk. Ordinary staging always keeps
    the production executable. BOOTID proves which kernel ran.
    """
    live = h.a.live
    if h.features:
        raise SetupError("ppkg-userspace requires the ordinary kernel without reference features")
    server = worker = udp_server = udp_worker = None
    binary = ROOT / "rust-apps/out/ppkg"
    try:
        if not live:
            import socketserver
            class Echo(socketserver.BaseRequestHandler):
                def handle(self):
                    payload, sock = self.request
                    sock.sendto(payload, self.client_address)
            udp_server = socketserver.ThreadingUDPServer(("127.0.0.1", 0), Echo)
            run_checked([sys.executable, str(TOOLS / "build-ppkg.py"), "--test-repo"], "test ppkg build", timeout=1800)
            binary = ROOT / "rust-apps/out/ppkg-test"
            shutil.copy2(binary, h.stage_dir / "ppkg")
            repository = _ppkg_probe_repository(h.run_dir, udp_server.server_address[1])
            udp_worker = threading.Thread(target=udp_server.serve_forever, daemon=True)
            udp_worker.start()
            handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(repository))
            server = http.server.ThreadingHTTPServer(("0.0.0.0", 0), handler)
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
        h.run_dir.mkdir(parents=True, exist_ok=True)
        disk = h.run_dir / "ppkg-system.img"
        prepare_usb_menu_disk(disk)
        h.boot(need_keyboard=True, disk=disk)
        assert h.guest is not None and h.kb is not None
        if wait_for(h.guest, [r"part: MBR on virtio-blk0: 2 partition\(s\)"],
                    h.a.boot_timeout, label="private ppkg disk menu") is None:
            raise HarnessError("userspace ppkg: private disk did not reach the format menu")
        time.sleep(3.0)  # allow the first framebuffer menu to finish before typing
        h.kb.key("f")
        time.sleep(1.2)
        h.kb.text("virtio-blk0p1")
        h.kb.key("ret")
        if wait_for(h.guest, [r"ext2 mounted at /mnt"], h.a.boot_timeout,
                    label="private ppkg disk formatted") is None:
            raise HarnessError("userspace ppkg: private partition was not formatted")
        if not wait_for_shell(h.guest, h.kb, h.a, h.a.boot_timeout):
            raise HarnessError("userspace ppkg: shell did not start")

        def command(text: str, marker: str) -> bool:
            log(f"type: {text}")
            h.kb.text(text)
            # The first prompt may still arrive while keyboard input is queued.
            # Start after typing, and require a fresh prompt line after Enter;
            # a prompt prefixed to the echoed command is not completion.
            offset = len(h.guest.serial())
            h.kb.key("ret")
            deadline = time.monotonic() + h.timeout
            while time.monotonic() < deadline:
                output = h.guest.serial()[offset:]
                found = _ppkg_command_result(output, marker)
                if found is not None:
                    return h.check(text, found, marker if found else tail(output, 15))
                fatal = r"PANIC|PPROBE FAIL|ppkg: .*failed|ppkg: .*error"
                if text != "selftest":
                    fatal += r"|\[EXC"
                if re.search(fatal, output):
                    break
                time.sleep(0.5)
            return h.check(text, False, tail(h.guest.serial()[offset:], 15))

        if live:
            ok = command("ppkg update", r"ppkg: done - \d+ packages available")
            matched = re.search(r"ppkg: done - (\d+) packages available", h.guest.serial())
            ok &= h.check("full signed Debian index over userspace HTTPS",
                          matched is not None and int(matched.group(1)) >= 50000,
                          matched.group(0) if matched else "index did not finish")
            if ok:
                ok &= command("ppkg show busybox-static", r"Package: busybox-static")
                ok &= command("ppkg install --progress=plain busybox-static", r"ppkg: installed busybox-static")
            if ok:
                ok &= command("lxrun /mnt/usr/bin/busybox echo ppkg-userspace-live-ok",
                              r"(?m)^ppkg-userspace-live-ok\r?$")
        else:
            assert server is not None
            ok = command(f"ppkg setmirror http://10.0.2.2:{server.server_port} /", r"ppkg: mirror set to")
            if ok:
                ok &= command("ppkg update", r"ppkg: done - \d+ packages available")
            if ok:
                ok &= command("ppkg show hello-pagh", r"Package: hello-pagh")
                ok &= command("ppkg install --progress=plain hello-pagh links-pagh ppkg-probe", r"ppkg: installed ppkg-probe")
            if ok:
                ok &= command("lxrun /mnt/usr/bin/hello-pagh", r"hello from apt")
                ok &= command("lxrun /mnt/usr/bin/ppkg-probe", r"PPROBE PASS dirfd nofollow hardlink stat mode fsync ownership")
                ok &= h.check("UDP recvmsg scatter/truncation/address bounds/nonblocking",
                              "PPROBE UDP recvmsg scatter truncation sender-bound dontwait PASS" in h.guest.serial())
                ok &= h.check("UDP sendmmsg paired requests and partial completion",
                              "PPROBE UDP sendmmsg paired and partial PASS" in h.guest.serial())
        crashes = re.findall(r"PANIC|\[EXC|DOUBLE FREE", h.guest.serial())
        ok &= h.check("no kernel/user exception during package operations", not crashes, str(crashes))
        if h.a.kernel_selftest:
            ok &= command("selftest", r"SELFTEST SUMMARY: \d+ routines, 0 failed checks, \d+ skipped")
        h.metrics["ppkg binary sha256"] = sha256_file(binary)
        h.metrics["package engine"] = "ring 3; ordinary kernel; separate commands"
        h.metrics["repository"] = "Debian HTTPS; production keyring" if live else "signed test mini-repo"
        return ("PASS" if ok else "FAIL"), (EXIT_PASS if ok else EXIT_FAIL)
    finally:
        if server is not None:
            server.shutdown()
            server.server_close()
        if worker is not None:
            worker.join(timeout=5)
        if udp_server is not None:
            if udp_worker is not None:
                udp_server.shutdown()
            udp_server.server_close()
        if udp_worker is not None:
            udp_worker.join(timeout=5)


MODES = {
    "ppkg-userspace": mode_ppkg_userspace,
    "selftest": mode_selftest,
    "local-mirror": mode_local_mirror,
    "live-update": mode_live_update,
    "bigindex": mode_bigindex,
    "bench": mode_bench,
    "shell": mode_shell,
    "tcp-shot": mode_tcp_shot,
    "usb": mode_usb,
    "rndis": mode_rndis,
    "scroll": mode_scroll,
    "desktop": mode_desktop,
    "termux": mode_termux,
    "termwindow": mode_termwindow,
    "groups": mode_groups,
    "netperms": mode_netperms,
    "pagh-sh": mode_pagh_sh,
    "coreutils": mode_coreutils,
    "opencode": mode_opencode,
    "rustc": mode_rustc,
    "usb-storage": mode_usb_storage,
    "smoke": mode_smoke,
    "boot-check": mode_boot_check,
    "restore": mode_restore,
}


# ───────────────────────── CLI ─────────────────────────


def sweep_stale_run_dirs() -> None:
    """Remove per-run NVRAM/stage dirs left behind by a killed run.

    Runs inside the cross-worktree lock, so no live run can own one of these.
    """
    for d in sorted(CACHE.glob("e2e_run_*")):
        if d.is_dir() and not d.name.endswith(f"_{os.getpid()}"):
            shutil.rmtree(d, ignore_errors=True)


def build_parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    g = common.add_argument_group("build")
    g.add_argument("--features", default="", metavar="LIST",
                   help="extra cargo features (comma-separated); ADDED to the mode's "
                        "required features")
    g.add_argument("--debug", action="store_true", help="debug profile (default release)")
    g.add_argument("--limine-dir", default=os.environ.get("LIMINE_DIR", ""),
                   help="Limine dir (default: any local limine*/ tree via tools/limine.py)")
    common.add_argument("--stage-dir", default=None,
                        help="boot tree directory (default iso_root)")
    q = common.add_argument_group("qemu")
    q.add_argument("--accel", choices=("kvm", "tcg"), help="QEMU accelerator (opencode: kvm)")
    q.add_argument("--cpu", default=os.environ.get("PAGH_QEMU_CPU"),
                   help="QEMU CPU model (default max: the TLS path needs RDSEED/RDRAND)")
    q.add_argument("--memory", help="guest RAM (default 1024M, opencode: 4096M)")
    q.add_argument("--vga", default="",
                   help="force the emulated VGA EDID preferred mode (WxH, e.g. "
                        "1280x720); Limine then picks it as the framebuffer mode. "
                        "Default: QEMU's own preferred mode (1280x800). Geometry "
                        "scenarios use this to cover 16:9 as well as 16:10.")
    q.add_argument("--disk", default=None,
                   help="data disk image (default: per-run scratch copy of disk.img)")
    q.add_argument("--nvme", action="store_true",
                   help="attach the data disk as an NVMe controller instead of "
                        "virtio-blk (exercises the NVMe PRP-list/queue-depth path; "
                        "boot falls back to NVMe when virtio-blk is absent)")
    q.add_argument("--reuse-scratch-disk", action="store_true",
                   help="reuse .cache/e2e_disk.img instead of re-copying disk.img")
    q.add_argument("--ovmf", default=os.environ.get("OVMF", "OVMF.fd"))
    q.add_argument("--provision", choices=["skip", "yes", "ask"], default="skip",
                   help="answer to the legacy first-boot [Y/n] python3 question "
                        "(default skip = 'n'; kernels that never ask it ignore this)")
    q.add_argument("--key-delay", type=float, default=0.15,
                   help="delay between injected keystrokes, seconds")
    q.add_argument("--poll", type=float, default=1.5, help="serial poll interval, seconds")
    t = common.add_argument_group("timeouts")
    t.add_argument("--timeout", type=float, default=None,
                   help="max seconds to wait for the primary marker (mode default)")
    t.add_argument("--boot-timeout", type=float, default=300.0,
                   help="max seconds to reach the shell prompt")
    t.add_argument("--settle", type=float, default=4.0,
                   help="extra seconds to let late output land before teardown")
    r = common.add_argument_group("evidence")
    r.add_argument("--serial-log", default=None, help="serial capture path (mode default)")
    r.add_argument("--json", default=None, help="summary JSON path (default .cache/…)")
    r.add_argument("--evidence-regex", action="append", default=[],
                   help="evidence filter (repeatable; overrides the mode default)")
    r.add_argument("--evidence-limit", type=int, default=200)
    r.add_argument("--expect", action="append", default=[],
                   help="extra regex that MUST match the serial log (repeatable)")
    r.add_argument("--extra-wait", action="append", default=[],
                   help="extra regex reported best-effort at the end (repeatable)")
    common.add_argument("--rtc", default=None,
                        help="QEMU -rtc string, e.g. 'base=2020-01-01' to boot with a clock "
                             "before 2025-01-01 (exercise the TLS clock gate / #32 ClockUnset "
                             "case end to end)")
    common.add_argument("--lock-file", default=os.environ.get("PAGH_E2E_LOCK", ""),
                        help="cross-worktree run lock (default /tmp/pagh-e2e.lock; "
                             "$PAGH_E2E_LOCK)")
    common.add_argument("--require-boot-proof", action="store_true",
                        help="fail (exit 2) unless the guest provably printed the per-run "
                            "BOOTID of the staged image; becomes the default once the kernel "
                            "half (tools/e2e_bootid_kernel.patch) is in main")
    common.add_argument("--keep-artifacts", action="store_true",
                        help="keep the tested (feature) ELF and logs instead of "
                             "restoring the default iso_root/pagh.elf")

    p = argparse.ArgumentParser(
        prog="e2e.py", parents=[common], description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="mode", required=True)
    ppkg = sub.add_parser("ppkg-userspace", parents=[common],
                   help="real ring-3 ppkg update/show/install against the signed local repository")
    ppkg.add_argument("--live", action="store_true",
                      help="production ppkg and full Debian HTTPS index + busybox-static install/run")
    ppkg.add_argument("--kernel-selftest", action="store_true",
                      help="run the in-guest kernel selftest after the package operations")

    sel = sub.add_parser("selftest", parents=[common],
                         help="boot the default kernel, run the in-guest `selftest` shell "
                              "command, collect the PASS/FAIL summary")
    sel.add_argument("--cmd", action="append", default=[],
                     help="shell command to type (repeatable; default: selftest)")

    lm = sub.add_parser("local-mirror", parents=[common],
                        help="deterministic local-mirror apt E2E (replaces "
                             "e2e_local_mirror.ps1)")
    lm.add_argument("--port", type=int, default=8000)

    lu = sub.add_parser("live-update", parents=[common],
                        help="live apt update against deb.debian.org (replaces "
                             "e2e_live_update.ps1; soft timeout)")
    lu.add_argument("--allow-partial", action="store_true",
                    help="exit 0 when the run is still progressing at the soft timeout")

    bi = sub.add_parser("bigindex", parents=[common],
                        help="big-index apt parse repro (replaces e2e_bigindex.ps1)")
    bi.add_argument("--stanzas", type=int, default=60000)
    bi.add_argument("--port", type=int, default=8000)
    bi.add_argument("--in-ram", action="store_true", help="also enable lx_bigindex_inram")
    bi.add_argument("--allow-small-index", action="store_true",
                    help="permit --stanzas below the regression scale floor (see "
                         "BIGINDEX_MIN_STANZAS); the verdict is then NOT #17 evidence")
    bi.add_argument("--expect-crash", action="store_true",
                    help="invert the verdict: PASS iff [EXC #14] is reproduced")

    bn = sub.add_parser("bench", parents=[common],
                        help="apt performance benchmark: signed local bench repo, "
                             "two `apt update` rounds + one multi-package install "
                             "(`lx_apt_bench`)")
    bn.add_argument("--stanzas", type=int, default=5000,
                    help="Packages stanzas in the benchmark index (5k/50k)")
    bn.add_argument("--size-mib", type=int, default=24,
                    help="total decompressed .deb payload installed in the transaction")
    bn.add_argument("--port", type=int, default=8000)
    bn.add_argument("--bench-out", default=None,
                    help="benchmark repo directory (default .cache/apt_bench_<stanzas>_<mib>)")
    bn.add_argument("--max-heap-kib", type=int, default=16384,
                    help="fail if the install's heap_peak_kib exceeds this (0 = no bound, "
                         "for baseline measurements)")

    sh = sub.add_parser("shell", parents=[common],
                        help="generic interactive mode: type shell commands, assert on serial")
    sh.add_argument("--cmd", action="append", default=[],
                    help="shell command to type + Enter (repeatable)")
    sh.add_argument("--script", default=None,
                    help="interaction script (see the module docstring for the DSL)")

    gp = sub.add_parser(
        "groups", parents=[common],
        help="Phase-1 group model: getgroups/setgroups and VFS group checks from "
             "ring 3 via a static probe (root, dropped uid, su oleg)")
    gp.add_argument("--reuse-groups-disk", action="store_true",
                    help="reuse .cache/e2e_groups_disk.img (already formatted/injected)")

    npp = sub.add_parser(
        "netperms", parents=[common],
        help="AF_INET bind/listen port gate and SOCK_RAW gate from ring 3 via a "
             "static probe (root, dropped uid)")
    npp.add_argument("--reuse-netperms-disk", action="store_true",
                     help="reuse .cache/e2e_netperms_disk.img (already formatted/injected)")

    ts = sub.add_parser("tcp-shot", parents=[common],
                        help="regression: a peer that replies and closes in one burst "
                             "(exercises connect(2) completion and the shell's `nc`)")
    ts.add_argument("--port", type=int, default=8099,
                    help="host TCP port the guest reaches as 10.0.2.2:<port> (default 8099)")

    sub.add_parser("scroll", parents=[common],
                   help="console scroll acceptance: PS/2 wheel (QMP), PageUp/PageDown, "
                        "reset to the live bottom, and a pixel-diffing screenshot pair")

    dp = sub.add_parser(
        "desktop", parents=[common],
        help="Desktop B acceptance: static pagh-desktop on /dev/fb0 + "
             "/dev/input/event0, QEMU framebuffer screenshots, evdev keyboard/mouse, "
             "console takeover after exit")
    dp.add_argument("--skip-build", action="store_true",
                    help="use existing static pagh-desktop binaries in "
                         "rust-apps/pagh-desktop/target/x86_64-unknown-linux-musl/release")
    dp.add_argument("--reuse-desktop-disk", action="store_true",
                    help="reuse .cache/e2e_desktop_disk.img (already formatted/injected)")
    dp.add_argument("--run-ms", type=int, default=20_000,
                    help="desktop lifetime passed as --exit-after-ms (default 20000)")
    dp.add_argument("--legacy-demo", action="store_true",
                    help="run the previous demo-client scenario (pagh-desktop-demo + "
                         "--spawn-demo) instead of the REAL pagh-files/pagh-terminal "
                         "windows; the demo client is a test-only fallback and is "
                         "injected into the disk for this mode alone")
    dp.add_argument("--pd-lifetime-ms", type=int, default=1_800_000,
                    help="compositor lifetime in the real-apps path passed as "
                         "--exit-after-ms (default 1800000; the scenario is bounded by the "
                         "harness teardown, the deadline only guards a hang — the QEMU/TCG "
                         "run of phase 2 has been observed above 1500 s)")
    dp.add_argument("--serial-start-timeout", type=float, default=25.0,
                    help="fail-fast window for the first serial bytes/kernel banner after "
                         "each boot; separates firmware-not-started from kernel-silent "
                         "0-serial failures (default 25 s)")
    dp.add_argument("--selfcheck-ms", type=int, default=3_000,
                    help="delay of the in-guest fbdev selfcheck (default 3000)")

    tx = sub.add_parser(
        "termux", parents=[common],
        help="Stage-4 terminal window acceptance: history/editing/scrollback/"
             "selection/nano + exit/restart + 20 close/reopen cycles + two-window "
             "input isolation, driven over QEMU PS/2 and verified by marker files "
             "written to the ext2 data disk")
    tx.add_argument("--skip-build", action="store_true",
                    help="use existing static pagh-desktop/pagh-terminal binaries")
    tx.add_argument("--reuse-desktop-disk", action="store_true",
                    help="reuse .cache/e2e_termux_disk.img (already formatted/injected)")
    tx.add_argument("--serial-start-timeout", type=float, default=25.0,
                    help="fail-fast window for the first serial bytes/kernel banner "
                         "after each boot (default 25 s)")

    tw = sub.add_parser(
        "termwindow", parents=[common],
        help="Stage-2 acceptance: the desktop terminal window is a FULL kernel-shell "
             "session — every registry command, bare-name nano/fastfetch via PATH, "
             "and nano save verified from the ext2 image")
    tw.add_argument("--skip-build", action="store_true",
                    help="use existing static pagh-desktop/pagh-terminal binaries")
    tw.add_argument("--reuse-termwindow-disk", action="store_true",
                    help="reuse .cache/e2e_termwindow_disk_<mb>mb.img")
    tw.add_argument("--term-size", default="1180x700",
                    help="window size passed to pagh-terminal --size (default 1180x700)")
    tw.add_argument("--pd-lifetime-ms", type=int, default=3_600_000,
                    help="compositor lifetime passed as --exit-after-ms (default 3600000)")
    tw.add_argument("--selfcheck-ms", type=int, default=3_000,
                    help="delay of the in-guest fbdev selfcheck (default 3000)")
    tw.add_argument("--term-settle", type=float, default=2.5,
                    help="settle after each window keystroke burst (default 2.5 s)")
    tw.add_argument("--settle-shot", type=float, default=1.5,
                    help="settle before a per-command screenshot (default 1.5 s)")
    tw.add_argument("--cmd-timeout", type=float, default=90.0,
                    help="timeout for one window command's DIAG round trip (default 90 s)")
    tw.add_argument("--ppkg-timeout", type=float, default=1500.0,
                    help="timeout for `ppkg update`/`ppkg install` in the window")
    tw.add_argument("--no-net", action="store_true",
                    help="boot without e1000 (ppkg update/install will fail)")
    tw.add_argument("--no-distro", action="store_true",
                    help="skip the distro userland step (ppkg, lxrun nano, fastfetch)")
    tw.add_argument("--disk-mb", type=int, default=256,
                    help="size of the pagh-owned volume that ppkg installs into "
                         "(default 256 MiB; 64 MiB holds only the injected binaries)")
    tw.add_argument("--serial-start-timeout", type=float, default=25.0,
                    help="fail-fast window for the first serial bytes after boot")

    sub.add_parser("usb", parents=[common],
                   help="USB-input acceptance: boot the staged image with an "
                        "emulated xHCI controller + USB keyboard + USB mouse, drive "
                        "the boot disk menu and the shell through them, and assert "
                        "the driver's HID evidence on serial")

    sub.add_parser(
        "usb-storage", parents=[common],
        help="USB BOT/SCSI acceptance: attach a generated FAT32 MBR image and run "
             "the freestanding ring-3 read-only mount/read/statfs/write/umount probe")

    rc = sub.add_parser("rustc", parents=[common], help="compile Rust in a networkless guest")
    rc.add_argument("--kernel", action="store_true", help="also build and link Pagh inside Pagh")
    oc = sub.add_parser("opencode", parents=[common],
                        help="OpenCode 2.6.6 TUI, keyboard, mouse and SQLite across a cold restart")
    oc.add_argument("--runtime-dir", default=CACHE / "oc-native",
                    help="verified CLI and Alpine runtime (default .cache/oc-native)")
    oc.add_argument("--fetch", action="store_true",
                    help="download missing pinned runtime archives on the host")
    sub.add_parser("pagh-sh", parents=[common],
                   help="static-musl userspace shell: Command spawn/wait, PATH, "
                        "exec failures, child stdin and return to the kernel console")
    sub.add_parser("coreutils", parents=[common],
                   help="static-musl ls/cat/echo/mkdir/touch/rm/cp/mv through pagh-sh "
                        "and PATH on a private ext2 disk")

    rn = sub.add_parser("rndis", parents=[common],
                        help="USB RNDIS tethering acceptance: boot with no e1000, one "
                             "emulated usb-net, require link/MAC, DHCP, ping and HTTP")
    rn.add_argument("--port", type=int, default=8099,
                    help="host TCP port the guest reaches as 10.0.2.2:<port> (default 8099)")

    sm = sub.add_parser("smoke", parents=[common],
                        help="log-based smoke criteria R4.1/R4.2/R7.4 (replaces "
                             "smoke_assertions.ps1)")
    sm.add_argument("--local-log", default="serial_e2e.log")
    sm.add_argument("--live-log", default="serial_live.log")
    sm.add_argument("--skip-debug-build", action="store_true")
    sm.add_argument("--soft", action="store_true",
                    help="report only: always exit 0 (the PowerShell script's behaviour)")

    bc = sub.add_parser("boot-check", parents=[common],
                        help="verify a captured serial log against the BOOTID boot-identity "
                             "check (0 verified / 1 fail / 3 unverifiable); used by the "
                             "synthetic guard tests")
    bc.add_argument("--tag", default=None, help="expected BOOTID tag (per-run)")

    sub.add_parser("restore", parents=[common],
                   help="restore iso_root/pagh.elf from the last-run backup "
                        "(crash recovery)")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    mode = args.mode
    if mode in ("opencode", "rustc"):
        if mode == "rustc" and args.kernel and args.timeout is None:
            args.timeout = 3600
        args.accel = args.accel or "kvm"
        args.cpu = args.cpu or ("host,-avx,-avx2,-xsave" if args.accel == "kvm"
                                else "max,-avx,-avx2,-xsave")
        args.memory = args.memory or "4096M"
    else:
        args.cpu = args.cpu or "max"
        args.memory = args.memory or "1024M"
    # Sub-scale refusal is decided BEFORE any build/stage work: it is a property of
    # the request, not of the tree, so a broken or mid-edit working tree must not
    # mask it as a build error (issue #17 follow-up; see BIGINDEX_MIN_STANZAS).
    if (mode == "bigindex" and args.stanzas < BIGINDEX_MIN_STANZAS
            and not args.allow_small_index):
        print(f"[e2e] bigindex: --stanzas {args.stanzas} is below the regression scale "
              f"floor ({BIGINDEX_MIN_STANZAS}). The #14 parse-stage crash was observed "
              f"at ~5459 stanzas, so a smaller index cannot exercise that path and a "
              f"green verdict from it is a false negative, not #17 evidence. Refusing "
              f"to run (exit 2); pass --allow-small-index only for a deliberate "
              f"sub-scale control run.", file=sys.stderr, flush=True)
        print("\nE2E RESULT: REFUSED (sub-scale index) (exit 2)", flush=True)
        return EXIT_SETUP
    # The USB scenario owns its data disk: it must be a deterministic
    # MBR-partitioned image (the boot menu needs rows to drive), and the menu
    # format path names the virtio-blk partition in the typed confirmation. An
    # operator-supplied --disk or the NVMe layout would change what the scenario
    # claims it proved, so refuse before the build instead of silently ignoring it.
    if mode == "desktop" and args.disk:
        print("[e2e] desktop: --disk is not supported: the mode prepares its own "
              "pagh-owned ext2 disk (.cache/e2e_desktop_disk.img) because the kernel "
              "only auto-mounts a volume carrying its WAL marker; pass "
              "--reuse-desktop-disk to iterate on an already prepared image.",
              file=sys.stderr, flush=True)
        print("\nE2E RESULT: REFUSED (desktop mode owns its disk) (exit 2)", flush=True)
        return EXIT_SETUP
    if mode == "termux" and args.disk:
        print("[e2e] termux: --disk is not supported: the mode prepares its own "
              "pagh-owned ext2 disk (.cache/e2e_termux_disk.img) because the marker "
              "files are read back from it; pass --reuse-desktop-disk to iterate.",
              file=sys.stderr, flush=True)
        print("\nE2E RESULT: REFUSED (termux mode owns its disk) (exit 2)", flush=True)
        return EXIT_SETUP
    if mode == "usb" and (args.disk or getattr(args, "nvme", False)):
        print("[e2e] usb: --disk/--nvme are not supported by this mode: it writes its "
              "own deterministic MBR-partitioned 64 MiB disk (.cache/e2e_usb_disk.img) "
              "so the boot disk menu always has rows the USB keyboard can drive, and it "
              "types the virtio-blk partition name in the menu's typed confirmation. "
              "Run `python3 tools/e2e.py usb` for the acceptance claim, or `shell`/"
              "`selftest` with --disk/--nvme for those options.", file=sys.stderr,
              flush=True)
        print("\nE2E RESULT: REFUSED (usb mode owns its disk) (exit 2)", flush=True)
        return EXIT_SETUP
    if mode in ("usb-storage", "ppkg-userspace") and (
            args.disk or getattr(args, "nvme", False) or args.reuse_scratch_disk):
        print(f"[e2e] {mode}: --disk/--nvme are not supported: this mode creates "
              "private temporary disk images; it never reads disk.img or a user-supplied block device, "
              "and does not reuse the normal scratch disk.",
              file=sys.stderr, flush=True)
        print(f"\nE2E RESULT: REFUSED ({mode} owns temporary images) (exit 2)", flush=True)
        return EXIT_SETUP
    if mode in ("usb-storage", "ppkg-userspace"):
        # This mode's acceptance claim explicitly includes boot identity. A
        # kernel that predates the staged [BOOTID] marker cannot produce a
        # trustworthy storage verdict, so do not allow the optional legacy
        # behaviour used by older modes here.
        args.require_boot_proof = True
    if mode in ("pagh-sh", "coreutils", "opencode", "rustc"):
        if args.disk or getattr(args, "nvme", False) or args.reuse_scratch_disk:
            print(f"[e2e] {mode}: --disk/--nvme/--reuse-scratch-disk are not supported; "
                  "this mode owns a private temporary system image.", file=sys.stderr)
            return EXIT_SETUP
        args.require_boot_proof = True
    h = Harness(args, mode)
    verdict, code = "FAIL", EXIT_FAIL
    try:
        with RunLock(pathlib.Path(args.lock_file) if args.lock_file else None):
            sweep_stale_run_dirs()
            if mode not in ("smoke", "restore", "boot-check"):
                h.artifacts.heal_stale()
                h.build_and_stage()
            verdict, code = MODES[mode](h)
            if mode not in ("smoke", "restore", "boot-check"):
                h.verify_boot()  # may raise BootIdentityError -> REFUSED
    except KeyboardInterrupt:
        verdict, code = "INTERRUPTED", 130
    except SetupError as exc:
        print(f"[e2e] setup error: {exc}", file=sys.stderr, flush=True)
        verdict, code = "SETUP-ERROR", EXIT_SETUP
    except BootIdentityError as exc:
        print(f"[e2e] REFUSED: cannot prove which image the guest executed: {exc}",
              file=sys.stderr, flush=True)
        verdict, code = "REFUSED (boot identity)", EXIT_SETUP
    except (HarnessError, subprocess.CalledProcessError) as exc:
        print(f"[e2e] harness failure: {exc}", file=sys.stderr, flush=True)
        verdict, code = "ERROR", EXIT_FAIL
    finally:
        h.cleanup()
    if mode not in ("restore",):
        h.print_report(verdict)
        h.write_summary(verdict, code)
    print(f"\nE2E RESULT: {verdict} (exit {code})", flush=True)
    return code


def _sigterm(signum, _frame):  # pragma: no cover - signal plumbing
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, _sigterm)
    sys.exit(main())
