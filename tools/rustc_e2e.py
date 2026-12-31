"""Build a private offline Rust development disk for e2e.py rustc."""
from pathlib import Path
import hashlib
import os
import re
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parents[1]
HOST = 'x86_64-unknown-linux-gnu'


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def check_output(serial: str, marker: str, kernel: bool) -> bool:
    """Accept only complete output lines in order, never shell input echoes."""
    expected = [f'RUSTPROBE hello {marker}']
    if kernel:
        expected.extend(['RUSTPROBE cargo', 'RUSTPROBE kernel'])
    expected.append('RUSTPROBE PASS')
    return ([line for line in serial.splitlines() if line.startswith('RUSTPROBE ')] == expected
            and re.search(r'(?m)^rustc \d+\.\d+', serial) is not None
            and re.search(r'(?m)^cargo \d+\.\d+', serial) is not None)


def kernel_inputs(sysroot, scratch, add, text):
    import tomllib

    for name in ['Cargo.toml', 'Cargo.lock', '.cargo/config.toml', 'linker.ld',
                 'x86_64-unknown-none.json', 'assets/font8x18.bin',
                 'rust-apps/pagh-terminal/assets/font8x18.bin',
                 'rust-apps/pagh-terminal/assets/font_wide8x18.bin',
                 'rust-apps/pagh-terminal/src/font_index.rs',
                 'rust-apps/pagh-terminal/src/unicode_tables.rs']:
        add(ROOT / name, '/pagh/' + name)
    for path in (ROOT / 'src').rglob('*.rs'):
        add(path, '/pagh/' + str(path.relative_to(ROOT)))
    library = sysroot / 'lib/rustlib/src/rust/library'
    for path in library.rglob('*'):
        if path.is_file():
            add(path, '/usr/' + str(path.relative_to(sysroot)))
    # Only the locked public crates.io entries; never copy Cargo credentials,
    # global config, git checkouts or the host's target directory.
    registry = Path(os.environ.get('CARGO_HOME', Path.home() / '.cargo')) / 'registry'
    index = Path('index/index.crates.io-1949cf8c6b5b557f')
    cache = Path('cache') / index.name

    def entry(path):
        add(registry / path, '/cargo/registry/' + str(path))

    entry(index / 'config.json')
    tree = output('cargo', 'tree', '--locked', '--offline', '--prefix', 'none',
                  '--edges', 'normal,build', '--format', '{p}')
    active = {tuple(line.split()[:2]) for line in tree.splitlines()}
    packages = {}
    for lock in [ROOT / 'Cargo.lock', library / 'Cargo.lock']:
        for pkg in tomllib.loads(lock.read_text())['package']:
            packages[pkg['name'], pkg['version']] = pkg
    for pkg in packages.values():
        if 'source' not in pkg:
            continue
        name = pkg['name']
        prefix = (str(len(name)) if len(name) < 3 else '3/' + name[0] if len(name) == 3
                  else name[:2] + '/' + name[2:4])
        entry(index / '.cache' / prefix / name)
        directory = f"{name}-{pkg['version']}"
        archive = cache / (directory + '.crate')
        if not (registry / archive).is_file():
            continue  # Cargo.lock also lists optional and foreign-target crates.
        entry(archive)
        if (name, 'v' + pkg['version']) not in active:
            continue
        if hashlib.sha256((registry / archive).read_bytes()).hexdigest() != pkg['checksum']:
            raise ValueError(f'Cargo.lock checksum mismatch: {directory}')
        # Populate only from the checked archive. Unpacking thousands of files
        # via individual journal transactions dominates cold guest startup.
        with tarfile.open(registry / archive) as package:
            package.extractall(scratch, filter='data')
        dest = f'/cargo/registry/src/{index.name}/{directory}/'
        for path in (scratch / directory).rglob('*'):
            if path.is_file() and not path.is_symlink():
                add(path, dest + str(path.relative_to(scratch / directory)))
        text(dest + '.cargo-ok', '{"v":1}')
    text('/cargo/config.toml', '''target-applies-to-host = false
[host]
rustflags = ["-Clinker=/mnt/usr/bin/rust-ld", "-Clinker-flavor=ld.lld"]
''')


def install(image: Path, marker: str, kernel: bool):
    sysroot = Path(output('rustc', '--print', 'sysroot'))
    rustlib = sysroot / 'lib/rustlib' / HOST
    commands = []
    dirs = {'/', '/usr', '/usr/bin'}
    files = {}

    def mkdir(path):
        if path not in dirs:
            mkdir(str(Path(path).parent))
            commands.append(f'mkdir "{path}"')
            dirs.add(path)

    def add(src, dest):
        src = Path(src).resolve(strict=True)
        if dest in files:
            if files[dest] != src:
                raise ValueError(f'conflicting libraries: {dest}')
            return
        if any(c in str(src) + dest for c in '\r\n"\\'):
            raise ValueError(f'unsupported debugfs path: {src}')
        mkdir(str(Path(dest).parent))
        commands.append(f'write "{src}" "{dest}"')
        files[dest] = src

    def text(dest, contents):
        path = image.parent / f'input-{len(files)}'
        path.write_text(contents)
        add(path, dest)

    wrapper = image.parent / 'rust-ld'
    subprocess.run(['gcc', '-O2', ROOT / 'tools/rust_ld.c', '-o', wrapper], check=True)
    for binary in [sysroot / 'bin/rustc', sysroot / 'bin/cargo', wrapper,
                   rustlib / 'bin/rust-lld', Path('/bin/bash')]:
        add(binary, '/usr/bin/' + binary.name)
        for lib in re.findall(r'\s(/\S+) \(0x', output('ldd', binary)):
            add(lib, '/usr/lib/' + Path(lib).name)
    for lib in (rustlib / 'lib').glob('*'):
        if lib.is_file():
            add(lib, f'/usr/lib/rustlib/{HOST}/lib/{lib.name}')
    for name in ['Scrt1.o', 'libutil.a', 'libdl.a', 'librt.a', 'libpthread.a']:
        add(output('gcc', '-print-file-name=' + name), '/usr/lib/' + name)
    for name in ['libc.so.6', 'libm.so.6', 'libgcc_s.so.1']:
        commands.append(f'symlink /usr/lib/{name.rsplit(".", 1)[0]} {name}')
    mkdir('/lib64')
    add(files['/usr/lib/ld-linux-x86-64.so.2'], '/lib64/ld-linux-x86-64.so.2')
    text('/hello.rs', f'fn main() {{ println!("RUSTPROBE hello {marker}"); }}\n')
    script = '''set -e
trap 'echo RUSTPROBE FAIL $LINENO' ERR
cd /mnt
rustc -Vv
cargo -V
rustc hello.rs -o hello -Clinker=/mnt/usr/bin/rust-ld -Clinker-flavor=ld.lld
./hello
'''
    if kernel:
        kernel_inputs(sysroot, image.parent / 'sources', add, text)
        script += '''cd /mnt/pagh
export CARGO_HOME=/mnt/cargo CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true CARGO_PROFILE_RELEASE_DEBUG=0
echo RUSTPROBE cargo
cargo -Zhost-config -Ztarget-applies-to-host build --offline --locked -j1 --release -v
cd target/x86_64-unknown-none/release
rust-lld -flavor gnu -T /mnt/pagh/linker.ld -nostdlib -static --whole-archive libpagh.a --no-whole-archive -o pagh.elf
echo RUSTPROBE kernel
'''
    text('/build.sh', script + 'echo RUSTPROBE PASS\n')
    result = subprocess.run(['debugfs', '-w', '-f', '-', image], text=True,
                            input='\n'.join(commands) + '\n', capture_output=True, check=True)
    errors = [s for s in result.stderr.splitlines() if not s.startswith('debugfs ')]
    if errors:
        raise ValueError('\n'.join(errors[:8]))
