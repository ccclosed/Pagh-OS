#!/usr/bin/env python3
"""Cross-platform build/link/stage/run driver for pagh."""
from __future__ import annotations
import argparse, os, pathlib, shutil, subprocess, sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import limine  # version-agnostic BOOTX64.EFI locator/installer

ROOT = pathlib.Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-none"


def run(cmd: list[str], *, cwd: pathlib.Path = ROOT) -> None:
    print("+", " ".join(map(str, cmd)), flush=True)
    subprocess.run(cmd, cwd=cwd, check=True)


def require(name: str) -> str:
    path = shutil.which(name)
    if not path:
        raise SystemExit(f"error: required tool not found: {name}")
    return path


def rust_lld() -> str:
    rustc = require("rustc")
    sysroot = subprocess.check_output([rustc, "--print", "sysroot"], text=True).strip()
    exe = "rust-lld.exe" if os.name == "nt" else "rust-lld"
    candidates = list(pathlib.Path(sysroot).glob(f"lib/rustlib/*/bin/{exe}")) + list(pathlib.Path(sysroot).rglob(exe))
    if not candidates:
        raise SystemExit("error: rust-lld not found in the pinned Rust toolchain")
    return str(candidates[0])


def build(profile: str, features: str) -> pathlib.Path:
    cmd = [require("cargo"), "build", "--locked"]
    if profile == "release": cmd.append("--release")
    if features: cmd += ["--features", features]
    run(cmd)
    out = ROOT / "target" / TARGET / profile
    archive = out / ("pagh.lib" if os.name == "nt" else "libpagh.a")
    if not archive.exists():
        # Rust staticlibs on Windows GNU/MSVC installations may still use lib*.a.
        archive = out / "libpagh.a"
    if not archive.exists(): raise SystemExit(f"error: kernel archive not found: {archive}")
    elf = out / "pagh.elf"
    run([rust_lld(), "-flavor", "gnu", "-T", str(ROOT / "linker.ld"), "-nostdlib", "-static",
         "--whole-archive", str(archive), "--no-whole-archive", "-o", str(elf)])
    return elf


def stage(elf: pathlib.Path, limine_dir: str | None) -> pathlib.Path:
    subprocess.run([sys.executable, str(ROOT / "tools/build-ppkg.py")], check=True)
    ppkg = ROOT / "rust-apps/out/ppkg"
    loader = limine.ensure(ROOT, pathlib.Path(limine_dir) if limine_dir else None)
    dest = ROOT / "iso_root"
    shutil.rmtree(dest, ignore_errors=True)
    (dest / "EFI" / "BOOT").mkdir(parents=True)
    shutil.copy2(elf, dest / "pagh.elf")
    shutil.copy2(ppkg, dest / "ppkg")
    shutil.copy2(loader, dest / "EFI" / "BOOT" / "BOOTX64.EFI")
    conf = (ROOT / "boot" / "limine.conf").read_text(encoding="utf-8")
    conf += "\n    module_path: boot():/ppkg\n"
    (dest / "limine.conf").write_text(conf, encoding="utf-8")
    (dest / "EFI" / "BOOT" / "limine.conf").write_text(conf, encoding="utf-8")
    return dest


def resolve_ovmf(requested: str) -> pathlib.Path:
    """Resolve the OVMF firmware image.

    `OVMF.fd` (repo root, git-ignored) or `--ovmf`/`$OVMF` win when present.
    Linux distros ship the same firmware under a system path instead, and the
    live HTTPS checks cannot run without it — so fall back to the known system
    locations rather than failing with "OVMF missing".
    """
    if requested:
        cand = pathlib.Path(requested)
        if not cand.is_absolute():
            cand = ROOT / cand
        if cand.exists():
            return cand
        if requested != "OVMF.fd":
            raise SystemExit(f"error: OVMF missing: {cand}")
    for system in ("/usr/share/edk2/ovmf/OVMF_CODE.fd",
                   "/usr/share/ovmf/OVMF_CODE.fd",
                   "/usr/share/OVMF/OVMF_CODE.fd",
                   "/usr/share/edk2/x64/OVMF_CODE.fd"):
        if pathlib.Path(system).exists():
            return pathlib.Path(system)
    raise SystemExit(
        "error: OVMF missing: no OVMF.fd in the repo root and no system firmware "
        "found (install edk2-ovmf / ovmf, or pass --ovmf <path>)")


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("command", choices=["build", "stage", "run"], nargs="?", default="build")
    p.add_argument("--release", action="store_true")
    p.add_argument("--features", default="")
    p.add_argument("--limine-dir", default=os.environ.get("LIMINE_DIR", ""),
                   help="Limine dir (default: auto-detect any limine*/ tree, download if missing)")
    p.add_argument("--ovmf", default=os.environ.get("OVMF", "OVMF.fd"))
    p.add_argument("--disk", default=os.environ.get("PAGH_DISK", "disk.img"))
    p.add_argument("--cpu", default=os.environ.get("PAGH_QEMU_CPU", "max"),
                   help="QEMU CPU model (default 'max': the TLS path needs RDSEED/RDRAND, "
                        "which the default qemu64 model does not expose -> stage=entropy)")
    a = p.parse_args()
    elf = build("release" if a.release else "debug", a.features)
    print(f"linked: {elf}")
    if a.command == "build": return
    esp = stage(elf, a.limine_dir)
    if a.command == "stage": return
    ovmf, disk = resolve_ovmf(a.ovmf), ROOT / a.disk
    qemu, qimg = require("qemu-system-x86_64"), require("qemu-img")
    if not disk.exists(): run([qimg, "create", "-f", "raw", str(disk), "64M"])
    run([qemu, "-cpu", a.cpu, "-bios", str(ovmf), "-drive", f"file=fat:rw:{esp},format=raw",
         "-drive", f"file={disk},format=raw,if=none,id=hd0", "-device", "virtio-blk-pci,drive=hd0",
         "-netdev", "user,id=net0,hostfwd=tcp::5555-:7,hostfwd=udp::5555-:7",
         "-device", "e1000,netdev=net0", "-m", "1024M", "-serial", "stdio",
         "-no-reboot", "-no-shutdown", "-d", "int,cpu_reset,guest_errors", "-D", "qemu_debug.log"])

if __name__ == "__main__":
    main()
