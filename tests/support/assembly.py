# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Build deterministic assembly fixtures for the CLI acceptance tests."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess


BOARD_FIXTURE = "board-fixture"
BOARD_ARCHIVE = "board-runtime.tar"
SDK_LAYERS = ("hardware-interface", "robot-control", "skill-execution")
ROBOT = "m3.2"
FIXTURE = b"""#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only
import json
from pathlib import Path
import sys

assert len(sys.argv) == 4 and sys.argv[1:3] == ["serve", "--config"]
assert Path(sys.argv[3]).is_absolute()
config = json.loads(Path(sys.argv[3]).read_bytes())
model = Path(config["model"])
print(json.dumps([config["endpoint"], model.read_text().strip()]))
"""


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def save(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")
    return path


def record_build(records, path, platform=None, **fields):
    digest = sha256(path)
    records[digest] = {
        "repository": "fixture/onboard",
        "source_commit": "1234567890123456789012345678901234567890",
        "version": "0.1.0-fixture",
        "contract_version": "fixture-v1",
        "platform": platform,
        "sha256": digest,
        "evidence_sha256": hashlib.sha256(b"Onboard file-level fixture").hexdigest(),
        "sdk_inputs": [],
        **fields,
    }
    return digest


def artifact(records, path, platform=None, *, executable=False, config_version=None,
             config_entry=None, **fields):
    record = {
        "id": path.name,
        "build": record_build(records, path, platform, **fields),
        "executable": executable,
        "config_version": config_version,
    }
    if config_entry is not None:
        record["config_entry"] = config_entry
    return record


def build_records(path):
    return {record["sha256"]: record for record in json.loads(path.read_bytes())["records"]}


def save_build_records(path, records):
    return save(path, {"schema_version": 2, "records": list(records.values())})


def add_installer_options(parser):
    parser.add_argument("--onboard", type=Path, required=True)
    parser.add_argument("--board-onboard", type=Path, required=True)
    parser.add_argument("--onboard-source", required=True)


def archive_installer(work, *, release=None):
    release = release or work / "release"
    manifest = json.loads((release / "release.json").read_bytes())
    archive = release / BOARD_ARCHIVE
    assert sha256(archive) == manifest["archive_sha256"]
    pin = next(item for item in manifest["release"]["board_runtime"]["artifacts"]
               if item["id"] == "onboard")
    path = work / "onboard-bootstrap"
    with path.open("xb") as output:
        subprocess.run(["tar", "-xOf", archive, pin.get("path", "onboard")], check=True, stdout=output)
    assert sha256(path) == pin["build"]["sha256"]
    path.chmod(0o700)
    return path


def run(binary, *args, error=None, timeout=60):
    completed = subprocess.run(
        [*binary, *map(str, args)], capture_output=True, text=True, timeout=timeout
    )
    if error is None:
        assert completed.returncode == 0, completed.stderr
    else:
        assert completed.returncode != 0 and error in completed.stderr, completed
    return completed.stdout


def setup(work, board_onboard, source_commit, *, fixture=FIXTURE):
    lock = {
        "schema_version": 7,
        "release_version": "0.1.0-fixture",
        "robot": ROBOT,
        "sdks": {},
    }
    records = {}
    for layer in SDK_LAYERS:
        folder = work / "sdks" / layer
        folder.mkdir(parents=True)
        components = []
        dependencies = []
        if layer == "skill-execution":
            task_api = folder / "onboard-task-api-0.1.0.crate"
            task_api.write_text("Task API SDK fixture\n")
            digest = record_build(
                records, task_api, repository="mimicverse/onboard-skill-execution",
                source_commit="c" * 40, version="0.1.0",
            )
            components.append({"asset": task_api.name, "build": digest})
            dependencies.append(digest)
        if layer == "hardware-interface":
            package = folder / "onboard-hardware-sdk-0.1.0.crate"
            source = {"cargo_package": "onboard-hardware-sdk", "repository": None, "source_commit": None}
        else:
            package = folder / (f"onboard-{layer}-sdk-0.1.0.crate" if components else f"{layer}-sdk-fixture.tar")
            source = {"repository": f"mimicverse/onboard-{layer}", "source_commit": "c" * 40}
        package.write_text(f"{layer} SDK fixture\n")
        digest = record_build(records, package, sdk_inputs=dependencies, version="0.1.0", **source)
        lock["sdks"][layer.replace("-", "_")] = [{"asset": package.name, "build": digest}, *components]
    inputs = work / "inputs"
    inputs.mkdir()
    executable = inputs / BOARD_FIXTURE
    executable.write_bytes(fixture)
    artifacts = [artifact(records, executable, executable=True, config_version="fixture-v1",
                          config_entry="native")]
    for variant in ("a", "b"):
        model = inputs / f"model-{variant}"
        model.write_text(f"model {variant}\n")
        artifacts.append(artifact(records, model))
    tool = inputs / "onboard"
    shutil.copyfile(board_onboard, tool)
    artifacts.append(artifact(
        records, tool, "linux-aarch64", executable=True, repository="mimicverse/onboard",
        source_commit=source_commit, version="0.1.0", contract_version="onboard-release-v8",
    ))
    lock["board_runtime"] = {"artifacts": artifacts}
    save(work / "locked-inputs.json", lock)
    save_build_records(work / "build-records.json", records)

    for variant, port in (("a", 8021), ("b", 8022)):
        profile = {"schema_version": 7, "inputs": [{
            "artifact": BOARD_FIXTURE,
            "version": "fixture-v1",
            "config": {
                "settings": {"endpoint": f"http://127.0.0.1:{port}"},
                "assets": [{"field": ["model"], "artifact": f"model-{variant}"}],
            },
        }]}
        save(work / f"profile-{variant}.json", profile)
    return lock


def assemble(onboard, work, output, lock=None, records=None, approved=None, error=None):
    records = records or work / "build-records.json"
    lock = lock or work / "locked-inputs.json"
    return run(
        onboard, "assemble", "--lock", lock,
        "--inputs", work / "inputs",
        "--sdk-inputs", work / "sdks",
        "--build-records", records, "--build-records-sha256", approved or sha256(records),
        "--output", output, error=error,
    )


def install_args(work, destination, *, profile=None, archive=None, release=None):
    release = release or work / "release"
    return (
        "install", "--manifest", release / "release.json",
        "--archive", archive or release / BOARD_ARCHIVE, "--profile",
        profile or work / "profile-a.json", "--destination", destination,
    )
