#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
export LC_ALL=C
if [[ $# != 4 ]]; then
    echo 'Usage: build/arm64.sh <console|task|recorder|realtime-relay> <cross-gcc> <sysroot> <output-directory>' >&2
    exit 2
fi
product=$1
compiler=$(realpath -e -- "$2")
sysroot=$(realpath -e -- "$3")
output=$(realpath -m -- "$4")
source "$(dirname -- "$0")/application.sh"
select_application "$product"
cd -- "$app_root"
if [[ -n $(git status --porcelain) ]]; then
    echo 'ARM64 board application builds require a clean Onboard checkout' >&2
    exit 1
fi
source_commit=$(git rev-parse HEAD)
source_tree=$(git rev-parse 'HEAD^{tree}')
stage=$(mktemp -d)
stage=$(realpath -e -- "$stage")
trap 'rm -rf -- "$stage"' EXIT

unset GCC_EXEC_PREFIX COMPILER_PATH LIBRARY_PATH
link_args=(--sysroot="$sysroot" -B"$sysroot/usr/lib64/" -L"$sysroot/usr/lib64")
mkdir -- "$stage/link-inputs"
ln -s -- "$compiler" "$stage/link-inputs/gcc"
ln -s -- "$sysroot" "$stage/link-inputs/sysroot"
for program in collect2 ld; do
    path=$("$compiler" "${link_args[@]}" "-print-prog-name=$program")
    ln -s -- "$(realpath -e -- "$path")" "$stage/link-inputs/$program"
done
for file in crtbeginS.o crtendS.o libgcc.a libgcc_s.so; do
    path=$("$compiler" "${link_args[@]}" "-print-file-name=$file")
    ln -s -- "$(realpath -e -- "$path")" "$stage/link-inputs/$file"
done
(cd "$stage/link-inputs" && sha256sum --check --strict "$app_root/inputs/arm64-link-inputs.sha256")

export RUSTC RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER=
RUSTC=$(rustup which --toolchain "$app_toolchain" rustc)
"$RUSTC" -vV
"$compiler" --version
CARGO_ARCHIVES_FETCH=0 prepare_application "$stage"
flags=("${app_remap[@]}")
for arg in "${link_args[@]}"; do flags+=("-Clink-arg=$arg"); done
flags+=("-Clink-arg=-Xlinker" "-Clink-arg=-Map=$stage/link.map")
export CARGO_ENCODED_RUSTFLAGS CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$compiler"
export CC_aarch64_unknown_linux_gnu="$compiler"
export CFLAGS_aarch64_unknown_linux_gnu="--sysroot=$sysroot"
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; printf '%s' "${flags[*]}")
export CARGO_TARGET_DIR="$stage/target"
application_cargo --config "$stage/cargo.toml" build --locked --offline --release \
    --target aarch64-unknown-linux-gnu -p "$app_package"
application_cargo --config "$stage/cargo.toml" tree --locked --offline --prefix none \
    --target aarch64-unknown-linux-gnu -p "$app_package" > "$stage/dependencies.txt"
binary="$CARGO_TARGET_DIR/aarch64-unknown-linux-gnu/release/$app_package"
floor=$(python3 "$app_root/../build/board_artifacts.py" "$binary" "$stage/versions.txt" "$stage/dynamic.txt")

mkdir -- "$output"
install -m755 -- "$binary" "$output/$app_package"
cp -- "$stage/versions.txt" "$output/elf-versions.txt"
cp -- "$stage/dependencies.txt" "$output/dependencies.txt"
cp -- "$stage/dynamic.txt" "$output/elf-dynamic.txt"
sed -n '/^LOAD /p' "$stage/link.map" > "$output/link-inputs.txt"
(cd "$output" && sha256sum "$app_package" > SHA256SUMS)

python3 - "$app_root/realtime-wire/protocol-version" "$product" "$source_commit" "$source_tree" "$app_directory/Cargo.lock" \
    "$stage/provider.sha256" "$app_root/inputs/arm64-link-inputs.sha256" "$output" "$floor" <<'PY'
import hashlib
import json
import sys
import tomllib
from pathlib import Path

realtime_protocol, product, commit, tree, lock, providers, linker, output, glibc = sys.argv[1:]
lock, providers, linker, output = map(Path, (lock, providers, linker, output))
name = f"onboard-{product}"
dependencies = {
    line.split()[0] for line in (output / "dependencies.txt").read_text().splitlines() if line
}
sdk_inputs = {
    Path(path).name: digest for digest, path in
    (line.split("  ", 1) for line in providers.read_text().splitlines())
}
archive_names = tuple(
    f"{entry['name']}-{entry['version']}.crate"
    for entry in tomllib.loads(lock.read_text())["package"]
    if entry["name"] in dependencies and entry.get("source")
    and entry["name"].startswith("onboard-")
)
if set(archive_names) != sdk_inputs.keys():
    raise SystemExit("Locked board application SDK archives differ from the built dependency tree")


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


binary = sha256(output / name)
proof = output / "build-evidence.json"
write(proof, {
    "source_commit": commit,
    "source_tree": tree,
    "target": "aarch64-unknown-linux-gnu",
    "artifact": name,
    "artifact_sha256": binary,
    "cargo_lock_sha256": sha256(lock),
    "link_inputs_sha256": sha256(linker),
    "sdk_archives": sdk_inputs,
    "glibc": glibc,
})
contract = {
    "console": "task-api-v1", "task": "task-api-v1",
    "realtime-relay": Path(realtime_protocol).read_text(),
}
version, = (
    entry["version"] for entry in tomllib.loads(lock.read_text())["package"] if entry["name"] == name
)
write(output / "build-records.json", {"schema_version": 2, "records": [{
    "repository": "mimicverse/onboard",
    "source_commit": commit,
    "source_tree": tree,
    "version": version,
    "contract_version": version if product == "recorder" else contract[product],
    "sha256": binary,
    "platform": "linux-aarch64",
    "evidence_sha256": sha256(proof),
    "sdk_inputs": list(sdk_inputs.values()),
}]})
PY
