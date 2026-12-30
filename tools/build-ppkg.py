#!/usr/bin/env python3
"""Build the ring-3 package manager and stage its static ELF.

The pinned Rust toolchain must have x86_64-unknown-linux-musl installed
(`rustup target add x86_64-unknown-linux-musl`). Rust's self-contained musl
runtime and rust-lld make this usable from non-x86 build hosts too.
"""
from __future__ import annotations
import argparse
import pathlib
import shutil
import struct
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
CRATE = ROOT / "rust-apps/ppkg"
TARGET = "x86_64-unknown-linux-musl"


def validate_elf(path: pathlib.Path) -> None:
    data = path.read_bytes()
    if len(data) < 64 or data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != 62:
        raise ValueError(f"{path}: expected a little-endian x86-64 ELF")
    offset = struct.unpack_from("<Q", data, 32)[0]
    size, count = struct.unpack_from("<HH", data, 54)
    if size < 56 or offset + size * count > len(data):
        raise ValueError("invalid ELF program headers")
    for i in range(count):
        if struct.unpack_from("<I", data, offset + i * size)[0] == 3:
            raise ValueError("ppkg must be statically linked (PT_INTERP is present)")


def build(*, test_repo: bool = False, debug: bool = False) -> pathlib.Path:
    sysroot = pathlib.Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    lld = next(iter(sysroot.glob("lib/rustlib/*/bin/rust-lld")), None)
    if lld is None:
        raise SystemExit("rust-lld missing from the pinned Rust toolchain")
    command = ["cargo", "build", "--locked", "--target", TARGET,
               "--config", f'target.{TARGET}.linker="{lld}"',
               "--config", f'target.{TARGET}.rustflags=["-Clink-self-contained=yes", "--cfg", \'curve25519_dalek_backend="serial"\', "--cfg", "polyval_force_soft", "--cfg", "aes_force_soft"]']
    if not debug:
        command.append("--release")
    if test_repo:
        command += ["--features", "test-repo"]
    subprocess.run(command, cwd=CRATE, check=True)
    source = CRATE / "target" / TARGET / ("debug" if debug else "release") / "ppkg"
    validate_elf(source)
    dest = ROOT / "rust-apps/out" / ("ppkg-test" if test_repo else "ppkg")
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, dest)
    dest.chmod(0o755)
    print(f"userspace ppkg: {dest}", flush=True)
    return dest


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-repo", action="store_true", help="explicit test binary; never used by normal staging")
    parser.add_argument("--debug", action="store_true")
    args = parser.parse_args()
    build(test_repo=args.test_repo, debug=args.debug)
