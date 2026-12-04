# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Verify the two services in an isolated, installed Board Runtime."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time
import uuid

from tests.support.assembly import run, save


PROVIDERS = ("robot-control", "skill-runtime")
PROPERTIES = (
    "ActiveState", "MainPID", "InvocationID", "ActiveEnterTimestampMonotonic",
    "ExecMainStartTimestampMonotonic", "ExecMainStatus", "Result",
)


def stop_control(systemctl, unit, management, binding, timeout):
    request = management("drain")
    current = management("status")
    assert request["binding"] == current["binding"] == binding
    drained = current["state"] == "Drained"
    if drained:
        run(systemctl, "stop", unit, timeout=timeout + 5)
    return {"drain": request, "status": current, "stop_issued": drained}


def service_roots(manager):
    if manager == "--system":
        return Path("/run"), Path("/var/lib")
    return Path(os.environ["XDG_RUNTIME_DIR"]), Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")


def control_management(command, action, timeout):
    process = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    try:
        report = json.loads(process.stdout)
    except ValueError as error:
        raise RuntimeError(f"Control {action} returned no status (exit {process.returncode}): "
                           f"stdout={process.stdout!r}, stderr={process.stderr!r}") from error
    pending = action == "drain" and report["state"] in ("Draining", "NeedsSettlement")
    assert process.returncode == 0 or pending, process.stderr
    return report


def verify(installation, manifest_sha256, profile_sha256, evidence, sockets, control_probe,
           control_receipt, timeout, state_directories, *, runner=(), manager="--user", users=(None, None),
           groups=(None, None), management=None, provider_ids=PROVIDERS):
    onboard = [*runner, installation / "payload/onboard"]
    identity = json.loads(run(onboard, "inspect", "--installation", installation))
    assert identity["manifest_sha256"] == manifest_sha256
    assert identity["profile_sha256"] == profile_sha256
    assert all(provider in identity["config_sha256"] for provider in provider_ids)
    assert control_receipt.strip()
    save(evidence / "installed-identity.json", identity)

    runtime_root, state_root = service_roots(manager)
    control_socket, skill_socket = sockets
    for endpoint, state in zip(sockets, state_directories, strict=True):
        assert not endpoint.parent.exists() and not endpoint.parent.is_symlink(), endpoint.parent
        for root, directory in ((runtime_root, endpoint.parent), (state_root, state)):
            names = directory.relative_to(root).parts
            assert names and all(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", part) for part in names), directory
            assert directory.resolve() == root.resolve().joinpath(*names), directory
    directories = [path.resolve() for path in (control_socket.parent, skill_socket.parent, *state_directories)]
    for i, directory in enumerate(directories):
        assert all(other != directory and other not in directory.parents and directory not in other.parents
                   for other in directories[i + 1:]), directories

    prefix = f"onboard-board-check-{uuid.uuid4().hex}"
    control, skill = (f"{prefix}-{provider}.service" for provider in provider_ids)
    systemctl = ["systemctl", manager]
    launch = ["systemd-run", manager,
              "--property=Type=notify", "--property=NotifyAccess=main",
              "--property=RuntimeDirectoryPreserve=no",
              "--property=RuntimeDirectoryMode=0750", "--property=UMask=0007",
              "--property=StateDirectoryMode=0700",
              "--property=Restart=no", f"--property=TimeoutStartSec={timeout}"]
    installed = [*onboard, "exec", "--installation", installation,
                 "--manifest-sha256", manifest_sha256, "--profile-sha256", profile_sha256]
    commands = []
    for provider, unit, endpoint, state, user, group in zip(
        provider_ids, (control, skill), sockets, state_directories, users, groups, strict=True,
    ):
        directory = endpoint.parent.relative_to(runtime_root)
        command = [*launch, "--unit", unit, f"--property=RuntimeDirectory={directory}",
                   f"--property=StateDirectory={state.relative_to(state_root)}"]
        if unit == skill:
            command.extend((f"--property=After={control}", f"--property=TimeoutStopSec={timeout}"))
        else:
            command.append("--property=TimeoutStopSec=infinity")
        if user:
            command.append(f"--uid={user}")
        if group:
            command.append(f"--gid={group}")
        command.extend(("--", *(str(value).replace("$", "$$") for value in installed),
                        "--artifact", provider))
        commands.append(command)
    control_start, skill_start = commands

    def installed_management(action):
        provider = installation / "payload" / provider_ids[0]
        config = installation / "config" / f"{provider_ids[0]}.json"
        return control_management([provider, action, "--config", config], action, timeout)

    management = management or installed_management
    report = {"units": {"control": control, "skill": skill},
              "sockets": dict(zip(provider_ids, map(str, sockets), strict=True)),
              "state_directories": dict(zip(provider_ids, map(str, state_directories), strict=True)),
              "control_readback": {}, "phases": {}}
    save(evidence / "service-order.json", report)

    def snapshot(unit):
        values = run(systemctl, "show", f"--property={','.join(PROPERTIES)}", unit)
        return dict(line.split("=", 1) for line in values.splitlines())

    def record(name):
        state = {"control": snapshot(control), "skill": snapshot(skill)}
        report["phases"][name] = state
        save(evidence / "service-order.json", report)
        return state["control"], state["skill"]

    def assert_stable(observed, original):
        assert observed["ActiveState"] == "active", observed
        assert observed["MainPID"] == original["MainPID"], observed
        assert observed["InvocationID"] == original["InvocationID"], observed

    def read_control(phase):
        assert control_socket.is_socket()
        text = run(control_probe, timeout=timeout)
        assert text == control_receipt
        report["control_readback"][phase] = {
            "socket_inode": control_socket.stat().st_ino, "reply": text,
        }
        save(evidence / "service-order.json", report)
        return report["control_readback"][phase]

    ready_binding = None

    def shutdown():
        nonlocal ready_binding
        binding, ready_binding = ready_binding, None
        assert binding is not None
        return stop_control(systemctl, control, management, binding, timeout)

    try:
        run(control_start, timeout=timeout + 5)
        record("control_process_ready")
        standby = management("status")
        report["control_start_status"] = standby
        save(evidence / "service-order.json", report)
        assert standby["state"] == "Standby", standby
        ready_binding = standby["binding"]
        run(skill_start, timeout=timeout + 5)
        first_control, first_skill = record("ready")
        for service in (first_control, first_skill):
            assert service["ActiveState"] == "active" and int(service["MainPID"]) > 0, service
        assert first_control["MainPID"] != first_skill["MainPID"]
        assert (0 < int(first_control["ActiveEnterTimestampMonotonic"])
                <= int(first_skill["ExecMainStartTimestampMonotonic"]))
        assert skill_socket.is_socket()
        original_control = read_control("ready")

        run(control_start, error=control)
        run(skill_start, error=skill)
        current_control, current_skill = record("duplicate_launch_rejected")
        assert_stable(current_control, first_control)
        assert_stable(current_skill, first_skill)

        run(systemctl, "kill", "--kill-who=main", "--signal=SIGKILL", skill)
        deadline = time.monotonic() + timeout
        while snapshot(skill)["ActiveState"] != "failed":
            assert time.monotonic() < deadline, "Skill did not reach the failed state"
            time.sleep(0.05)
        current_control, failed_skill = record("skill_failed")
        assert_stable(current_control, first_control)
        assert failed_skill["ExecMainStatus"] == "9" and failed_skill["Result"] == "signal"
        assert not skill_socket.parent.exists()
        assert state_directories[1].is_dir()
        assert read_control("skill_failed") == original_control

        run(systemctl, "start", skill, timeout=timeout + 5)
        current_control, second_skill = record("skill_restarted")
        assert_stable(current_control, first_control)
        assert second_skill["ActiveState"] == "active" and int(second_skill["MainPID"]) > 0
        assert second_skill["InvocationID"] != first_skill["InvocationID"]
        assert skill_socket.is_socket()
        assert read_control("skill_restarted") == original_control

        run(systemctl, "stop", skill, timeout=timeout + 5)
        current_control, stopped_skill = record("skill_stopped")
        assert_stable(current_control, first_control)
        assert stopped_skill["ActiveState"] == "inactive"
        assert not skill_socket.parent.exists()
        assert read_control("skill_stopped") == original_control
        report["control_shutdown"] = shutdown()
        if not report["control_shutdown"]["stop_issued"]:
            current_control, _ = record("control_settlement_pending")
            assert_stable(current_control, first_control)
            assert read_control("control_settlement_pending") == original_control
            return report
        stopped_control, stopped_skill = record("control_stopped")
        assert stopped_control["ActiveState"] == stopped_skill["ActiveState"] == "inactive"
        assert not control_socket.parent.exists()

        run(control_start, timeout=timeout + 5)
        recovered_control, _ = record("control_restarted")
        assert recovered_control["ActiveState"] == "active"
        assert recovered_control["InvocationID"] != first_control["InvocationID"]
        recovered_status = management("status")
        assert recovered_status["binding"] == standby["binding"] and recovered_status["state"] == "Standby"
        ready_binding = recovered_status["binding"]
        report["control_recovery_status"] = recovered_status
        assert read_control("control_restarted")["reply"] == control_receipt
        report["control_shutdown_after_recovery"] = shutdown()
        assert report["control_shutdown_after_recovery"]["stop_issued"]
        record("control_recovery_stopped")
        assert not control_socket.parent.exists()
        assert all(path.is_dir() for path in state_directories)
    except Exception as error:
        report["failure_cleanup"] = {"original_error": repr(error)}
        raise
    finally:
        cleanup = report.get("failure_cleanup")
        for action in ("stop", "reset-failed"):
            try:
                outcome = subprocess.run([*systemctl, action, skill], capture_output=True,
                                         text=True, timeout=timeout + 5)
                if cleanup is not None:
                    cleanup[f"skill_{action}"] = {"exit": outcome.returncode, "stderr": outcome.stderr}
            except Exception as error:
                if cleanup is None:
                    raise
                cleanup[f"skill_{action}"] = {"error": repr(error)}
        if cleanup is not None:
            try:
                cleanup["control_before"] = snapshot(control)
                if ready_binding is not None and cleanup["control_before"]["ActiveState"] == "active":
                    if cleanup["skill_stop"].get("exit") != 0:
                        skill_state = snapshot(skill)
                        assert skill_state["ActiveState"] in ("inactive", "failed"), skill_state
                    cleanup["control_shutdown"] = shutdown()
            except Exception as error:
                cleanup["control_error"] = repr(error)
            try:
                cleanup["control_after"] = snapshot(control)
            except Exception as error:
                cleanup["control_readback_error"] = repr(error)
            save(evidence / "service-order.json", report)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--installation", type=Path, required=True)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--profile-sha256", required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--system", action="store_true", help="Use the system service manager")
    parser.add_argument("--control-user", help="Robot Control service account with --system")
    parser.add_argument("--skill-user", help="Skill Execution service account with --system")
    parser.add_argument("--control-group", help="Robot Control socket group with --system")
    parser.add_argument("--skill-group", help="Skill Execution socket group with --system")
    parser.add_argument("--control-socket", type=Path, required=True)
    parser.add_argument("--skill-socket", type=Path, required=True)
    parser.add_argument("--control-state-directory", type=Path, required=True)
    parser.add_argument("--skill-state-directory", type=Path, required=True)
    parser.add_argument("--control-receipt", type=Path, required=True,
                        help="Expected exact stdout from the read-only Control command")
    parser.add_argument("--timeout-seconds", type=int, required=True)
    parser.add_argument("--control-probe", nargs=argparse.REMAINDER, required=True,
                        help="Read-only provider command for a retained original operation; put it last")
    args = parser.parse_args()
    if not args.system and any((args.control_user, args.skill_user, args.control_group, args.skill_group)):
        parser.error("Service accounts and groups require --system")
    if not args.control_probe:
        parser.error("A Control readback command is required")
    if args.timeout_seconds < 1:
        parser.error("The service timeout must be positive")
    args.evidence.mkdir()
    result = verify(args.installation.resolve(strict=True), args.manifest_sha256, args.profile_sha256,
                    args.evidence, (args.control_socket, args.skill_socket), args.control_probe,
                    args.control_receipt.read_text(), args.timeout_seconds,
                    (args.control_state_directory, args.skill_state_directory),
                    manager="--system" if args.system else "--user",
                    users=(args.control_user, args.skill_user),
                    groups=(args.control_group, args.skill_group))
    if not result["control_shutdown"]["stop_issued"]:
        parser.exit(2, f"Control settlement is pending; {result['units']['control']} remains running.\n")
