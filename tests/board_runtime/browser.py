# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise controls and teaching from the same installed page used for media."""

from contextlib import ExitStack
import json
from pathlib import Path
import select
import shutil
import struct
import subprocess
from time import monotonic, sleep

from .devices import frame, query

BROWSER_PROBE = Path(__file__).resolve().parents[2] / "apps/tests/console-browser.mjs"


def verify(origin, out, operator, fleet, gimbal_socket, gimbal_events, witness_obs, recordings, node, chrome, network_pid):

    protocol = fleet.protocol

    def read_line(process, description):
        assert select.select([process.stdout], [], [], 18)[0], description
        value = process.stdout.readline().decode().strip()
        assert value, description
        return value

    def stop(process):
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)

    def spawn(stack, command, *, stderr=subprocess.PIPE):
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, bufsize=0)
        stack.callback(stop, process)
        return process

    def task(stack, endpoint, mode):
        return spawn(stack, [operator, "--socket", endpoint, mode])

    def call(client, request):
        client.stdin.write(json.dumps(request).encode() + b"\n")
        return json.loads(read_line(client, "Board Control original response"))

    def await_teaching(watch):
        cutoff = monotonic() + 10
        while monotonic() < cutoff:
            event = frame(watch)
            if "TeachingFeedback" in event or "TeachingEnded" in event:
                return event
        raise AssertionError("Teaching observation unavailable")

    def follow(_, writes):
        for write in writes:
            if write["register"] == protocol.GOAL:
                struct.pack_into("<H", fleet.registers[17], protocol.POSITION, write["value"])
        return False

    with ExitStack() as scope:
        watch = task(scope, witness_obs, "watch")
        assert frame(watch)["Started"]["binding"] == fleet.settings["control"]["identity"]
        log = scope.enter_context((out / "browser.log").open("w"))
        browser = spawn(scope, ["nsenter", "-t", network_pid, "-n", node, BROWSER_PROBE, chrome, out, "board"], stderr=log)
        browser.stdin.write(origin.encode() + b"\n")
        with (out / "browser-stages.log").open("w") as stages:
            while True:
                stage = read_line(browser, "Chrome teaching grant")
                print(stage, file=stages, flush=True)
                if stage.startswith("Teaching grant "):
                    break
            grant = int(stage.split()[-1])
            first = await_teaching(watch)["TeachingFeedback"]
            struct.pack_into("<H", fleet.registers[17], protocol.POSITION, 2112)
            second = await_teaching(watch)["TeachingFeedback"]
            samples = [first, second]
            assert [item["sample_index"] for item in samples] == [0, 1]
            assert all(item["grant"] == grant for item in samples)
            struct.pack_into("<H", fleet.registers[17], protocol.POSITION, 2048)
            fleet.trigger = follow
            browser.stdin.write(b"Teaching samples observed\n")
            while "TeachingFeedback" in (event := await_teaching(watch)):
                sample = event["TeachingFeedback"]
                assert sample["grant"] == grant and sample["sample_index"] == len(samples), sample
                samples.append(sample)
            ended = event["TeachingEnded"]
            assert ended["grant"] == grant and ended["binding"] == first["binding"], ended
            assert ended["required_samples"] == len(samples), ended
            browser.stdin.write(f"{ended['required_samples']}\n".encode())
            stage = read_line(browser, "Chrome Playback schedule")
            print(stage, file=stages, flush=True)
            assert stage.startswith("Playback scheduled "), stage

        original = task(scope, fleet.socket, "session")
        playback = json.loads((out / "teaching-workflow.json").read_bytes())
        submitted = int(playback["submit"])
        scheduled = playback["scheduled"]
        transaction = scheduled["Scheduled"]["first"]
        for field in ("generation", "request"):
            transaction[field] = int(transaction[field])
        assert call(original, query("Submit", submitted)) == scheduled
        cutoff = monotonic() + 12
        while True:
            final = call(original, query("Acquire", submitted - 2))
            if isinstance(final, dict) and final.get("Closed", {}).get("handed_back"):
                break
            assert monotonic() < cutoff, final
            sleep(.04)
        browser.stdin.write(b"Playback settled\n")
        assert browser.wait(timeout=10) == 0, (out / "browser.log").read_text()
        receipts = [call(original, query({"Slot": index}, submitted))
                    for index in range(scheduled["Scheduled"]["slots"])]
        assert all(receipt["Submitted"]["axes"][0]["adoption"] in {"Adopted", "AlreadySatisfied"}
                   for receipt in receipts), receipts
        jog = json.loads((out / "jog.json").read_bytes())
        joint = call(original, query("Submit", int(jog["operation"])))
        assert joint["Submitted"]["axes"][0]["axis"] == 17
        assert call(original, query("Acquire", int(jog["acquire"])))["Closed"]["handed_back"]
        gimbal_original = task(scope, gimbal_socket, "session")
        gimbal_closed = call(gimbal_original, query("Release", 41))
        gimbal_browser = json.loads((out / "gimbal.json").read_bytes())
        assert json.loads(gimbal_browser["release"]) == gimbal_closed
        assert gimbal_closed["Closed"]["handed_back"]
        assert (protocol.TORQUE, 0) in fleet.writes()
        result = {"jog": joint, "playback": scheduled, "playback_slots": receipts, "playback_handback": final,
                  "gimbal_handback": gimbal_closed, "teaching_samples": samples, "teaching_end": ended,
                  "fleet_wire": fleet.events, "gimbal_wire": gimbal_events}
        (out / "browser-originals.json").write_text(json.dumps(result, indent=2) + "\n")
        shutil.copytree(recordings, out / "recorded-teaching")
