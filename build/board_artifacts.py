# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Checks shared by the Board Runtime artifact builders."""

import argparse
import hashlib
from io import BytesIO
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib


MAX_GLIBC = (2, 34)


def release_sdk_dir():
    location = os.environ.get("ONBOARD_SDK_DIR")
    if not location or not Path(location).is_absolute():
        raise ValueError("Set ONBOARD_SDK_DIR to the absolute path of the release SDK directory")
    return Path(location)


def sha256_file(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def extract_crate(source, destination, name, version, checksum, *, source_commit=None):
    data = source.read_bytes()
    if hashlib.sha256(data).hexdigest() != checksum:
        raise ValueError(f"SHA-256 differs for {source}")

    stem = f"{name}-{version}"
    with tarfile.open(fileobj=BytesIO(data), mode="r:gz") as archive:
        members = archive.getmembers()
        if any(not (item.isdir() or item.isfile()) or Path(item.name).parts[:1] != (stem,)
               or ".." in Path(item.name).parts for item in members):
            raise ValueError(f"Unexpected archive member in {source}")
        archive.extractall(destination, members=members, filter="data")

    package = destination / stem
    identity = tomllib.loads((package / "Cargo.toml").read_text())["package"]
    if (identity["name"], identity["version"]) != (name, version):
        raise ValueError(f"Cargo package identity differs for {source}")
    if source_commit is not None:
        git = json.loads((package / ".cargo_vcs_info.json").read_bytes())["git"]
        if git != {"sha1": source_commit}:
            raise ValueError(f"Cargo source identity differs for {source}")
    return package


def check_board_abi(binary, versions=None, dynamic=None):
    env = dict(os.environ, LC_ALL="C")
    details = subprocess.check_output(["readelf", "--wide", "--version-info", binary],
                                      text=True, env=env)
    if versions is not None:
        versions.write_text(details)
    required_versions = []
    for name in re.findall(r"Name: GLIBC_(\S+)", details):
        if not re.fullmatch(r"\d+(?:\.\d+)+", name):
            raise ValueError(f"{binary.name} requires unsupported GLIBC_{name}")
        required_versions.append(tuple(map(int, name.split("."))))
    if not required_versions:
        raise ValueError(f"{binary.name} has no GLIBC version requirements")
    glibc = max(required_versions)
    required = ".".join(map(str, glibc))
    if glibc > MAX_GLIBC:
        raise ValueError(f"{binary.name} requires GLIBC_{required}")
    tags = subprocess.check_output(["readelf", "--wide", "--dynamic", binary], text=True, env=env)
    if dynamic is not None:
        dynamic.write_text(tags)
    if re.search(r"\((?:RELR|RELRSZ|RELRENT)\)", tags):
        raise ValueError(f"{binary.name} requires unsupported DT_RELR relocations")
    return required


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Check the GLIBC requirements of a Board Runtime ELF.")
    parser.add_argument("binary", type=Path)
    parser.add_argument("versions", type=Path)
    parser.add_argument("dynamic", type=Path, nargs="?")
    args = parser.parse_args()
    try:
        print(check_board_abi(args.binary, args.versions, args.dynamic))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")
