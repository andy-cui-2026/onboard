# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Export the Linux simulation release from an approved Profile and build inputs."""

import argparse
from gzip import GzipFile
from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import re
from runpy import run_path
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build.cargo_manifest import checkout_identity
from build.locked_json import json_object
from build.motion_profile import direct_motion_actions
from simulation.control_supply import CONTROL_EXECUTABLE, REQUIREMENTS, hex_digest, read_control_build
from simulation.launch import (
    CHECKOUT, desktop_browser, is_linux_x86_64_elf, realtime_settings, resolve_profile_paths,
    simulation_identities, stage_payload,
)


ARCHIVE_ROOT = "onboard-simulation"
RUNTIME_ASSETS = ("LICENSE", "apps/docs/realtime-voice.md", "docs/simulation.md",
                  "simulation/launch.py")
BINARIES = {
    "control": CONTROL_EXECUTABLE,
    "console": "onboard-console",
    "skill": "onboard-skill-execution-runtime",
    "realtime_relay": "onboard-realtime-relay",
}


def read_locked(path, expected):
    raw = path.read_bytes()
    if sha256(raw).hexdigest() != expected:
        raise ValueError(f"Simulation release digest differs: {path}")
    return raw


def stage_file(root, member, content):
    path = root / member
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("xb") as file:
        file.write(content)
    return path


def stage_code(root):
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", *RUNTIME_ASSETS], cwd=CHECKOUT)
    for member in tracked.decode().split("\0")[:-1]:
        stage_file(root, member, (CHECKOUT / member).read_bytes())


def validate_desktop_browser(profile):
    browser = desktop_browser(profile)
    if browser is None:
        return
    profiles = []
    for argument in browser[1:]:
        if argument == "--":
            raise ValueError("Simulation release browser options must precede the launcher URL")
        if not argument.startswith("-"):
            continue
        flag, _, value = argument.lstrip("-").partition("=")
        if (flag in {"headless", "no-startup-window", "silent-launch", "start-minimized"}
                or flag in {"ozone-platform", "ozone-platform-hint"} and value == "headless"):
            raise ValueError("Simulation release browser must open a visible window")
        if flag == "user-data-dir":
            profiles.append(argument)
    if profiles != ["--user-data-dir={profile}"]:
        raise ValueError("Simulation release browser must use the private launcher profile")


def stage_wheels(root, wheelhouse):
    if (sys.platform != "linux" or os.uname().machine != "x86_64"
            or sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12)):
        raise ValueError("Simulation release export requires Linux x86-64 CPython 3.12")
    subprocess.run([
        sys.executable, "-m", "pip", "--isolated", "--disable-pip-version-check", "download",
        "--no-index", "--no-cache-dir", "--find-links", wheelhouse.resolve(strict=True),
        "--only-binary=:all:", "--require-hashes", "-r", root / REQUIREMENTS,
        "--dest", root / "wheelhouse",
    ], check=True, stdout=sys.stderr, env=os.environ | {"PIP_CONFIG_FILE": os.devnull})


def stage_binaries(root, profile, expected):
    active = BINARIES.copy()
    if profile.get("realtime") is None:
        del active["realtime_relay"]
    if not isinstance(expected, dict) or expected.keys() != active.keys():
        raise ValueError("Simulation materials must identify exactly the configured Linux executables")
    executables = profile["executables"]
    artifacts = {}
    for key, name in active.items():
        record = expected[key]
        fields = {"repository", "source_commit", "source_tree", "sha256"}
        if key == "control":
            fields.add("source_build_record_sha256")
        if (not isinstance(record, dict) or record.keys() != fields
                or not isinstance(record["repository"], str) or not record["repository"].strip()
                or not hex_digest(record["source_commit"], 40) or not hex_digest(record["source_tree"], 40)
                or not hex_digest(record["sha256"], 64)):
            raise ValueError(f"Invalid simulation build identity: {key}")
        data = read_locked(Path(executables[key]), record["sha256"])
        if not is_linux_x86_64_elf(data):
            raise ValueError(f"Simulation release executable must be a Linux x86-64 ELF: {key}")
        member = f"bin/{name}"
        stage_file(root, member, data).chmod(0o755)
        if key == "control":
            build_path = Path(executables[key]).with_name("build.json")
            if build_path.parent.name != "bin":
                raise ValueError("Simulation Control supplier must place its executable and build record under bin/")
            build_bytes = build_path.read_bytes()
            build = read_control_build(build_bytes, record)
            supplier = build_path.parent.parent.resolve(strict=True)
            stage_file(root, "bin/build.json", build_bytes)
            for path, pin in build["runtime_files"].items():
                file = (supplier / path).resolve(strict=True)
                if not file.is_relative_to(supplier) or not file.is_file():
                    raise ValueError(f"Simulation Control runtime file escapes its supplier package: {path}")
                stage_file(root, path, read_locked(file, pin))
        executables[key] = member
        artifacts[key] = record | {"path": member}
    for key in BINARIES.keys() - active.keys():
        executables.pop(key, None)
    return artifacts


def validate_onnx_runtime_payload(root, profile):
    runtime = Path(profile["control"]["control"]["device"]["policy_setup"]["runtime"])
    member = runtime.relative_to("payload")
    inventory = profile["payload"]["sha256"]
    if member.as_posix() not in inventory:
        raise ValueError("ONNX Runtime must be a locked simulation payload member")
    for filename in ("ort-license", "ort-notices"):
        notice = member.with_name(filename)
        if notice.as_posix() not in inventory or not (root / "payload" / notice).read_bytes().strip():
            raise ValueError(f"Simulation release requires a nonempty locked ONNX Runtime notice: {notice}")


def stage_library(root, library):
    member = "skills/library.pb"
    stage_file(root, member, read_locked(Path(library["manifest"]), library["sha256"]))
    library["manifest"] = member
    for entry in library["entries"]:
        name = entry["id"]
        if re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name) is None:
            raise ValueError(f"Invalid simulation Skill entry ID: {name}")
        for field, suffix in (("artifact", ".wasm"), ("verification", ".verification.pb")):
            member = f"skills/{name}{suffix}"
            stage_file(root, member, Path(entry[field]).read_bytes())
            entry[field] = member


def tree_inventory(root):
    members = {}
    for file in sorted(root.rglob("*")):
        if file.is_file():
            with file.open("rb") as source:
                members[file.relative_to(root).as_posix()] = file_digest(source, "sha256").hexdigest()
    return members


def write_archive(root, output):
    with output.open("xb") as file, GzipFile(fileobj=file, mode="wb", mtime=0, filename="") as compressed:
        with tarfile.open(fileobj=compressed, mode="w", format=tarfile.GNU_FORMAT) as archive:
            for item in (root, *sorted(root.rglob("*"))):
                name = (Path(ARCHIVE_ROOT) / item.relative_to(root)).as_posix()
                entry = archive.gettarinfo(str(item), name)
                entry.uid = entry.gid = entry.mtime = 0
                entry.uname = entry.gname = ""
                entry.mode = 0o755 if item.is_dir() or item.stat().st_mode & 0o111 else 0o644
                if entry.isfile():
                    with item.open("rb") as source:
                        archive.addfile(entry, source)
                else:
                    archive.addfile(entry)


def export(args):
    commit, tree = checkout_identity()
    materials = json_object(read_locked(args.materials, args.materials_sha256))
    if (materials.keys() != {"schema_version", "profile_sha256", "executables"}
            or type(materials["schema_version"]) is not int or materials["schema_version"] != 1):
        raise ValueError("Unsupported simulation release materials")
    profile_path = args.profile.resolve(strict=True)
    profile = json_object(read_locked(profile_path, materials["profile_sha256"]))
    direct_motion_actions(profile)
    validate_desktop_browser(profile)
    simulation_identities(profile, realtime_settings(profile), launch_browser="browser" in profile)
    host_paths = (value for name, value in profile["executables"].items() if name not in BINARIES)
    if any(not Path(path).is_absolute() for path in host_paths):
        raise ValueError("Simulation release host executable paths must be absolute")
    working_paths = {field: profile[field] for field in ("runtime_directory", "state_directory")}
    resolve_profile_paths(profile, profile_path.parent)
    profile.update(working_paths)
    if args.output.exists():
        raise ValueError("Simulation release output must not already exist")
    with TemporaryDirectory(prefix="onboard-simulation-export-", dir=args.output.parent) as temporary:
        root = Path(temporary) / ARCHIVE_ROOT
        root.mkdir()
        stage_code(root)
        artifacts = stage_binaries(root, profile, materials["executables"])
        stage_wheels(root, args.wheelhouse)
        build = json_object((root / "bin/build.json").read_bytes())
        if tree_inventory(root / "wheelhouse") != build["wheel_sha256"]:
            raise ValueError("Simulation release wheels differ from the Control supplier")
        scene = run_path(str(root / "simulation/mujoco/scene_assets.py"))
        stage_payload(profile, root, stage_scene=scene["stage_scene"])
        validate_onnx_runtime_payload(root, profile)
        profile["payload"]["directory"] = "payload"
        stage_library(root, profile["skill"]["library"])
        profile_bytes = (json.dumps(profile, indent=2, sort_keys=True) + "\n").encode()
        stage_file(root, "profile.json", profile_bytes)
        release = {
            "schema_version": 1, "target": "linux-x86_64",
            "onboard": {"source_commit": commit, "source_tree": tree},
            "materials_sha256": args.materials_sha256,
            "source_profile_sha256": materials["profile_sha256"],
            "profile_sha256": sha256(profile_bytes).hexdigest(),
            "executables": artifacts,
            "scene": {"path": profile["scene"],
                      "sha256": profile["payload"]["sha256"][Path(profile["scene"]).relative_to("payload").as_posix()]},
            "skill_library": {"path": profile["skill"]["library"]["manifest"],
                              "sha256": profile["skill"]["library"]["sha256"]},
        }
        stage_file(root, "release.json", (json.dumps(release, indent=2, sort_keys=True) + "\n").encode())
        sums = "".join(f"{digest}  {member}\n" for member, digest in tree_inventory(root).items())
        stage_file(root, "SHA256SUMS", sums.encode())
        if checkout_identity() != (commit, tree):
            raise ValueError("Onboard source changed during simulation export")
        archive = Path(temporary) / "release.tar.gz"
        write_archive(root, archive)
        with archive.open("rb") as source:
            archive_sha256 = file_digest(source, "sha256").hexdigest()
        os.link(archive, args.output)
    return {"archive": str(args.output), "sha256": archive_sha256} | release


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("profile", "materials", "wheelhouse", "output"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--materials-sha256", required=True)
    try:
        print(json.dumps(export(parser.parse_args()), indent=2, sort_keys=True))
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Onboard simulation export: {error}\n")
