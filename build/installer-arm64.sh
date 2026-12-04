#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
if [[ $# != 2 ]]; then
    echo 'Usage: build/installer-arm64.sh <cross-linker> <output-directory>' >&2
    exit 2
fi
linker=$(realpath -e -- "$(command -v -- "$1")")
output=$(realpath -m -- "$2")
source_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd -- "$source_root"

stage=$(mktemp -d -- "$(dirname -- "$output")/.onboard-installer.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
target="$stage/target"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$linker"
CARGO_ARCHIVES_FETCH=0 python3 build/archives.py prepare Cargo.lock "$stage"
export CARGO_ENCODED_RUSTFLAGS
CARGO_ENCODED_RUSTFLAGS=$(python3 - "$stage" <<'PY'
import os
import shlex
import sys

encoded = os.environ.get("CARGO_ENCODED_RUSTFLAGS")
flags = encoded.split("\x1f") if encoded else shlex.split(os.environ.get("RUSTFLAGS", ""))
flags.append(f"--remap-path-prefix={sys.argv[1]}=/build/installer")
print("\x1f".join(flags))
PY
)
cargo --config "$stage/cargo.toml" build --release --locked --offline \
    --target aarch64-unknown-linux-gnu --target-dir "$target"

binary="$target/aarch64-unknown-linux-gnu/release/onboard"
publication="$stage/publication"
mkdir -- "$publication"
python3 build/board_artifacts.py "$binary" \
    "$publication/elf-versions.txt" "$publication/elf-dynamic.txt"
install -m755 -- "$binary" "$publication/onboard"
(cd -- "$publication" && sha256sum onboard > SHA256SUMS)

mv -nT -- "$publication" "$output"
if [[ -d "$publication" ]]; then
    echo "ARM64 installer output already exists: $output" >&2
    exit 1
fi
