# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise the verified launch entry through an isolated systemd user service."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

from tests.board_runtime.board_services import (
    control_management, service_roots, stop_control, verify as verify_board_services,
)
from tests.support.assembly import (
    BOARD_FIXTURE, add_installer_options, archive_installer, artifact, assemble, build_records,
    install_args, run, save, save_build_records, setup,
)


FIXTURE = b"""#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

import json
import os
from pathlib import Path
import signal
import socket
import sys

assert len(sys.argv) == 4 and sys.argv[1:3] == ["serve", "--config"]
config = json.loads(Path(sys.argv[3]).read_bytes())
events = Path(config["events"])
started = {
    "pid": os.getpid(),
    "endpoint": config["endpoint"],
    "model": Path(config["model"]).read_text().strip(),
}

def stop(signum, frame):
    events.write_text(json.dumps({**started, "stopped": True}))
    raise SystemExit(0)

signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGUSR1, lambda signum, frame: os._exit(42))
listener = None
if "state" in config:
    durable = Path(config["state"])
    actual_parent = durable.resolve().parent
    if actual_parent != Path(os.environ["STATE_DIRECTORY"]).resolve(strict=True):
        events.write_text(json.dumps({"error": "State file must use StateDirectory",
                                      "configured_path": str(durable), "actual_parent": str(actual_parent)}))
        raise SystemExit(24)
    receipt = durable.with_name("retained-receipt")
    if not durable.exists():
        receipt.write_text(started["model"])
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(config["endpoint"])
    listener.listen()
    with durable.open("a") as state:
        state.write(f"{os.getpid()}\\n")
events.write_text(json.dumps(started))
address = os.environ["NOTIFY_SOCKET"]
if address.startswith("@"):
    address = "\\0" + address[1:]
with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as channel:
    channel.sendto(b"READY=1", address)
while True:
    if listener is None:
        signal.pause()
    else:
        connection, _ = listener.accept()
        with connection:
            connection.sendall(receipt.read_bytes())
"""

SYSTEMCTL = ["systemctl", "--user"]
FIXTURE_PROVIDERS = ("fixture-control", "fixture-skill")


def launch_command(runner, onboard, installation, identity):
    return [
        *runner, onboard, "exec", "--installation", installation,
        "--manifest-sha256", identity["manifest_sha256"],
        "--profile-sha256", identity["profile_sha256"], "--artifact", BOARD_FIXTURE,
    ]


def start(unit, command, *, error=None):
    return run(
        ["systemd-run", "--user"], "--unit", unit,
        "--property=Type=notify", "--property=NotifyAccess=main",
        "--property=Restart=no", "--property=TimeoutStartSec=10", "--property=TimeoutStopSec=10",
        "--", *command, error=error,
    )


def state(unit, property):
    return run(SYSTEMCTL, "show", unit, "--property", property, "--value").strip()


def assert_started(unit, events, variant, port):
    assert state(unit, "ActiveState") == "active"
    recorded = json.loads(events.read_bytes())
    assert int(state(unit, "MainPID")) == recorded["pid"]
    assert recorded["endpoint"] == f"http://127.0.0.1:{port}"
    assert recorded["model"] == f"model {variant}"
    return recorded


def exercise(assembler, board_onboard, source_commit, work, arm64):
    setup(work, board_onboard, source_commit, fixture=FIXTURE)
    assemble(assembler, work, work / "release")
    onboard = archive_installer(work)
    qemu, sysroot = arm64
    runner = [qemu, "-L", Path(sysroot).resolve()]

    installations = {}
    identities = {}
    events = {}
    for variant in ("a", "b"):
        installations[variant] = work / f"board-{variant}"
        events[variant] = work / f"provider {variant}.json"
        profile = work / f"profile-{variant}.json"
        data = json.loads(profile.read_bytes())
        data["inputs"][0]["config"]["settings"]["events"] = str(events[variant])
        save(profile, data)
        identities[variant] = json.loads(run(
            [*runner, onboard], *install_args(
                work, installations[variant],
                profile=profile,
            ),
        ))
    tool_a = installations["a"] / "payload/onboard"
    tool_b = installations["b"] / "payload/onboard"
    a = launch_command(runner, tool_a, installations["a"], identities["a"])
    b = launch_command(runner, tool_b, installations["b"], identities["b"])

    wrong_profile = launch_command(runner, tool_b, installations["b"], identities["a"])
    run(wrong_profile, error="installed profile SHA-256 differs from the launch pin")
    wrong_manifest = {**identities["a"], "manifest_sha256": "0" * 64}
    run(launch_command(runner, tool_a, installations["a"], wrong_manifest),
        error="installed manifest SHA-256 differs from the launch pin")
    assert not events["a"].exists() and not events["b"].exists()

    config = installations["b"] / f"config/{BOARD_FIXTURE}.json"
    original = config.read_bytes()
    config.write_bytes(original + b" ")
    run(b, error="installed configuration differs")
    assert not events["b"].exists()
    config.write_bytes(original)
    print("Manifest pin, profile pin, and changed effective configuration rejected before exec.")

    unit = f"onboard-test-{uuid.uuid4().hex}.service"
    crash_unit = f"onboard-test-{uuid.uuid4().hex}.service"
    try:
        start(unit, a)
        started = assert_started(unit, events["a"], "a", 8021)
        start(unit, b, error=unit)
        assert not events["b"].exists()
        assert json.loads(events["a"].read_bytes()) == started
        run(SYSTEMCTL, "stop", unit)
        assert json.loads(events["a"].read_bytes()) == {**started, "stopped": True}
        print(f"systemd supervised provider A as MainPID {started['pid']}; duplicate launch rejected; SIGTERM handled.")

        start(crash_unit, b)
        second = assert_started(crash_unit, events["b"], "b", 8022)
        run(SYSTEMCTL, "kill", "--kill-whom=main", "--signal=SIGUSR1", crash_unit)
        deadline = time.monotonic() + 10
        while state(crash_unit, "ActiveState") != "failed":
            assert time.monotonic() < deadline, "service exit did not reach failed"
            time.sleep(0.05)
        assert state(crash_unit, "ExecMainStatus") == "42"
        assert state(crash_unit, "Result") == "exit-code"
        assert json.loads(events["b"].read_bytes()) == second
        print(f"systemd supervised provider B as MainPID {second['pid']} and observed its abnormal exit 42.")
    finally:
        for command in ("stop", "reset-failed"):
            subprocess.run([*SYSTEMCTL, command, unit, crash_unit], capture_output=True, timeout=15)
    exercise_board(assembler, board_onboard, source_commit, arm64, work / "board-services")
    exercise_board(assembler, board_onboard, source_commit, arm64, work / "board-pending-settlement", pending=True)
    exercise_board(assembler, board_onboard, source_commit, arm64, work / "board-state-alias", bad_state=True)


def exercise_board(assembler, board_onboard, source_commit, arm64, work, *, pending=False, bad_state=False):
    work.mkdir()
    lock = setup(work, board_onboard, source_commit, fixture=FIXTURE)
    artifacts = lock["board_runtime"]["artifacts"]
    records_path = work / "build-records.json"
    records = build_records(records_path)
    del records[artifacts.pop(0)["build"]]
    profile = json.loads((work / "profile-a.json").read_bytes())
    profile["inputs"] = []
    events = {}
    prefix = f"onboard-socket-check-{uuid.uuid4().hex}"
    runtime_root, state_root = service_roots("--user")
    sockets = tuple(runtime_root / f"{prefix}-{provider}" / "api.sock" for provider in FIXTURE_PROVIDERS)
    state_directories = tuple(state_root / f"{prefix}-{provider}" for provider in FIXTURE_PROVIDERS)
    stored_paths = [directory / "invocations" for directory in state_directories]
    alias = state_directories[1] / "temporary-alias"
    if bad_state:
        state_directories[1].mkdir(parents=True)
        alias.symlink_to(sockets[1].parent)
        stored_paths[1] = alias / "invocations"
    for provider, endpoint, durable in zip(FIXTURE_PROVIDERS, sockets, stored_paths, strict=True):
        path = work / "inputs" / provider
        path.write_bytes(FIXTURE + f"# {provider} fixture\n".encode())
        events[provider] = work / f"{provider}-events.json"
        artifacts.append(artifact(
            records, path, executable=True, config_version="fixture-v1",
            config_entry="native", repository=f"fixture/{provider}",
        ))
        profile["inputs"].append({
            "artifact": provider, "version": "fixture-v1",
            "config": {"settings": {"endpoint": str(endpoint), "state": str(durable),
                                    "events": str(events[provider])},
                       "assets": [{"field": ["model"], "artifact": "model-a"}]},
        })
    save(work / "locked-inputs.json", lock)
    save_build_records(records_path, records)
    save(work / "profile-a.json", profile)
    assemble(assembler, work, work / "release")
    qemu, sysroot = arm64
    runner = [qemu, "-L", Path(sysroot).resolve()]
    installation = work / "installed"
    bootstrap = archive_installer(work)
    receipt = json.loads(run([*runner, bootstrap], *install_args(work, installation)))
    save(work / "install-receipt.json", receipt)
    probe = [sys.executable, "-c",
             "from socket import socket, AF_UNIX; import sys\n"
             "with socket(AF_UNIX) as connection:\n"
             "    connection.connect(sys.argv[1])\n"
             "    print(connection.recv(128).decode())", sockets[0]]
    state = "Standby"
    outcome = "NeedsSettlement" if pending else "Drained"
    invocation = None

    def fixture_management(action):
        nonlocal state, invocation
        process = stored_paths[0].read_text().splitlines()[-1]
        if invocation != process:
            invocation = process
            state = "Standby"
        if action == "drain":
            state = outcome
        response = json.dumps({"binding": "fixture-binding", "state": state})
        exit_code = int(action == "drain" and state == "NeedsSettlement")
        command = [sys.executable, "-c", "import sys; print(sys.argv[1]); sys.exit(int(sys.argv[2]))",
                   response, str(exit_code)]
        return control_management(command, action, 15)

    try:
        report = verify_board_services(installation, receipt["manifest_sha256"], receipt["profile_sha256"],
                                       work, sockets, probe, "model a\n", 15, state_directories,
                                       runner=runner, management=fixture_management,
                                       provider_ids=FIXTURE_PROVIDERS)
    except AssertionError:
        if not bad_state:
            raise
        rejected = json.loads(events[FIXTURE_PROVIDERS[1]].read_bytes())
        assert rejected == {"error": "State file must use StateDirectory",
                            "configured_path": str(stored_paths[1]), "actual_parent": str(sockets[1].parent)}
        report = json.loads((work / "service-order.json").read_bytes())
        cleanup = report["failure_cleanup"]
        assert cleanup["original_error"]
        assert cleanup["control_before"]["ActiveState"] == "active"
        assert cleanup["control_shutdown"]["status"] == {"binding": "fixture-binding", "state": "Drained"}
        assert cleanup["control_shutdown"]["stop_issued"]
        assert cleanup["control_after"]["ActiveState"] == "inactive"
        assert not any(endpoint.parent.exists() for endpoint in sockets)
        save(work / "fixture-rejected-state-cleanup.json", cleanup)
        alias.unlink()
        state_directories[1].rmdir()
        preserve_fixture_state(work, FIXTURE_PROVIDERS[0], state_directories[0])
        print("Installed Skill provider rejected a persistent path resolved into RuntimeDirectory.")
        return
    assert not bad_state, "Provider accepted persistent state inside RuntimeDirectory"
    assert json.loads((work / "installed-identity.json").read_bytes()) == receipt
    phases = report["phases"]
    assert report["control_start_status"]["state"] == "Standby"
    if pending:
        assert not report["control_shutdown"]["stop_issued"]
        assert report["control_shutdown"]["status"]["state"] == "NeedsSettlement"
        assert phases["control_settlement_pending"]["control"]["ActiveState"] == "active"
        assert sockets[0].is_socket()
        outcome = "Drained"
        cleanup = stop_control(SYSTEMCTL, report["units"]["control"], fixture_management,
                               "fixture-binding", 15)
        assert cleanup["stop_issued"] and not sockets[0].parent.exists()
        save(work / "fixture-settled-cleanup.json", cleanup)
        print("Pending Control settlement preserved the running provider and its socket.")
    else:
        assert report["control_shutdown"]["stop_issued"]
    control_phase = "ready" if pending else "control_restarted"
    for provider, endpoint, phase, role in zip(FIXTURE_PROVIDERS, sockets, (control_phase, "skill_restarted"),
                                               ("control", "skill"), strict=True):
        state = json.loads(events[provider].read_bytes())
        assert state == {"endpoint": str(endpoint), "model": "model a", "stopped": True,
                         "pid": int(phases[phase][role]["MainPID"])}, state
    control_invocations = [phases["ready"]["control"]["MainPID"]]
    if not pending:
        control_invocations.append(phases["control_restarted"]["control"]["MainPID"])
    assert stored_paths[0].read_text().splitlines() == control_invocations
    assert stored_paths[1].read_text().splitlines() == [
        phases["ready"]["skill"]["MainPID"], phases["skill_restarted"]["skill"]["MainPID"],
    ]
    for provider, directory in zip(FIXTURE_PROVIDERS, state_directories, strict=True):
        preserve_fixture_state(work, provider, directory)
    print("Board Runtime installed both providers. Ready, isolated failure, and ordered shutdown passed.")


def preserve_fixture_state(work, provider, directory):
    target = work / f"{provider}-persistent-state"
    target.mkdir()
    for name in ("invocations", "retained-receipt"):
        path = directory / name
        (target / name).write_bytes(path.read_bytes())
        path.unlink()
    directory.rmdir()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    add_installer_options(parser)
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--arm64", nargs=2, metavar=("QEMU", "SYSROOT"), required=True)
    args = parser.parse_args()
    if args.evidence:
        args.evidence = args.evidence.resolve()
        args.evidence.mkdir()
        exercise([args.onboard.resolve()], args.board_onboard.resolve(), args.onboard_source, args.evidence, args.arm64)
    else:
        with tempfile.TemporaryDirectory(prefix="onboard-service-test-") as workspace:
            exercise([args.onboard.resolve()], args.board_onboard.resolve(), args.onboard_source, Path(workspace), args.arm64)
