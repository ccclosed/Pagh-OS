"""Offline guest acceptance for OpenCode 2.6.6; used by tools/e2e.py opencode.

Only the four pinned ELF files cross into the private image. No host HOME,
OpenCode configuration, server metadata or previously opened database is used.
"""
from __future__ import annotations

from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import tempfile
import time
import urllib.request


class SetupFailure(Exception):
    pass


class Failure(Exception):
    pass


CLI_SHA256 = "3a056e93600ae42293008b5d9a30001f9603d92a2169a99274d9fe7e6845e8db"
ALPINE = "https://dl-cdn.alpinelinux.org/alpine/v3.22/main/x86_64/"
NPM = "https://registry.npmjs.org/@opencode/cli-linux-x64-baseline-musl/-/"
# Local archive, source, archive SHA-256, member, installed name, ELF SHA-256.
RUNTIME = (
    ("opencode.tgz", NPM + "cli-linux-x64-baseline-musl-2.6.6.tgz",
     "a60ae51e98cef27d3155edf274c8cd33182599145b170cf705803c0b8dfafb7c",
     "package/bin/opencode", "/usr/bin/opencode", CLI_SHA256),
    ("musl.apk", ALPINE + "musl-1.2.5-r13.apk",
     "359890bc7c4dc5fee7a85192de60a471c987e4664767288578beca60a44db2c8",
     "lib/ld-musl-x86_64.so.1", "/lib/ld-musl-x86_64.so.1",
     "6600020aec4ea506e4310a4f48ce8a998e85885d90863bade0e7344dcb067552"),
    ("libstdcxx.apk", ALPINE + "libstdc++-14.2.0-r6.apk",
     "939f7c99898f3e8154207a17f4acbe8bc40437e1bb1b43f5525620ca9e452a2e",
     "usr/lib/libstdc++.so.6.0.33", "/usr/lib/libstdc++.so.6",
     "5d72f927924ae6b0b27febbab7598e0684b3cce9b377ef93315be96e11812f3a"),
    ("libgcc.apk", ALPINE + "libgcc-14.2.0-r6.apk",
     "04f3467bc967e705221a843fe4d3de5850db826e571686e0c0ed453d38cb5c59",
     "usr/lib/libgcc_s.so.1", "/usr/lib/libgcc_s.so.1",
     "0cd532bd6739a5419c5a14e8897ad4e9de0df77c9f4e8e6ba202e369a8c8b4e5"),
)


def verify(path: Path, digest: str) -> None:
    h = hashlib.sha256()
    with path.open("rb") as src:
        for block in iter(lambda: src.read(1024 * 1024), b""):
            h.update(block)
    if h.hexdigest() != digest:
        raise SetupFailure(f"SHA-256 mismatch for {path.name}: {h.hexdigest()}")


def prepare(assets: Path, fetch: bool) -> Path:
    # Import only for this mode. Avoid starting a BLAS worker pool per screen.
    os.environ.setdefault("OPENBLAS_NUM_THREADS", "1")
    import numpy  # noqa: F401
    from PIL import Image  # noqa: F401

    for tool in ("debugfs", "tar"):
        if not shutil.which(tool):
            raise SetupFailure(f"missing host dependency: {tool}")
    assets.mkdir(parents=True, exist_ok=True)
    for name, url, digest, *_ in RUNTIME:
        archive = assets / name
        if not archive.is_file():
            if not fetch:
                raise SetupFailure(f"missing {archive}; use --fetch to download pinned archives")
            print(f"[opencode] fetching {url}", flush=True)
            with tempfile.TemporaryDirectory(dir=assets) as tmp:
                part = Path(tmp) / name
                with urllib.request.urlopen(url, timeout=90) as response, part.open("wb") as out:
                    shutil.copyfileobj(response, out)
                verify(part, digest)
                part.replace(archive)
        else:
            verify(archive, digest)
    return assets


def debugfs(image: Path, command: str, *, write=False) -> str:
    # Fixed relative host names: debugfs has its own command parser. Keep both
    # user-supplied paths and host HOME outside that language.
    args = ["debugfs"] + (["-w"] if write else []) + ["-R", command, str(image)]
    result = subprocess.run(args, cwd=image.parent, capture_output=True, text=True, timeout=120)
    # debugfs often exits 0 even on command failure.
    errors = [line for line in result.stderr.splitlines() if not line.startswith("debugfs ")]
    if result.returncode or errors:
        raise Failure(f"debugfs {command}: {result.stderr.strip()}")
    return result.stdout


def install(image: Path, assets: Path) -> None:
    for directory in ("/lib", "/usr/bin", "/usr/lib"):
        debugfs(image, f"mkdir {directory}", write=True)
    for name, _, _, member, target, digest in RUNTIME:
        # APK contains concatenated gzip streams. GNU tar -O only streams the
        # selected member; archive paths and symlinks are never materialized.
        source = image.parent / "payload"
        with source.open("wb") as out:
            result = subprocess.run(["tar", "-xOzf", assets / name, member],
                                    stdout=out, stderr=subprocess.PIPE, timeout=120)
        if result.returncode:
            raise SetupFailure(f"cannot extract {member} from {name}: {result.stderr!r}")
        verify(source, digest)
        debugfs(image, f"write payload {target}", write=True)
        source.unlink()
        mode = "0755" if target.startswith(("/usr/bin/", "/lib/")) else "0644"
        debugfs(image, f"sif {target} mode 010{mode}", write=True)
        debugfs(image, f"dump {target} payload")
        verify(source, digest)
        source.unlink()
    debugfs(image, "symlink /lib/libc.musl-x86_64.so.1 ld-musl-x86_64.so.1", write=True)


def decode(path: Path) -> str:
    """Read ASCII cells directly from QEMU pixels, independent of serial output.

    Mean subtraction removes the background and unit length removes contrast.
    Take the absolute correlation to handle both selected and normal cells.
    Low-confidence glyphs (cursor, icons, partial redraws) cannot satisfy words.
    """
    import numpy as np
    from PIL import Image

    def normalize(rows):
        rows = rows.astype(np.float32)
        rows -= rows.mean(axis=1, keepdims=True)
        return rows / np.maximum(np.linalg.norm(rows, axis=1, keepdims=True), 1)

    font = Path(__file__).resolve().parents[1] / "assets/font8x18.bin"
    templates = normalize(np.fromfile(font, np.uint8).reshape((95, 144)))
    with Image.open(path) as shot:
        pixels = np.array(shot.convert("L"))
    h, w = pixels.shape[0] // 18, pixels.shape[1] // 8
    cells = pixels[:h * 18, :w * 8].reshape((h, 18, w, 8)).transpose((0, 2, 1, 3))
    cells = cells.reshape((-1, 144))
    active = np.ptp(cells, axis=1) > 5
    result = np.full(h * w, 32, dtype=np.uint8)
    scores = abs(normalize(cells[active]) @ templates.T)
    result[active] = np.where(scores.max(axis=1) > 0.94, scores.argmax(axis=1) + 32, 32)
    return "\n".join(row.tobytes().decode("ascii").strip() for row in result.reshape((h, w)))


def check_serial(text: str) -> None:
    error = re.search(r"PANIC|panicked at|\[EXC #\d+|DOUBLE FREE|PAGE FAULT|SIGSEGV|Segmentation fault", text)
    if error:
        raise Failure(f"guest fault: {error[0]}")


def interact(h, output: Path, marker: str, session: str | None) -> str:
    kb, guest = h.kb, h.guest
    phase = "resume" if session else "first"
    start = len(guest.serial())

    def shell():
        return re.search(r"(?m)^pagh:/>", guest.serial()[start:]) is not None

    def see(name, *required, timeout=30):
        path = output / f"{name}.png"
        end = time.monotonic() + timeout
        while True:
            check_serial(guest.serial())
            kb.screenshot(path)
            text = decode(path)
            if all(re.search(regex, text) for regex in required):
                h.check(f"framebuffer: {name}", True, path.name)
                return text
            if time.monotonic() >= end or not guest.alive() or (shell() and "exit" not in name):
                raise Failure(f"{name}: expected {required}, last frame: {path}\n{text.strip()[:650]}")
            time.sleep(0.45)

    kb.text("opencode -c" if session else "opencode")
    kb.key("ret")
    if session:
        see("restored", marker, "ctrl\\+p commands", "New session", timeout=h.timeout)
    else:
        see("home", "Ask anything", "ctrl\\+p commands", r"2\.6\.6", timeout=h.timeout)
        kb.key("ctrl-p")
        see("commands", "Search commands", "Switch model")
        kb.key("esc")
        see("back", "Ask anything", "ctrl\\+p commands")
        kb.text(marker)
        see("input", marker, r"2\.6\.6")
        kb.key("ret")
        see("submitted", marker, "New session", "ctrl\\+p commands", timeout=h.timeout)
    # Ctrl+D goes through the application's own exit binding. Wait for the
    # foreground group to release the terminal before typing into the shell.
    kb.key("ctrl-d")
    deadline = time.monotonic() + 35
    while not shell():
        check_serial(guest.serial())
        if time.monotonic() >= deadline or not guest.alive():
            kb.screenshot(output / f"{phase}-exit-failed.png")
            raise Failure(f"{phase}: shell did not return after Ctrl+D")
        time.sleep(0.2)
    kb.text("pwd")
    kb.key("ret")
    text = see(f"{phase}-exit", r"opencode -s ses_[a-zA-Z0-9]+", r"pagh:/> pwd\n/\npagh:/>")
    actual = re.search(r"opencode -s (ses_[a-zA-Z0-9]+)", text)[1]
    if session and actual != session:
        raise Failure(f"resumed {actual}, expected {session}")
    serial = guest.serial()[start:]
    if "from '/mnt/usr/bin/opencode'" not in serial or "Starting background server" not in serial:
        raise Failure(f"{phase}: missing CLI exec or background server marker")
    return actual


def check_database(image: Path, marker: str, session: str) -> None:
    """Inspect a separate read-only copy after QEMU has closed the image.

    The background server can leave committed transactions in the WAL. SQLite
    rebuilds its transient index in this temporary directory, never on ext2.
    """
    directory = "/home/user/.local/share/opencode"
    with tempfile.TemporaryDirectory(dir=image.parent) as tmp:
        files = debugfs(image, f"ls -p {directory}")
        db = Path(tmp) / "opencode.db"
        for name in ("opencode.db", "opencode.db-wal"):
            if name.endswith("-wal") and f"/{name}/" not in files:
                continue
            debugfs(image, f"dump {directory}/{name} {db.parent.name}/{name}")
        try:
            with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
                if conn.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                    raise Failure("SQLite integrity_check failed")
                rows = conn.execute("""SELECT m.data FROM session_message m
                    JOIN session_v2 s ON s.id=m.session_id
                    WHERE s.id=? AND s.version='2.6.6' AND m.type='user'""", (session,))
                messages = [json.loads(row[0])["text"] for row in rows]
                if messages != [marker]:
                    raise Failure(f"{session}: missing or duplicated test message")
        except (sqlite3.Error, ValueError, KeyError) as exc:
            raise Failure(f"cannot validate OpenCode SQLite: {exc}") from exc
