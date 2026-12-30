#!/usr/bin/env bash
# Opt-in staging only: does not alter disk.img, boot or the kernel shell.
set -Eeuo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
bash "$ROOT/tools/build-rust-app.sh" "$ROOT/rust-apps/pagh-coreutils"
OUT="$ROOT/rust-apps/out/coreutils"
mkdir -p "$OUT"
install -m 0755 "$ROOT/rust-apps/out/pagh-coreutils" "$OUT/pagh-coreutils"
for name in ls cat echo mkdir touch rm cp mv; do
    # Do not overwrite an unexpected file left by a developer.
    if [[ -L "$OUT/$name" && "$(readlink "$OUT/$name")" == pagh-coreutils ]]; then
        continue
    fi
    ln -s pagh-coreutils "$OUT/$name"
done
echo "Copy $OUT (preserving symlinks) into /mnt/usr/bin; add it to PATH."
