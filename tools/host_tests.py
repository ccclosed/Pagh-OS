#!/usr/bin/env python3
"""Run shared logic and userspace package tests on the actual host triple."""
import pathlib
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]


def host_triple():
    return next(line.split(': ', 1)[1] for line in subprocess.check_output(
        ['rustc', '-vV'], text=True).splitlines() if line.startswith('host: '))


def test_shared_crates_and_userspace(host):
    config = ['--locked', '--target', host, '--config',
              'unstable.build-std=["std","panic_abort"]']
    for crate in ('crates/pagh-png', 'crates/pagh-http', 'crates/pagh-pkg-core', 'rust-apps/ppkg'):
        subprocess.run(['cargo', 'fmt', '--all', '--', '--check'],
                       cwd=ROOT / crate, check=True)
        subprocess.run(['cargo', 'test', *config], cwd=ROOT / crate, check=True)
    crate = ROOT / 'rust-apps/ppkg'
    with tempfile.TemporaryDirectory(prefix='ppkg-host-binaries-') as name:
        temporary = pathlib.Path(name)
        for variant, features in (('production', []), ('test', ['--features', 'test-repo'])):
            # Copy each result before the next Cargo build reuses the ppkg path.
            subprocess.run(['cargo', 'build', *config, *features], cwd=crate, check=True)
            shutil.copy2(crate / 'target' / host / 'debug/ppkg', temporary / variant)
        subprocess.run([sys.executable, str(ROOT / 'tools/test_ppkg_userspace.py'),
                        '--binary', str(temporary / 'test'),
                        '--production-binary', str(temporary / 'production')], check=True)


def main():
    for test in ('test_ppkg_harness.py', 'test_rustc_harness.py'):
        subprocess.run([sys.executable, str(ROOT / 'tests' / test)], check=True)
    host = host_triple()
    subprocess.run(['cargo', 'test', '--locked', '--target', host],
                   cwd=ROOT / 'host-tests', check=True)
    test_shared_crates_and_userspace(host)


if __name__ == '__main__':
    main()
