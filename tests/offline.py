# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise the CLI with deterministic file fixtures and an optional ARM64 runner."""

import argparse
import copy
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

from tests.support.assembly import (
    BOARD_ARCHIVE, BOARD_FIXTURE, FIXTURE, add_installer_options,
    archive_installer, artifact, assemble, build_records, install_args,
    record_build, run, save, save_build_records, setup, sha256,
)


def verify_install(onboard, work):
    executable = BOARD_FIXTURE
    manifest = work / "release" / "release.json"
    archive = work / "release" / BOARD_ARCHIVE
    activation = work / "activation.json"
    for variant, port in (("a", 8021), ("b", 8022)):
        profile = work / f"profile-{variant}.json"
        destination = work / f"board-{variant}"
        identity = json.loads(run(onboard, *install_args(work, destination, profile=profile)))
        installed_tool = destination / "payload/onboard"
        assert sha256(installed_tool) == sha256(Path(onboard[-1]))
        readback = json.loads(run([*onboard[:-1], installed_tool], "inspect", "--installation", destination))
        assert readback == identity
        assert readback["manifest_sha256"] == sha256(manifest)
        assert readback["build_records_sha256"] == sha256(work / "build-records.json")
        assert readback["archive_sha256"] == sha256(archive)
        assert readback["profile_sha256"] == sha256(profile)
        release = json.loads(manifest.read_bytes())["release"]
        assert readback["robot"] == release["robot"]
        assert readback["sdks"] == release["sdks"]
        assert (destination / "release.json").read_bytes() == manifest.read_bytes()
        assert (destination / "profile.json").read_bytes() == profile.read_bytes()
        config = destination / "config" / f"{executable}.json"
        assert readback["config_sha256"][executable] == sha256(config)
        observed = run(
            [*onboard[:-1], installed_tool], "exec", "--installation", destination,
            "--manifest-sha256", identity["manifest_sha256"],
            "--profile-sha256", identity["profile_sha256"], "--artifact", executable,
        )
        assert json.loads(observed) == [f"http://127.0.0.1:{port}", f"model {variant}"]
        selection = {
            "schema_version": 1,
            "installation": str(destination),
            "manifest_sha256": identity["manifest_sha256"],
            "profile_sha256": identity["profile_sha256"],
        }
        save(activation, selection)
        active = ["exec", "--activation", activation, "--artifact", executable]
        installer = [*onboard[:-1], installed_tool]
        assert run(installer, *active) == observed
        if variant == "b":
            mismatched = selection | {"profile_sha256": sha256(work / "profile-a.json")}
            save(activation, mismatched)
            run(installer, *active, error="installed profile SHA-256 differs from the launch pin")
            save(activation, selection)
        save(work / f"board-{variant}-readback.json", readback)
        print(f"Board profile {variant}: {observed.strip()} ({identity['profile_sha256']})")


def verify_rejection(assembler, onboard, work, lock):
    def reject(error, **opts):
        destination = work / "rejected"
        run(onboard, *install_args(work, destination, **opts), error=error)
        assert not destination.exists()

    bad_archive = work / "wrong-board.tar"
    bad_archive.write_bytes((work / "release" / BOARD_ARCHIVE).read_bytes() + b"changed")
    reject("archive SHA-256 differs", archive=bad_archive)

    profile = json.loads((work / "profile-a.json").read_bytes())
    for action, error in (
        ("missing", "profile lacks required configuration"),
        ("dangling", "refers to unknown asset"),
        ("conflict", "conflicting asset field"),
        ("version", "differs from package contract"),
        ("config-path", "does not accept profile launch arguments"),
        ("config-duplicate", "does not accept profile launch arguments"),
        ("config-omitted", 'missing file configuration for "board-fixture"'),
        ("service-uid", 'service_uid is only used by the Skill Runtime'),
    ):
        changed = copy.deepcopy(profile)
        inputs = changed["inputs"]
        if action == "missing":
            inputs.clear()
        elif action == "dangling":
            inputs[0]["config"]["assets"][0]["artifact"] = "missing-model"
        elif action == "conflict":
            inputs[0]["config"]["settings"]["model"] = "duplicate authority"
        elif action == "version":
            inputs[0]["version"] = "fixture-v2"
        elif action == "config-path":
            inputs[0]["arguments"] = ["serve", "--config", str(work / "alternate.json")]
        elif action == "config-duplicate":
            inputs[0]["arguments"] = ["serve", "--config", "config/board-fixture.json",
                                      "--config", str(work / "alternate.json")]
        elif action == "config-omitted":
            inputs[0]["config"] = None
        elif action == "service-uid":
            inputs[0]["service_uid"] = 1000
        reject(error, profile=save(work / f"profile-{action}.json", changed))
    reject("open", profile=work / "missing.json")
    projected = copy.deepcopy(profile)
    projected["values"] = {"selected_mode": "jog"}
    config = projected["inputs"][0]["config"]
    config["settings"]["modes"] = [None, {"untouched": {"count": 2}}, "capture"]
    config["values"] = [
        {"field": ["modes", 0], "value": "selected_mode"},
        {"field": ["modes", 1, "selection"], "value": "selected_mode"},
    ]
    asset = config["assets"][0]
    config["assets"].append({**asset, "field": ["modes", 1, "model"]})
    destination = work / "projected-mode"
    approved = save(work / "profile-projected-mode.json", projected)
    raw = '{"count":  2}'
    raw_profile = json.dumps(projected).replace('{"count": 2}', raw)
    assert raw in raw_profile
    approved.write_text(raw_profile)
    run(onboard, *install_args(work, destination, profile=approved))
    effective = (destination / "config/board-fixture.json").read_text()
    assert raw in effective
    installed = json.loads(effective)
    assert installed["modes"] == [
        "jog", {"untouched": {"count": 2}, "model": installed["model"], "selection": "jog"}, "capture",
    ]

    duplicated_parent = work / "profile-duplicate-parent-setting.json"
    duplicated_parent.write_text(approved.read_text().replace(
        '"untouched": {"count":  2}', '"untouched": {}, "untouched": {"count":  2}',
    ))
    reject("duplicate provider setting", profile=duplicated_parent)

    for name, error in (
        ("literal", "conflicting value"),
        ("out-of-range", "array index does not exist"),
        ("duplicate", "conflicting value"),
        ("empty", "path must select an object field"),
        ("unused", 'unused profile value "unreferenced"'),
        ("legacy-field", "expected a sequence"),
    ):
        changed = copy.deepcopy(projected)
        config = changed["inputs"][0]["config"]
        if name == "literal":
            config["settings"]["modes"][0] = "jog"
        elif name == "out-of-range":
            config["values"][0]["field"][-1] = 3
        elif name == "duplicate":
            config["values"].append(config["values"][0])
        elif name == "empty":
            config["values"][0]["field"] = []
        elif name == "unused":
            changed["values"]["unreferenced"] = "never projected"
        elif name == "legacy-field":
            config["assets"][0]["field"] = "model"
        reject(error, profile=save(work / f"profile-projection-{name}.json", changed))

    duplicated = work / "profile-duplicate-setting.json"
    duplicated.write_text(json.dumps(profile).replace(
        '"endpoint": "http://127.0.0.1:8021"',
        '"endpoint": "http://127.0.0.1:8021", "endpoint": "http://127.0.0.1:8022"',
    ))
    reject("duplicate provider setting", profile=duplicated)

    changed = copy.deepcopy(lock)
    fixture = next(item for item in changed["board_runtime"]["artifacts"]
                   if item["id"] == BOARD_FIXTURE)
    records = build_records(work / "build-records.json")
    wrong_digest = "1" * 64
    assert wrong_digest not in records
    records[wrong_digest] = {**records.pop(fixture["build"]), "sha256": wrong_digest}
    fixture["build"] = wrong_digest
    assemble(
        assembler, work, work / "rejected", save(work / "wrong-lock.json", changed),
        records=save_build_records(work / "wrong-lock-records.json", records),
        error="artifact SHA-256 differs",
    )
    assert not (work / "rejected").exists()

    existing = work / "existing"
    existing.mkdir()
    run(onboard, *install_args(work, existing), error="publish new directory")
    assert list(existing.iterdir()) == []

    installed = work / "board-a"
    other = save(work / "other-config.json", {
        "endpoint": "http://127.0.0.1:8022",
        "model": "payload/model-b",
    })
    run(onboard, "exec", "--installation", installed,
        "--manifest-sha256", sha256(installed / "release.json"),
        "--profile-sha256", sha256(installed / "profile.json"), "--artifact", "board-fixture",
        "--", other, error="launch arguments for \"board-fixture\" are fixed by the installed profile")
    print("The launcher rejected an alternate configuration argument with a valid profile pin.")

    manifest_pin = sha256(installed / "release.json")
    profile_pin = sha256(installed / "profile.json")
    (installed / "payload/model-a").write_text("changed after install\n")
    for manifest, profile, error in (
        ("0" * 64, profile_pin, "installed manifest SHA-256 differs from the launch pin"),
        (manifest_pin, "0" * 64, "installed profile SHA-256 differs from the launch pin"),
        (manifest_pin, profile_pin, 'installed SHA-256 differs for "model-a"'),
    ):
        run(onboard, "exec", "--installation", installed,
            "--manifest-sha256", manifest, "--profile-sha256", profile, "--artifact", "board-fixture",
            error=error)
    print("The launcher checked approval before reading payload and still rejected changed payload with valid pins.")

    installed = work / "board-b"
    (installed / "config/board-fixture.json").write_text("{}\n")
    run(onboard, "inspect", "--installation", installed, error="installed configuration differs")
    print("Platform, archive and artifact digests, profile errors, existing installation and readback tampering: rejected")


def verify_release_scope(assembler, onboard, work, lock):
    destination = work / "rejected-firmware"
    for field in ("linux_firmware", "gimbal_firmware"):
        polluted = lock | {field: {"source_commit": "1" * 40}}
        assemble(assembler, work, destination, save(work / f"wrong-{field}-lock.json", polluted),
                 error=f"unknown field `{field}`")
        assert not destination.exists()

    release = work / "release"
    wrong = work / "wrong-release"
    wrong.mkdir()
    manifest = json.loads((release / "release.json").read_bytes())
    manifest["release"]["linux_firmware"] = {"source_commit": "1" * 40}
    save(wrong / "release.json", manifest)
    run(onboard, *install_args(work, destination, release=wrong, archive=release / BOARD_ARCHIVE),
        error="unknown field `linux_firmware`")
    assert not destination.exists()

    profile = json.loads((work / "profile-a.json").read_bytes())
    polluted = save(work / "firmware-pair-profile.json", profile | {"firmware_pair_sha256": "a" * 64})
    run(onboard, *install_args(work, destination, profile=polluted), error="unknown field `firmware_pair_sha256`")
    assert not destination.exists()
    print("The software release rejected firmware fields in assembly, installation and the runtime profile.")


def verify_payload_headers(onboard, work, board_onboard, source_commit):
    case = work / "invalid-payloads"
    case.mkdir()
    lock = setup(case, board_onboard, source_commit)
    board = lock["board_runtime"]["artifacts"][0]
    payload = case / "inputs" / board["id"]
    rejected = case / "rejected"
    locked = case / "locked-inputs.json"
    receipt = case / "build-records.json"
    records = build_records(receipt)

    del records[board["build"]]
    foreign = bytearray(board_onboard.read_bytes())
    foreign[18:20] = (62).to_bytes(2, "little")
    payload.write_bytes(foreign)
    board["build"] = record_build(records, payload, "linux-aarch64")
    save_build_records(receipt, records)
    assemble(onboard, case, rejected, save(locked, lock),
             error="ELF machine 62 differs from declared platform LinuxAarch64")
    assert not rejected.exists()

    records[board["build"]]["platform"] = None
    save_build_records(receipt, records)
    assemble(onboard, case, rejected, save(locked, lock),
             error="ELF artifact requires an explicit platform")
    assert not rejected.exists()

    payload.write_bytes(b"#!relative\n")
    del records[board["build"]]
    board["build"] = record_build(records, payload, "linux-aarch64")
    save_build_records(receipt, records)
    assemble(onboard, case, rejected, save(locked, lock),
             error="executable artifact requires a Linux ELF or an absolute script interpreter")
    assert not rejected.exists()

    payload.write_bytes(FIXTURE)
    del records[board["build"]]
    board["build"] = record_build(records, payload)
    installer = case / "inputs/onboard"
    entry = lock["board_runtime"]["artifacts"][-1]
    pinned = records.pop(entry["build"])
    installer.write_bytes(b"#!/bin/sh\n")
    pinned["sha256"] = entry["build"] = sha256(installer)
    records[entry["build"]] = pinned
    save_build_records(receipt, records)
    assemble(onboard, case, rejected, save(locked, lock),
             error="Onboard installer requires a native ELF image")
    assert not rejected.exists()
    print("Assembly rejected a foreign ELF, an undeclared ELF platform, a relative script interpreter, and a script in place of the installer.")


def verify_release_installers(onboard, work, lock):
    result = work / "rejected-installer"
    changed = copy.deepcopy(lock)
    changed["board_runtime"]["artifacts"].pop()
    assemble(onboard, work, result, save(work / "missing-installer.json", changed),
             error="Board Runtime lacks the Onboard installer")
    assert not result.exists()

    selector = lock["board_runtime"]["artifacts"][-1]["build"]
    records = build_records(work / "build-records.json")
    records[selector]["contract_version"] = "onboard-release-v2"
    receipt = save_build_records(work / "old-installer-contract.json", records)
    assemble(onboard, work, result, records=receipt,
             error="Onboard installer requires build contract onboard-release-v8")
    assert not result.exists()
    print("Assembly rejected a missing installer and an old contract.")


def verify_sdks(onboard, board_runner, work, board_onboard, source_commit):
    work = work / "sdk-check"
    work.mkdir()
    lock = setup(work, board_onboard, source_commit)
    output = work / "rejected-sdk"
    approved_records = work / "build-records.json"
    records = build_records(approved_records)
    artifacts = lock["board_runtime"]["artifacts"]
    skill, task_api = [pin["build"] for pin in lock["sdks"]["skill_execution"]]
    control = lock["sdks"]["robot_control"][0]["build"]
    hardware = lock["sdks"]["hardware_interface"][0]["build"]
    applications = {}
    for role, inputs in (
        ("onboard-console", [hardware, control, task_api, skill]), ("onboard-task", [task_api, skill]),
        ("onboard-recorder", [hardware, control]),
    ):
        binary = work / "inputs" / role
        binary.write_bytes(board_onboard.read_bytes() + role.encode())
        entry = artifact(records, binary, "linux-aarch64", executable=True, repository="mimicverse/onboard",
                         source_commit=source_commit, sdk_inputs=inputs)
        artifacts.append(entry)
        applications[role] = entry["build"]
    control_clients = []
    for role, provider, other_provider, other_sdk, profile_version in (
        ("skill-runtime", "skill-execution", "robot-control", task_api, "skill-runtime-profile-v5"),
        ("skill-alias", "skill-execution", "robot-control", task_api, "skill-runtime-profile-v5"),
    ):
        binary = work / "inputs" / role
        binary.write_bytes(board_onboard.read_bytes() + role.encode())
        entry = artifact(records, binary, "linux-aarch64", executable=True,
                         config_version=profile_version, config_entry="native" if profile_version else None,
                         repository=f"mimicverse/onboard-{provider}", sdk_inputs=[control])
        artifacts.append(entry)
        control_clients.append((role, entry["build"], provider, other_provider, other_sdk))
    save(work / "locked-inputs.json", lock)
    save_build_records(approved_records, records)

    installer, = (entry for entry in artifacts if entry["id"] == "onboard")
    for case, sdk_inputs in (
        ("skill", [skill]),
        ("control", [control]),
        ("former-pair", [skill, task_api]),
    ):
        records = build_records(approved_records)
        records[installer["build"]]["sdk_inputs"] = sdk_inputs
        receipt = save_build_records(work / f"installer-{case}-sdk.json", records)
        assemble(onboard, work, output, records=receipt,
                 error="Board installer has no SDK build inputs")
        assert not output.exists()

    for role, approved_digest in applications.items():
        binary = work / "inputs" / role
        original = binary.read_bytes()
        binary.write_bytes(f"#!/bin/sh\n# {role}\nexit 0\n".encode())
        changed = copy.deepcopy(lock)
        candidate, = (item for item in changed["board_runtime"]["artifacts"] if item["id"] == role)
        candidate["build"] = sha256(binary)
        staged = build_records(approved_records)
        staged[candidate["build"]] = staged.pop(approved_digest) | {"sha256": candidate["build"]}
        assemble(onboard, work, output, save(work / f"{role}-script-lock.json", changed),
                 records=save_build_records(work / f"{role}-script-records.json", staged),
                 error="board application requires a native ELF image")
        assert not output.exists()
        binary.write_bytes(original)

    operator = applications["onboard-task"]
    records[skill]["sdk_inputs"] = [hardware]
    receipt = save_build_records(work / "wrong-sdk-input.json", records)
    assemble(onboard, work, output, records=receipt,
             error=f"invalid SDK build input for {skill}")
    assert not output.exists()

    for role, digest, provider, other_provider, other_sdk in control_clients:
        for case, inputs in (("missing", []), ("wrong-pin", ["0" * 64]),
                             ("wrong-layer", [other_sdk]), ("extra", [control, other_sdk])):
            records = build_records(approved_records)
            records[digest]["sdk_inputs"] = inputs
            receipt = save_build_records(work / f"{role}-{case}.json", records)
            assemble(onboard, work, output, records=receipt,
                     error="Control client requires exactly the pinned Robot Control SDK input")
            assert not output.exists()
        records = build_records(approved_records)
        records[digest]["repository"] = f"mimicverse/onboard-{other_provider}"
        receipt = save_build_records(work / f"{role}-wrong-provider.json", records)
        assemble(onboard, work, output, records=receipt,
                 error=f"Control client build must come from mimicverse/onboard-{provider}")
        assert not output.exists()

    for role in ("skill-runtime", "skill-alias"):
        for profile_version in ("skill-runtime-profile-v4", None):
            changed = copy.deepcopy(lock)
            candidate, = (item for item in changed["board_runtime"]["artifacts"] if item["id"] == role)
            candidate["config_version"] = profile_version
            if profile_version is None:
                del candidate["config_entry"]
            assemble(
                onboard, work, output, save(work / f"{role}-{profile_version}-lock.json", changed),
                records=approved_records, error="requires a Linux AArch64 executable and native skill-runtime-profile-v5",
            )
            assert not output.exists()

    for role in applications:
        changed = copy.deepcopy(lock)
        candidate, = (item for item in changed["board_runtime"]["artifacts"] if item["id"] == role)
        candidate["config_version"] = "skill-runtime-profile-v5"
        candidate["config_entry"] = "native"
        assemble(
            onboard, work, output, save(work / f"{role}-conflicting-skill-role.json", changed),
            records=approved_records, error="cannot declare both its reserved role and the Skill Runtime role",
        )
        assert not output.exists()

    records = build_records(approved_records)
    records[operator]["sdk_inputs"] = [control]
    receipt = save_build_records(work / "wrong-runtime-sdk.json", records)
    assemble(onboard, work, output, records=receipt,
             error="board application has incorrect SDK inputs")
    assert not output.exists()

    for role, field, value, error in (
        ("onboard-console", "sdk_inputs", [], "board application has incorrect SDK inputs"),
        ("onboard-console", "sdk_inputs", [hardware, control, skill], "board application has incorrect SDK inputs"),
        ("onboard-console", "sdk_inputs", [hardware, control, task_api], "board application has incorrect SDK inputs"),
        ("onboard-console", "sdk_inputs", [hardware, task_api], "board application has incorrect SDK inputs"),
        ("onboard-console", "repository", "fixture/onboard", "same Onboard source as the installer"),
        ("onboard-task", "source_commit", "b" * 40, "same Onboard source as the installer"),
        ("onboard-task", "sdk_inputs", [task_api], "board application has incorrect SDK inputs"),
        ("onboard-recorder", "sdk_inputs", [hardware], "board application has incorrect SDK inputs"),
        ("onboard-recorder", "sdk_inputs", [hardware, control, task_api], "board application has incorrect SDK inputs"),
        ("onboard-recorder", "platform", None, "must be a Linux AArch64 executable"),
    ):
        records = build_records(approved_records)
        records[applications[role]][field] = value
        receipt = save_build_records(work / "invalid-application.json", records)
        assemble(onboard, work, output, records=receipt, error=error)
        assert not output.exists()

    records = build_records(approved_records)
    records[skill]["source_commit"] = "d" * 40
    receipt = save_build_records(work / "mismatched-skill-source.json", records)
    assemble(onboard, work, output, records=receipt, error="Task API and Skill Execution SDK must be a matching archive pair")
    assert not output.exists()

    records = build_records(approved_records)
    records[operator]["sdk_inputs"] = []
    receipt = save_build_records(work / "changed-unapproved-build-records.json", records)
    assemble(onboard, work, output, records=receipt, approved=sha256(approved_records),
             error="build records SHA-256 differs from the approved digest")
    assert not output.exists()

    del records[operator]["sdk_inputs"]
    receipt = save_build_records(work / "missing-build-declaration.json", records)
    assemble(onboard, work, output, records=receipt,
             error="missing field `sdk_inputs`")
    assert not output.exists()

    changed = copy.deepcopy(lock)
    changed["board_runtime"]["artifacts"][-1]["sdk_inputs"] = []
    assemble(onboard, work, output, save(work / "lock-override.json", changed),
             error="unknown field `sdk_inputs`")
    assert not output.exists()

    records = build_records(approved_records)
    del records[operator]
    receipt = save_build_records(work / "missing-runtime-build.json", records)
    assemble(onboard, work, output, records=receipt, error="no approved build record")
    assert not output.exists()

    records = build_records(approved_records)
    surplus = work / "unused"
    surplus.write_text("unselected build record\n")
    digest = record_build(records, surplus)
    receipt = save_build_records(work / "surplus-build.json", records)
    assemble(onboard, work, output, records=receipt, error=f"unselected approved build record for artifact SHA-256 {digest}")
    assert not output.exists()

    changed = copy.deepcopy(lock)
    changed["sdks"]["application"] = []
    assemble(onboard, work, output, save(work / "fourth-sdk-layer.json", changed),
             error="unknown field `application`")
    assert not output.exists()

    changed = copy.deepcopy(lock)
    changed["sdks"]["skill_execution"].pop()
    assemble(onboard, work, output, save(work / "missing-task-api.json", changed),
             error=f"SDK input SHA-256 {task_api} has no matching pin")
    assert not output.exists()

    records = build_records(approved_records)
    records[task_api]["sdk_inputs"] = [skill]
    receipt = save_build_records(work / "cyclic-sdk-inputs.json", records)
    assemble(onboard, work, output, records=receipt, error="cyclic SDK build inputs")
    assert not output.exists()

    changed = copy.deepcopy(lock)
    sdk = changed["sdks"]["skill_execution"]
    sdk[1]["asset"] = sdk[0]["asset"]
    assemble(onboard, work, output, save(work / "duplicate-sdk-asset.json", changed),
             error="duplicate skill-execution SDK asset")
    assert not output.exists()

    component = work / "sdks/skill-execution" / lock["sdks"]["skill_execution"][1]["asset"]
    content = component.read_bytes()
    component.write_bytes(content + b"changed")
    assemble(onboard, work, output, error="skill-execution SDK SHA-256 differs")
    assert not output.exists()
    component.write_bytes(content)

    composed = work / "inputs/robot-control"
    composed.write_bytes(board_onboard.read_bytes() + b"robot-control")
    records = build_records(approved_records)
    supplier = {"repository": "mimicverse/onboard-robot-control", "source_tree": "9" * 40, "contract_version": "1",
                "config_version": "control-v2", "config_entry": "native"}
    fleet_inputs = [hardware, control, skill, task_api]
    composition = artifact(records, composed, "linux-aarch64", executable=True, role="robot-control",
                           sdk_inputs=fleet_inputs, **supplier)
    lock["board_runtime"]["artifacts"].append(composition)
    gimbal = work / "inputs/gimbal-control"
    gimbal.write_bytes(board_onboard.read_bytes() + b"gimbal-control")
    lock["board_runtime"]["artifacts"].append(
        artifact(records, gimbal, "linux-aarch64", executable=True, role="gimbal-control",
                 sdk_inputs=[hardware, control], **supplier)
    )
    composition_lock = save(work / "composed-lock.json", lock)
    composition_records = save_build_records(work / "composed-records.json", records)
    release = work / "composed-release"
    assemble(onboard, work, release, composition_lock, records=composition_records)
    profile_path = work / "profile-a.json"
    profile = json.loads(profile_path.read_bytes())
    profile["inputs"].extend(
        {"artifact": role, "version": "skill-runtime-profile-v5",
         "config": {"settings": {}, "assets": []}}
        for role in ("skill-runtime", "skill-alias")
    )
    profile["inputs"].extend((
        {"artifact": "robot-control", "version": "control-v2",
         "config": {"settings": {}, "assets": []}},
        {"artifact": "gimbal-control", "version": "control-v2",
         "config": {"settings": {"hardware": {}}, "assets": []}},
    ))
    save(profile_path, profile)
    policy_units = {"robot-control": "fleet.service", "skill-runtime": "skill.service",
                    "skill-alias": "second-skill.service"}
    for name, units, error in (
        ("missing-skill", {key: value for key, value in policy_units.items() if key != "skill-alias"},
         "policy services must bind the configured Fleet Control and each Skill Runtime"),
        ("unconfigured-provider", policy_units | {"missing-provider": "missing.service"},
         "policy services must bind the configured Fleet Control and each Skill Runtime"),
        ("duplicate-unit", policy_units | {"skill-alias": "skill.service"},
         'duplicate systemd service unit "skill.service"'),
    ):
        managed = profile | {"policy_services": {"manager": "system", "units": units}}
        destination = work / f"policy-services-{name}"
        selected = save(work / f"policy-services-{name}.json", managed)
        run(board_runner, *install_args(work, destination, release=release, profile=selected), error=error)
        assert not destination.exists()

    for role in ("robot-control", "gimbal-control"):
        for label, build_change, error in (
            ("other-source", {"repository": "fixture/other"},
             f'Board Control "{role}" must come from mimicverse/onboard-robot-control'),
            ("other-source-missing-inputs", {"repository": "fixture/other", "sdk_inputs": []},
             f'Board Control "{role}" must come from mimicverse/onboard-robot-control'),
            ("no-platform", {"platform": None}, "requires a Linux AArch64 executable"),
            ("wrong-role", {"role": "gimbal-control" if role == "robot-control" else "robot-control"},
             "requires a matching supplier role and source tree"),
            ("no-tree", {"source_tree": None}, "requires a matching supplier role and source tree"),
            ("wrong-contract", {"contract_version": "2"}, "requires contract 1"),
            ("other-batch", {"source_commit": "0" * 40}, "must use the same supplier release"),
        ):
            altered = copy.deepcopy(records)
            selected, = (item for item in lock["board_runtime"]["artifacts"] if item["id"] == role)
            altered[selected["build"]].update(build_change)
            bad_records = save_build_records(work / f"{role}-{label}.json", altered)
            assemble(onboard, work, output, composition_lock, records=bad_records, error=error)
            assert not output.exists()

        unconfigured = copy.deepcopy(lock)
        selected, = (item for item in unconfigured["board_runtime"]["artifacts"] if item["id"] == role)
        del selected["config_entry"]
        assemble(onboard, work, output, save(work / f"{role}-no-native-config.json", unconfigured),
                 records=composition_records, error="requires a Linux AArch64 executable and native control-v2")
        assert not output.exists()

        binary = work / "inputs" / role
        original = binary.read_bytes()
        binary.write_bytes(f"#!/bin/sh\n# {role}\nexit 0\n".encode())
        script = copy.deepcopy(lock)
        selected, = (item for item in script["board_runtime"]["artifacts"] if item["id"] == role)
        altered = copy.deepcopy(records)
        previous = altered.pop(selected["build"])
        selected["build"] = sha256(binary)
        altered[selected["build"]] = previous | {"sha256": selected["build"]}
        assemble(onboard, work, output, save(work / f"{role}-script-lock.json", script),
                 records=save_build_records(work / f"{role}-script-records.json", altered),
                 error="Board Control requires a native ELF image")
        assert not output.exists()
        binary.write_bytes(original)

    manifest = json.loads((release / "release.json").read_bytes())
    build = manifest["release"]["board_runtime"]["artifacts"][-1]["build"]
    assert build["sdk_inputs"] == [hardware, control]
    fleet = next(item for item in manifest["release"]["board_runtime"]["artifacts"]
                 if item["id"] == "robot-control")
    assert fleet["build"]["sdk_inputs"] == fleet_inputs
    gimbal_build = build_records(composition_records)
    gimbal_build[build["sha256"]]["sdk_inputs"] = fleet_inputs
    assemble(onboard, work, output, composition_lock,
             records=save_build_records(work / "gimbal-with-skill-sdks.json", gimbal_build),
             error='Board Control SDK inputs differ from the pinned SDKs for "gimbal-control"')
    assert not output.exists()
    build = fleet["build"]
    invalid_installation = work / "invalid-installed-manifest"
    invalid_installation.mkdir()
    shutil.copyfile(profile_path, invalid_installation / "profile.json")

    edge_error = 'Board Control SDK inputs differ from the pinned SDKs for "robot-control"'
    for name, inputs in (
        ("missing-both", []), ("missing-control", [hardware]), ("missing-hardware", [control]),
        ("missing-skill", [hardware, control, task_api]), ("missing-task-api", [hardware, control, skill]),
        ("unknown", [hardware, control, skill, "0" * 64]),
    ):
        records[composition["build"]]["sdk_inputs"] = inputs
        wrong = save_build_records(work / f"composed-{name}.json", records)
        assemble(onboard, work, output, composition_lock, records=wrong, error=edge_error)
        assert not output.exists()
        build["sdk_inputs"] = inputs
        save(invalid_installation / "release.json", manifest)
        run(board_runner, "inspect", "--installation", invalid_installation, error=edge_error)

    for layer, index in (("hardware_interface", 0), ("robot_control", 1)):
        hardware = layer == "hardware_interface"
        name = "onboard-hardware-sdk-0.1.1.crate" if hardware else "alternate-sdk.tar"
        other = work / "sdks" / layer.replace("_", "-") / name
        other.write_text(f"Different SDK from {layer}\n")
        original = lock["sdks"][layer][0]["build"]
        source = {"cargo_package": "onboard-hardware-sdk", "repository": None, "source_commit": None} if hardware else {
            "repository": records[original]["repository"]}
        alternate = record_build(records, other, version="0.1.1", **source)
        changed = copy.deepcopy(lock)
        changed["sdks"][layer].append({"asset": other.name, "build": alternate})
        inputs = fleet_inputs.copy()
        inputs[index] = alternate
        records[composition["build"]]["sdk_inputs"] = inputs
        ambiguous = (
            "Board Runtime requires one Robot Control SDK pin" if layer == "robot_control"
            else "Board Runtime requires one Hardware Interface SDK pin"
        )
        assemble(onboard, work, output, save(work / f"composed-alternate-{layer}-lock.json", changed),
                 records=save_build_records(work / f"composed-alternate-{layer}.json", records), error=ambiguous)
        assert not output.exists()
        manifest["release"]["sdks"][layer].append({"asset": other.name, "build": records[alternate]})
        build["sdk_inputs"] = inputs
        save(invalid_installation / "release.json", manifest)
        run(board_runner, "inspect", "--installation", invalid_installation, error=ambiguous)
        manifest["release"]["sdks"][layer].pop()
        del records[alternate]

    print("Assembly rejected changed and unused build records, SDK overrides and invalid SDK closures.")

def verify_competing_installs(onboard, work):
    destination = work / "contended"
    results = []
    with subprocess.Popen(
        [*onboard, *map(str, install_args(work, destination))],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as first, subprocess.Popen(
        [*onboard, *map(str, install_args(
            work, destination, profile=work / "profile-b.json",
        ))],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as second:
        for process in (first, second):
            stdout, stderr = process.communicate(timeout=20)
            results.append((process.returncode, stdout, stderr))
    success, refused = sorted(results)
    assert success[0] == 0 and refused[0] != 0 and b"publish new directory" in refused[2]
    assert json.loads(run(onboard, "inspect", "--installation", destination)) == json.loads(success[1])
    print("Two competing installers produced exactly one complete installation.")


def verify_nested_payload(onboard, runner, work, board_onboard, source_commit):
    work = work / "nested-payload"
    work.mkdir()
    lock = setup(work, board_onboard, source_commit)
    artifacts = lock["board_runtime"]["artifacts"]
    entry, model_a, model_b, _ = artifacts
    entry["path"] = "components/fixture/lib/run"
    model_a["path"] = "components/fixture/package.json"
    model_b["path"] = f"components/fixture/lib/model+b-{'x' * 101}.stl"
    records_path = work / "build-records.json"
    records = build_records(records_path)
    reader = work / "inputs/read-model"
    reader.write_text("#!/bin/sh\ncase $1 in /*) cat -- \"$1\";; *) exit 1;; esac\n")
    artifacts.append(artifact(records, reader, executable=True, config_version="fixture-v1"))
    save_build_records(records_path, records)
    lock_path = work / "locked-inputs.json"
    for variant in ("a", "b"):
        path = work / f"profile-{variant}.json"
        profile = json.loads(path.read_bytes())
        profile["inputs"].append({"artifact": "read-model", "version": "fixture-v1",
                                                    "arguments": [{"artifact": f"model-{variant}"}],
                                                    "config": None})
        save(path, profile)

    for value, error in (
        ("../escape", "invalid relative payload path"),
        ("/absolute/escape", "invalid relative payload path"),
        ("components//fixture/run", "invalid relative payload path"),
        ("components/./fixture/run", "invalid relative payload path"),
        ("components/fixture/..", "invalid relative payload path"),
        (model_a["path"], "duplicate payload path"),
        ("components/fixture/lib", "is an ancestor of"),
    ):
        changed = copy.deepcopy(lock)
        changed["board_runtime"]["artifacts"][0]["path"] = value
        assemble(onboard, work, work / "rejected", save(lock_path, changed), error=error)
        assert not (work / "rejected").exists()
    for entry_id in (entry["id"], "unknown"):
        changed = copy.deepcopy(lock)
        changed["board_runtime"]["artifacts"][0]["config_entry"] = {"artifact": entry_id}
        assemble(onboard, work, work / "rejected", save(lock_path, changed),
                 error="must name another artifact in the package")

    assemble(onboard, work, work / "release", save(lock_path, lock))
    installer = [*runner[:-1], archive_installer(work)]
    verify_install(installer, work)
    member = model_b["path"].encode()
    archive = work / "release" / BOARD_ARCHIVE
    original = archive.read_bytes()
    assert original.count(member) == 1
    wrong_archive = work / "wrong-long-name.tar"
    wrong_archive.write_bytes(original.replace(member, member[:-1] + b"x"))
    manifest = json.loads((work / "release/release.json").read_bytes())
    manifest["archive_sha256"] = sha256(wrong_archive)
    wrong_release = work / "wrong-long-name-release"
    wrong_release.mkdir()
    save(wrong_release / "release.json", manifest)
    rejected = work / "wrong-long-name-installation"
    run(installer, *install_args(work, rejected, archive=wrong_archive, release=wrong_release),
        error="unexpected or duplicate archive member")
    assert not rejected.exists()
    installed = work / "board-a"
    identity = json.loads(run(installer, "inspect", "--installation", installed))
    assert run(installer, "exec", "--installation", installed,
               "--manifest-sha256", identity["manifest_sha256"],
               "--profile-sha256", identity["profile_sha256"], "--artifact", "read-model") == "model a\n"
    for arguments, config, error in (
        (["bad\0argument"], None, "contain a null byte"),
        ([{"artifact": "unknown"}], None, "refer to unknown artifact"),
        ([], {"settings": {}, "assets": []}, "does not accept file configuration"),
    ):
        changed = json.loads((work / "profile-a.json").read_bytes())
        changed["inputs"][-1].update(arguments=arguments, config=config)
        run(installer, *install_args(work, work / "rejected",
                                    profile=save(work / "profile-rejected.json", changed)), error=error)
        assert not (work / "rejected").exists()
    payload = installed / "payload"
    component = payload / "components/fixture"
    injected = json.loads((installed / "config/board-fixture.json").read_bytes())
    assert injected["model"] == "payload/components/fixture/package.json"
    extra = component / "extra"
    extra.touch()
    run(installer, "inspect", "--installation", installed, error="unexpected or missing files")
    extra.unlink()
    renamed = work / "matching-component"
    component.rename(renamed)
    component.symlink_to(renamed, target_is_directory=True)
    run(installer, "inspect", "--installation", installed, error="is not an installed directory")
    print("Nested files kept their relative layout, and launch references selected them by artifact ID.")


def verify_media_arguments(assembler, onboard, work, board_onboard, source_commit):
    case = work / "media-arguments"
    case.mkdir()
    lock = setup(case, board_onboard, source_commit)
    records_file = case / "build-records.json"
    records = build_records(records_file)
    provider = case / "inputs" / "camera-binary"
    provider.write_bytes(board_onboard.read_bytes() + b"camera fixture")
    lock["board_runtime"]["artifacts"].append(artifact(
        records, provider, "linux-aarch64", executable=True, config_version="hwi-camera-config-v1",
        repository=None, source_commit=None, hardware_release_sha256="c" * 64,
        contract_version="ONBCAM01", sdk_inputs=[lock["sdks"]["hardware_interface"][0]["build"]],
    ))
    save_build_records(records_file, records)
    assemble(assembler, case, case / "release", save(case / "locked-inputs.json", lock))
    profile = json.loads((case / "profile-a.json").read_bytes())
    profile["media"] = {"camera-csi": {
        "artifact": provider.name,
        "arguments": ["serve", "--stream", {"artifact": provider.name}],
    }}
    destination = case / ("x" * 235)
    run(onboard, *install_args(case, destination, profile=save(case / "referenced-stream.json", profile)),
        error="did not match any variant of untagged enum TextArgument")
    assert not destination.exists() and not list(case.glob(".onboard-*"))


def verify_attitude_contract(assembler, onboard, work, board_onboard, source_commit):
    case = work / "attitude-contract"
    case.mkdir()
    lock = setup(case, board_onboard, source_commit)
    receipt = case / "build-records.json"
    records = build_records(receipt)
    provider = case / "inputs/onboard-attitude-provider"
    provider.write_bytes(board_onboard.read_bytes() + b"attitude contract fixture")
    hardware = lock["sdks"]["hardware_interface"][0]["build"]
    role = artifact(
        records, provider, "linux-aarch64", executable=True, config_version="hwi-attitude-config-v3",
        repository=None, source_commit=None, hardware_release_sha256="c" * 64,
        contract_version="onboard-body-attitude-v2", sdk_inputs=[hardware],
    )
    lock["board_runtime"]["artifacts"].append(role)
    selected = save(case / "locked-inputs.json", lock)
    assemble(assembler, case, case / "release", selected, records=save_build_records(receipt, records))

    profile = json.loads((case / "profile-a.json").read_bytes())
    unused = case / "without-attitude"
    installed = json.loads(run(
        onboard, *install_args(case, unused, profile=save(case / "without-attitude.json", profile)),
    ))
    run(onboard, "exec", "--installation", unused, "--artifact", provider.name,
        "--manifest-sha256", installed["manifest_sha256"], "--profile-sha256", installed["profile_sha256"],
        error="requires configuration in the installed profile")
    profile["inputs"].append({"artifact": provider.name, "version": role["config_version"], "config": None})
    destination = case / "board"
    run(onboard, *install_args(case, destination, profile=save(case / "no-iio-preparation.json", profile)),
        error="body attitude provider requires BMI088 IIO preparation")
    profile["inputs"][-1].update({
        "bmi088_iio": {"accel_scale": "0.001", "gyro_scale": "0.002", "trigger_hz": "200"},
        "arguments": [
            "--accel-iio-directory", "/sys/bus/iio/devices/iio:device2",
            "--accel-i2c-bus", "3", "--accel-i2c-address", "25", "--accel-sampling-hz", "100",
            "--gyro-iio-directory", "/sys/bus/iio/devices/iio:device4",
            "--gyro-i2c-bus", "3", "--gyro-i2c-address", "105", "--gyro-sampling-hz", "200",
        ],
    })
    run(onboard, *install_args(case, destination, profile=save(case / "unmanaged.json", profile)),
        error="the body attitude provider requires system-managed IIO preparation")
    profile["policy_services"] = {
        "manager": "system",
        "units": {provider.name: "onboard-attitude.service"},
    }
    run(onboard, *install_args(case, destination, profile=save(case / "unpaired.json", profile)),
        error="body attitude provider requires Fleet Control")
    assert not destination.exists()

    for key, value in (("contract_version", "ONBCAM01"), ("hardware_release_sha256", None), ("platform", None)):
        changed = copy.deepcopy(records)
        changed[role["build"]][key] = value
        assemble(assembler, case, case / "rejected", selected,
                 records=save_build_records(case / f"wrong-{key}.json", changed),
                 error="invalid HWI body attitude provider contract")
        assert not (case / "rejected").exists()
    for key, value, error in (
        ("sdk_inputs", [], "Board Hardware Interface provider requires the selected Hardware Interface SDK"),
        ("repository", "fixture/other", "expected exactly one approved build source"),
        ("source_commit", "0" * 40, "expected exactly one approved build source"),
        ("hardware_release_sha256", "invalid", "invalid Hardware Interface release SHA-256"),
    ):
        changed = copy.deepcopy(records)
        changed[role["build"]][key] = value
        assemble(assembler, case, case / "rejected", selected,
                 records=save_build_records(case / f"mismatched-{key}.json", changed),
                 error=error)
        assert not (case / "rejected").exists()


def verify_interruption(assembler, onboard, work, lock):
    large = work / "inputs/large-model"
    with large.open("wb") as file:
        file.truncate(64 * 1024 * 1024)
    receipt = work / "build-records.json"
    records = build_records(receipt)
    lock["board_runtime"]["artifacts"].append(artifact(records, large))
    save_build_records(receipt, records)
    release = work / "release-interruption"
    assemble(assembler, work, release, save(work / "interrupt-lock.json", lock))
    destination = work / "interrupted"
    args = install_args(work, destination, release=release)
    process = subprocess.Popen([*onboard, *map(str, args)], stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 10
        while not list(work.glob(".onboard-*/image/payload/large-model")):
            assert process.poll() is None and time.monotonic() < deadline, "installer did not reach extraction"
            time.sleep(0.001)
        process.kill()
        assert process.wait(timeout=5) == -9
        assert not destination.exists()
        run(onboard, "inspect", "--installation", destination, error="release.json")
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=5)
    identity = json.loads(run(onboard, *args))
    assert identity == json.loads(run(onboard, "inspect", "--installation", destination))
    print("SIGKILL during extraction left no installation at the destination. Retry verified.")


def exercise(assembler, board_onboard, source_commit, arm64, work):
    lock = setup(work, board_onboard, source_commit)
    release = work / "release"
    assemble(assembler, work, release)
    board = archive_installer(work)
    qemu, sysroot = arm64
    runner = [qemu, "-L", Path(sysroot).resolve(), board]
    verify_install(runner, work)
    repeat = work / "release-repeat"
    assemble(assembler, work, repeat)
    assert sorted(path.name for path in release.iterdir()) == [BOARD_ARCHIVE, "release.json"]
    for path in sorted(release.iterdir()):
        assert sha256(path) == sha256(repeat / path.name)
        print(f"{sha256(path)}  {path.name}")
    verify_release_scope(assembler, runner, work, lock)
    verify_payload_headers(assembler, work, board_onboard, source_commit)
    verify_release_installers(assembler, work, lock)
    verify_sdks(assembler, runner, work, board_onboard, source_commit)
    verify_rejection(assembler, runner, work, lock)
    verify_nested_payload(assembler, runner, work, board_onboard, source_commit)
    verify_media_arguments(assembler, runner, work, board_onboard, source_commit)
    verify_attitude_contract(assembler, runner, work, board_onboard, source_commit)
    verify_competing_installs(runner, work)
    verify_interruption(assembler, runner, work, lock)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    add_installer_options(parser)
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--arm64", nargs=2, metavar=("QEMU", "SYSROOT"), required=True)
    args = parser.parse_args()
    if args.evidence:
        args.evidence = args.evidence.resolve()
        args.evidence.mkdir()
        exercise([args.onboard.resolve()], args.board_onboard.resolve(), args.onboard_source, args.arm64, args.evidence)
    else:
        with tempfile.TemporaryDirectory(prefix="onboard-test-") as work:
            exercise([args.onboard.resolve()], args.board_onboard.resolve(), args.onboard_source, args.arm64, Path(work))
