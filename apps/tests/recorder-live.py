#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise live Application clients with the managed Robot Control executable."""

from contextlib import closing, contextmanager
from importlib.util import module_from_spec, spec_from_file_location
import json
from pathlib import Path
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from uuid import uuid4

from control_fixture import BOOT, ControlSupply, Rig, query, release


def snapshot(page, accept):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        status, body = console_probe.request(page, "GET", "/api/control/observations")
        assert status == 200
        state = json.loads(body)
        if accept(state):
            return state
        time.sleep(.01)
    raise AssertionError(f"Console did not reach expected state: {state}")


def marker(process):
    assert select.select([process.stdout], [], [], 6)[0], "Recorder did not report"
    return json.loads(process.stdout.readline())


@contextmanager
def inspect(socket, errors):
    with subprocess.Popen([recorder, "inspect-live", socket, "3000"],
                          stdout=subprocess.PIPE, stderr=errors, bufsize=0) as process:
        try:
            started = marker(process)
            assert started["tail_coverage"] == "unknown"
            yield process, started["started"]
        finally:
            if process.poll() is None:
                process.terminate()


def receipt(state, number):
    return (state.get("receipt") or {}).get("operation", {}).get("number") == number


def co_run(withdraw, errors):
    with TemporaryDirectory(prefix="m3-recorder-live-") as work, closing(Rig(supply, work, output)) as rig:
        work = Path(work)
        rig.start(observe=True)
        live_socket, receipts_socket = rig.observations, rig.receipts
        console_socket, recorder_socket = (receipts_socket, live_socket) if withdraw else (live_socket, receipts_socket)
        with console_probe.serve(console, work / "unused-task.sock", output, rig.socket, console_socket) as page:
            console_started = snapshot(page, lambda state: state["connected"])["started"]
            with inspect(recorder_socket, errors) as (process, started):
                assert started["binding"] == console_started["binding"]
                assert started["started_at"]["boot"] == console_started["started_at"]["boot"]
                owner = rig.client()
                grant = rig.call(owner, rig.acquire(1))["Granted"]["grant"]
                held = rig.call(owner, rig.submit(1, grant, "HoldAndEnable"))
                held_view = snapshot(page, lambda state: receipt(state, 1))
                assert held_view["receipt"]["outcome"] == held
                if withdraw:
                    rig.revoke(recorder_socket)
                    report = marker(process)["ended"]
                    assert process.wait(timeout=4) == 0
                    assert report["feedback"] == 1 and report["receipts"] == 1

                number = 2**64 - 1
                returned = rig.call(owner, release(number, "Grant", grant))
                evidence = snapshot(page, lambda state: receipt(state, number))
                queried = rig.call(owner, query("Release", number))
                assert returned == queried == evidence["receipt"]["outcome"]
                assert queried["Closed"]["handed_back"] is True
                if not withdraw:
                    assert evidence["feedback"]["transaction"] == held["Submitted"]["transaction"]
                    assert evidence["feedback_fresh"] is True
                    rig.crash()
                    report = marker(process)["ended"]
                    assert process.wait(timeout=4) == 0
                    assert report["feedback"] == 0 and report["receipts"] == 2
                assert report["reason"] == "source_closed" and report["tail_coverage"] == "unknown"
                assert report["last_sequence"] == started["next_sequence"] + 1
                assert rig.writes() == [(42, 2048), (40, 1), (40, 0)]
                return {"recorder_started": started, "recorder_end": report, "console": evidence, "wire": rig.events}


def denied():
    with TemporaryDirectory(prefix="m3-recorder-denied-") as work, closing(Rig(supply, work, output)) as rig:
        rig.start(observe=True, deny=True)
        result = subprocess.run([recorder, "inspect-live", rig.receipts, "3000"],
                                capture_output=True, timeout=6)
        assert result.returncode != 0 and not result.stdout, result
        assert not rig.writes()
        return {"exit": result.returncode, "error": result.stderr.decode()}


def foreign_clock(change_boot):
    offset_s = 3600
    boot = str(uuid4()) if change_boot else BOOT
    with TemporaryDirectory(prefix="m3-recorder-clock-") as work, \
            closing(Rig(supply, work, output, clock_offset=offset_s, boot=boot)) as rig:
        rig.start(observe=True)
        with console_probe.serve(console, Path(work) / "unused-task.sock", output, rig.socket,
                                rig.observations, local_clock=change_boot) as page:
            snapshot(page, lambda state: state["connected"])
            owner = rig.client()
            grant = rig.call(owner, rig.acquire(1))["Granted"]["grant"]
            held = rig.call(owner, rig.submit(1, grant, "HoldAndEnable"))
            view = snapshot(page, lambda state: receipt(state, 1) and state["feedback"] is not None)
            assert view["feedback"]["transaction"] == held["Submitted"]["transaction"]
            assert view["feedback_fresh"] is None
            stamp = view["feedback"]["finished_at"]
            host_time = time.monotonic_ns()
            assert stamp["boot"] == boot and (stamp["ns"] - host_time) > (offset_s - 5) * 10**9
            scene = output / ("different-boot" if change_boot else "same-boot-different-clock")
            scene.mkdir()
            expected = {"binding": view["started"]["binding"], "boot": stamp["boot"], "time": str(stamp["ns"])}
            subprocess.run(
                ["node", Path(__file__).with_name("console-browser.mjs"), chrome, scene, "observation-clock"],
                input=page.address.geturl() + "\n" + json.dumps(expected) + "\n", text=True, check=True, timeout=15,
            )
            assert rig.call(owner, release(2, "Grant", grant))["Closed"]["handed_back"]
            return {"source_clock": stamp, "local_boot": BOOT, "local_time_ns": host_time,
                    "local_clock_option": change_boot, "freshness": view["feedback_fresh"]}


if len(sys.argv) != 10 or sys.argv[-1] not in {"native", "withdraw", "clock"}:
    raise SystemExit("Usage: recorder-live.py CONTROL RECORD DEVICE SDK_PEER RECORDER CONSOLE CHROME EVIDENCE "
                     "(native|withdraw|clock)")
executable, record, device, sdk_peer, recorder, console, chrome, output = map(Path, sys.argv[1:-1])
supply = ControlSupply(executable, record, device, sdk_peer)
mode = sys.argv[-1]

spec = spec_from_file_location("control_console", Path(__file__).with_name("control-console.py"))
console_probe = module_from_spec(spec)
spec.loader.exec_module(console_probe)
output.mkdir()
with (output / "subprocess.stderr").open("w") as errors:
    if mode == "native":
        result = {"observed": co_run(False, errors), "wrong_uid": denied()}
    elif mode == "withdraw":
        result = co_run(True, errors)
    else:
        result = {"same_boot": foreign_clock(False), "different_boot": foreign_clock(True)}
(output / "observations.json").write_text(json.dumps(result, indent=2) + "\n")
