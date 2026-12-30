#!/usr/bin/env python3
"""Run userspace ppkg as separate processes against the signed mini-repository.

Pass --binary compiled with the explicit `test-repo` feature. Production
rejection of the test signing key can be checked with --production-binary.
No kernel package implementation is invoked by this test.
"""
from __future__ import annotations
import argparse
import functools
import http.server
import pathlib
import os
import shutil
import subprocess
import tempfile
import threading

ROOT = pathlib.Path(__file__).resolve().parents[1]


def check(binary: pathlib.Path, production: pathlib.Path | None = None) -> None:
    with tempfile.TemporaryDirectory(prefix="ppkg-e2e-") as temporary:
        scratch = pathlib.Path(temporary)
        mirror = scratch / "mirror"
        shutil.copytree(ROOT / "tools/mini_repo", mirror)

        class Handler(http.server.SimpleHTTPRequestHandler):
            def log_message(self, *_):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=str(mirror)))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        host = f"http://127.0.0.1:{server.server_port}"

        def command(root, *args, ok=True, executable=binary):
            result = subprocess.run([str(executable), "--root", str(root), *args], text=True, capture_output=True, timeout=120)
            if (result.returncode == 0) != ok:
                raise AssertionError(f"{args}: exit={result.returncode}\n{result.stdout}\n{result.stderr}")
            return result.stdout + result.stderr

        def configured(suite):
            root = scratch / suite
            root.mkdir()
            command(root, "--suite", suite, "setmirror", host, "/")
            return root

        try:
            root = configured("stable")
            assert "packages available" in command(root, "update")
            assert "hello-pagh" in command(root, "list")
            assert "Package: hello-pagh" in command(root, "show", "hello-pagh")
            command(root, "install", "hello-pagh", "links-pagh")
            assert (root / "usr/bin/hello-pagh").read_bytes().startswith(b"\x7fELF")
            links = root / "usr/share/links-pagh"
            assert os.readlink(links / "rel") == "real"
            assert os.readlink(links / "abs") == "/usr/share/links-pagh/real"
            assert (links / "hard").stat().st_ino == (links / "real").stat().st_ino
            assert (links / "real").stat().st_nlink == 2
            # Every command above was a new process: configuration, signed index
            # and the installed set must survive process exit.
            before = (root / "usr/bin/hello-pagh").stat().st_ino
            command(root, "install", "hello-pagh")
            assert (root / "usr/bin/hello-pagh").stat().st_ino == before
            print("PASS: separate update/list/show/install processes, persistent installed state", flush=True)

            snapshot = root / "var/lib/ppkg/repository-v1.bin"
            saved = snapshot.read_bytes()
            snapshot.write_bytes(saved[:-1] + bytes([saved[-1] ^ 1]))
            assert "HashMismatch" in command(root, "show", "hello-pagh", ok=False)
            snapshot.write_bytes(saved)
            assert "Package: hello-pagh" in command(root, "show", "hello-pagh")
            print("PASS: a new process rechecks the persisted signed index", flush=True)

            for suite in ("unsigned", "untrusted", "tampered-index"):
                rejected = configured(suite)
                output = command(rejected, "update", ok=False)
                assert ("Status(404)" if suite == "unsigned" else "verify FAIL") in output
                command(rejected, "list", ok=False)
                assert not (rejected / "usr/bin/hello-pagh").exists()
                print(f"PASS: {suite} rejected without publishing an index", flush=True)
            rejected = configured("tampered-deb")
            command(rejected, "update")
            assert "HashMismatch" in command(rejected, "install", "hello-pagh", ok=False)
            assert not (rejected / "usr/bin/hello-pagh").exists()
            print("PASS: tampered deb rejected before unpacking", flush=True)

            # An existing verified snapshot must not survive a failed refresh.
            index = mirror / "dists/stable/main/binary-amd64/Packages.gz"
            original = index.read_bytes()
            index.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
            command(root, "update", ok=False)
            command(root, "show", "hello-pagh", ok=False)
            print("PASS: failed refresh invalidates a previous index", flush=True)
            index.write_bytes(original)

            for mode in ("ansi", "cr", "plain"):
                progress_root = scratch / f"progress-{mode}"
                progress_root.mkdir()
                command(progress_root, "setmirror", host, "/")
                command(progress_root, "update")
                output = command(progress_root, "install", f"--progress={mode}", "hello-pagh")
                assert "ppkg: installed hello-pagh" in output
                if mode == "ansi":
                    assert "\x1b[?25l" in output and "\x1b[?25h" in output
                elif mode == "plain":
                    assert "\x1b" not in output and "ppkg: unpacking hello-pagh" in output
            print("PASS: explicit ANSI, CR and plain progress complete successfully", flush=True)

            if production:
                prodroot = scratch / "production"
                prodroot.mkdir()
                command(prodroot, "setmirror", host, "/", executable=production)
                command(prodroot, "update", ok=False, executable=production)
                print("PASS: production binary refuses the test-only signing key", flush=True)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--production-binary", type=pathlib.Path)
    options = parser.parse_args()
    check(options.binary.resolve(), options.production_binary.resolve() if options.production_binary else None)
