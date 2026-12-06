#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Materialize a Cargo directory source from the exact archived lock inputs."""

import json
import os
from pathlib import Path
import re
import shutil
import sys
import tomllib
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build.board_artifacts import extract_crate, release_sdk_dir, sha256_file
from build.cargo_manifest import REGISTRY

INPUTS = Path(__file__).resolve().with_name("inputs")
PROVIDERS = {
    "onboard-hardware-sdk": "hardware-interface",
    "onboard-robot-control-sdk": "robot-control",
    "onboard-task-api": "skill-execution",
    "onboard-skill-execution-sdk": "skill-execution",
}


def public_archive(name, file, checksum, destination):
    cache = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "registry/cache"
    for candidate in sorted(cache.glob(f"*/{file}")):
        if sha256_file(candidate) == checksum:
            return candidate
    if os.environ.get("CARGO_ARCHIVES_FETCH") != "1":
        raise SystemExit(f"Missing locked public Cargo archive {file} in {cache}")
    archive = destination / file
    with urlopen(f"https://static.crates.io/crates/{name}/{file}", timeout=45) as response, archive.open("xb") as target:
        shutil.copyfileobj(response, target)
    return archive


def prepare(lock, destination, supplied):
    vendor = destination / "registry"
    vendor.mkdir()
    origins = {}
    pins = []
    for entry in tomllib.loads(lock.read_text())["package"]:
        source = entry.get("source")
        if source is None:
            continue
        if source != REGISTRY:
            raise SystemExit(f"Unsupported Cargo source {source}")
        name, version, checksum = (entry[key] for key in ("name", "version", "checksum"))
        if not re.fullmatch(r"[\w.-]+", name) or not re.fullmatch(r"[\w.+-]+", version):
            raise SystemExit("Invalid Cargo package name or version")
        package = f"{name}-{version}"
        file = package + ".crate"
        provider = PROVIDERS.get(name)
        if provider:
            if provider != "hardware-interface" and provider not in origins:
                origins[provider] = tomllib.loads((INPUTS / f"{provider}.toml").read_text())["source_commit"]
            archive = supplied.with_name(file) if supplied and provider == "skill-execution" else release_sdk_dir() / file
        else:
            if name.startswith("onboard-"):
                raise SystemExit(f"Unexpected Onboard archive {name}")
            archive = public_archive(name, file, checksum, destination)
        commit = origins.get(provider)
        directory = extract_crate(archive, vendor, name, version, checksum, source_commit=commit)
        files = {str(path.relative_to(directory)): sha256_file(path)
                 for path in sorted(directory.rglob("*")) if path.is_file()}
        (directory / ".cargo-checksum.json").write_text(json.dumps({"files": files, "package": checksum}))
        if provider:
            print(f"Verified {name} {version} sha256={checksum}", flush=True)
            pins.append(f"{checksum}  {archive.resolve()}\n")
    (destination / "provider.sha256").write_text("".join(pins))
    (destination / "cargo.toml").write_text(
        '[source.crates-io]\nreplace-with = "archives"\n[source.archives]\n'
        f'directory = {json.dumps(str(vendor.resolve()))}\n'
    )


mode, *args = sys.argv[1:]
if mode == "prepare":
    lock, destination, *supplied = map(Path, args)
    try:
        prepare(lock, destination, supplied[0] if supplied else None)
    except (KeyError, OSError, ValueError) as error:
        raise SystemExit(str(error)) from error
else:
    raise SystemExit(f"Unknown archive operation {mode}")
