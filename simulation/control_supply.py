# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Validate the published Linux simulation Control receipt."""

from hashlib import sha256
from pathlib import PurePosixPath
import re

from build.locked_json import json_object


CONTROL_REPOSITORY = "mimicverse/onboard-robot-control"
CONTROL_EXECUTABLE = "onboard-simulation-control"
CONTROL_TARGET = "x86_64-unknown-linux-gnu"
REQUIREMENTS = "simulation/mujoco/requirements-linux-x86_64-cp312.txt"
RUNTIME_FILES = {REQUIREMENTS, "simulation/mujoco/plant.py", "simulation/mujoco/world.py",
                 "simulation/mujoco/gimbal.py", "simulation/mujoco/scene_assets.py"}


def hex_digest(value, size):
    return isinstance(value, str) and re.fullmatch(rf"[0-9a-f]{{{size}}}", value) is not None


def read_control_build(data, selected):
    if sha256(data).hexdigest() != selected.get("source_build_record_sha256"):
        raise ValueError("Simulation Control build record SHA-256 differs")
    build = json_object(data)
    if (selected.get("repository") != CONTROL_REPOSITORY
            or build.get("repository") != CONTROL_REPOSITORY
            or build.get("role") != CONTROL_EXECUTABLE or build.get("target") != CONTROL_TARGET
            or not isinstance(build.get("version"), str) or not build["version"].strip()
            or build.get("artifact_sha256") != selected.get("sha256")
            or not hex_digest(selected.get("sha256"), 64)
            or any(not hex_digest(build.get(key), 40) or build[key] != selected.get(key)
                   for key in ("source_commit", "source_tree"))):
        raise ValueError("Simulation Control does not match the selected supplier build identity")
    archives = build.get("archives")
    if (not isinstance(archives, dict) or "onboard-robot-control-sdk" not in archives
            or any(not isinstance(pin, dict) or not hex_digest(pin.get("source_commit"), 40)
                   or not hex_digest(pin.get("sha256"), 64) for pin in archives.values())):
        raise ValueError("Invalid simulation Control SDK archive inventory")
    python = build.get("python")
    if (not isinstance(python, dict) or "base_prefix" in python
            or not isinstance(python.get("version"), str) or not python["version"].startswith("3.12.")):
        raise ValueError("Simulation Control requires a relocatable CPython 3.12 build record")
    files = build.get("runtime_files")
    if not isinstance(files, dict) or not RUNTIME_FILES <= files.keys():
        raise ValueError("Simulation Control build record lacks required runtime files")
    for name, pin in files.items():
        path = PurePosixPath(name)
        if (path.is_absolute() or path.parts[:2] != ("simulation", "mujoco") or len(path.parts) < 3
                or ".." in path.parts or "\\" in name or path.as_posix() != name or not hex_digest(pin, 64)):
            raise ValueError(f"Invalid simulation Control runtime file: {name}")
    return build
