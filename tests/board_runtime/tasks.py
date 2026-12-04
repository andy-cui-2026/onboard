# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise both task progressions and check the bound S2 and Recall receipts."""

import json
from pathlib import Path
import subprocess
from time import monotonic, monotonic_ns, sleep

from tests.support.assembly import save

from .devices import frame


def publish_feedback(fleet, operator, witness_obs, output, number):
    deadline = {"boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                "ns": monotonic_ns() + 5_000_000_000}
    control = fleet.settings["control"]
    binding = control["identity"]
    mode, = (mode["name"] for mode in control["modes"] if mode["scope"] == "joint")
    watch = [operator, "--socket", witness_obs, "watch"]
    with subprocess.Popen(watch, stdout=subprocess.PIPE, bufsize=0) as observer, subprocess.Popen(
        [operator, "--socket", fleet.socket, "session"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    ) as peer:
        try:
            started = frame(observer)["Started"]
            assert started["binding"] == binding
            grant = fleet.call(peer, {"Acquire": {"number": number, "binding": binding, "mode": mode,
                "resources": ["right_elbow_pitch_joint"], "until": deadline}})["Granted"]
            acquired = monotonic_ns()
            receipt = fleet.call(peer, {"Submit": {"number": number, "grant": grant["grant"], "until": grant["until"],
                                                   "command": "HoldAndEnable"}})
            assert receipt["Submitted"]["axes"][0]["adoption"] in {"Adopted", "AlreadySatisfied"}, receipt
            release = fleet.call(peer, {"Release": {"number": number, "target": {"Grant": grant["grant"]}}})
            assert release["Closed"]["handed_back"], release
            feedback = frame(observer)
            assert "Feedback" in feedback, feedback
            save(output / f"s2-feedback-{number}.json",
                            {"receipt": receipt, "release": release, "after_acquire_ns": acquired,
                             "observation_started": started, "feedback": feedback, "before_task_ns": monotonic_ns()})
        finally:
            peer.stdin.close()
            peer.wait(timeout=8)
            observer.terminate()
            observer.wait(timeout=8)


def application_driven(fleet, operator, witness_obs, output, task, application_client):
    out = output / "s2-application-driven"
    out.mkdir()
    native = [application_client, task[1], out]

    def call(*command):
        return json.loads(subprocess.check_output(command, timeout=10))

    subprocess.run([*native, "submission"], check=True, timeout=8)
    receipt = call(*task, "submit", out / "submission.pb", out / "retained-submission.pb")
    save(out / "submission-receipt.json", receipt)
    task_id = receipt["task_id"]
    assert (out / "submission.pb").read_bytes() == (out / "retained-submission.pb").read_bytes()
    admitted = call(*task, "query", str(task_id))
    save(out / "before-start.json", admitted)
    assert admitted["state"] == "Active" and admitted["executions"] == [], admitted
    ids = []
    for step in (0, 1):
        subprocess.run([*native, "start", str(task_id), str(step)], check=True, timeout=8)
        publish_feedback(fleet, operator, witness_obs, output, 701 + step)
        wire = fleet.writes()
        retained = out / f"retained-start-{step}.pb"
        started = call(*task, "start", out / f"start-{step}.pb", retained)
        save(out / f"start-{step}.json", started)
        number = started["execution_id"]
        assert started["step"] == step and started["task_id"] == task_id
        until = monotonic() + 8
        revised = None
        while True:
            original = call(*task, "query-execution", str(number))
            save(out / f"execution-{step}.json", original)
            if original["state"] == "Finished":
                assert revised and original["effective_revision"] == revised["revision"], original
                break
            if original["state"] == "AwaitingChoice" and revised is None:
                event = original["choice"]
                assert event["contract"]["authority"] == "Advancer", event
                save(out / f"choice-event-{step}.json", event)
                subprocess.run([*native, "choice", str(number)], check=True, timeout=8)
                request = out / f"choice-{number}.pb"
                retained_choice = out / f"retained-choice-{number}.pb"
                revised = call(*task, "revise", request, retained_choice)
                save(out / f"choice-receipt-{step}.json", revised)
                assert revised["consumed_event_id"] == event["id"], revised
                assert request.read_bytes() == retained_choice.read_bytes()
                assert call(*task, "recover-revision", retained_choice) == revised
            assert original["state"] in {"Admitted", "Running", "AwaitingChoice"} and monotonic() < until, original
            sleep(.05)
        assert call(*task, "recover-start", retained) == started
        assert fleet.writes() == wire
        ids.append(number)
    final = call(*task, "query", str(task_id))
    assert final["state"] == "Succeeded" and final["executions"] == ids, final
    assert call(*task, "query-submission", out / "submission-id.pb") == final
    save(out / "result.json", final)
    return final


def verify(fleet, board, witness_obs, out, settings, fixture, started, tools, manifest_sha, profile_sha):
    node, ready = started
    task = [board / "payload/onboard-task", settings["socket_path"], "4000"]
    choice = [tools["choice_client"], settings["socket_path"], "0", "choice-executor", fixture]
    operator = tools["board_operator"]
    publish_feedback(fleet, operator, witness_obs, out, 700)
    wire = fleet.writes()
    result = subprocess.run(choice, capture_output=True, timeout=30)
    (out / "s2-choice.stdout").write_bytes(result.stdout)
    (out / "s2-choice.stderr").write_bytes(result.stderr)
    if result.returncode:
        save(out / "s2-failure-readback.json", {f"{verb}:{i}": subprocess.run([*task, verb, str(i)],
             capture_output=True, timeout=10).stdout.decode() for verb, i in (("query", 1), ("query-execution", 1),
                                                                            ("query-execution", 2))})
    result.check_returncode()

    def read_originals(ids):
        return [json.loads(subprocess.check_output([*task, "query-execution", str(i)], timeout=10)) for i in ids]

    executor = read_originals((1, 2))
    assert all(result["state"] == "Finished" and result["effective_revision"] == 2 for result in executor), executor
    assert fleet.writes() == wire
    application = application_driven(fleet, operator, witness_obs, out, task, tools["application_client"])
    ids = [1, 2, *application["executions"]]
    before = read_originals(ids)
    wire = fleet.writes()
    authority = (out / "s2-authority-fixture.log").read_text()
    model = (out / "s2-model-fixture.log").read_text()
    assert authority.count("Recall returned fixture-runbook revision 3") == len(executor), authority
    assert model.count("and Memory revision 3") == len(executor), model
    node.terminate()
    assert node.wait(timeout=8) == 0
    assert not (fixture / "host.sock").exists()
    assert read_originals(ids) == before and fleet.writes() == wire
    save(out / "s2-result.json", {"manifest_sha256": manifest_sha,
                                 "profile_sha256": profile_sha, "ready": ready,
                                 "exit": node.returncode, "original_executions": before, "memory_revision": "3",
                                 "recall_count": len(executor), "readback_without_device_writes": True})
