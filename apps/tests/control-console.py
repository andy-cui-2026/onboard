#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Exercise the installed Console against the managed Robot Control executable."""

from contextlib import closing, contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
import re
import select
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from typing import NamedTuple
from urllib.parse import SplitResult, urlsplit

from control_fixture import ControlSupply, Rig, query, release
from control_wire import listen, packet, read_packet


class ConsoleAddress(NamedTuple):
    address: SplitResult
    instance: str

    @property
    def origin(self):
        return self.address.geturl().removesuffix("/")


@contextmanager
def serve(console, runtime_socket, evidence, control_socket=None,
          observation_socket=None, local_clock=True, control_mode="discrete"):
    args = [console, "127.0.0.1:0", runtime_socket, "3000", "--http-workers", "4"]
    if control_socket:
        args += ["--control-idle-ms", "3000",
                 "--control-scope", "joint", control_socket, "fixture-binding", control_mode]
    if observation_socket:
        args += ["--observation-socket", observation_socket]
        if local_clock:
            args += ["--observation-local-max-age-ms", "2500"]
    with (evidence / "console.stderr").open("ab") as errors:
        with subprocess.Popen(args, stdout=subprocess.PIPE, stderr=errors, text=True) as process:
            try:
                assert select.select([process.stdout], [], [], 5)[0], "Console did not listen"
                url = urlsplit(process.stdout.readline().strip())
                assert url.hostname == "127.0.0.1" and url.path == "/" and not url.fragment
                with closing(HTTPConnection(url.netloc, timeout=5)) as connection:
                    connection.request("GET", "/")
                    response = connection.getresponse()
                    assert response.status == 200
                    match = re.search(rb'<meta name="console-instance" content="([0-9a-f]{32})">', response.read())
                    assert match is not None, "Console instance is missing"
                yield ConsoleAddress(url, match.group(1).decode())
            finally:
                process.terminate()
                process.wait(timeout=5)


def request(url, method, path, *, origin=None, headers=None, drop_reply=False,
            session=None, include_instance=True):
    headers = dict(headers or {})
    if include_instance and method in {"POST", "DELETE"}:
        headers.setdefault("X-Console-Instance", url.instance)
    if origin is not None:
        headers["Origin"] = origin
    if session is not None:
        headers["X-Control-Session"] = session
    with closing(HTTPConnection(url.address.netloc, timeout=5)) as connection:
        connection.request(method, path, headers=headers)
        if not drop_reply:
            response = connection.getresponse()
            return response.status, response.read()


def open_session(url, origin):
    deadline = time.monotonic() + 4
    while True:
        status, body = request(url, "POST", "/api/control/session", origin=origin)
        if status == 201:
            return json.loads(body)["session"]
        assert status == 409 and time.monotonic() < deadline, (status, body)
        time.sleep(.02)


def browser(chrome, evidence, url, scenario, number, grant):
    subprocess.run(
        ["node", Path(__file__).with_name("console-browser.mjs"), chrome, evidence,
         scenario, str(number), str(grant)],
        input=url.address.geturl() + "\n", text=True, check=True, timeout=18,
    )


def observation_check(supply, console, chrome, evidence, with_release):
    path = "/api/control/observations"
    with TemporaryDirectory(prefix="m3-console-observations-") as temporary, closing(Rig(supply, temporary, evidence)) as rig:
        rig.start(observe=True)
        observation_socket = rig.observations
        runtime_socket = rig.directory / "unused-task.sock"
        with serve(console, runtime_socket, evidence) as url:
            assert b'id="observation-status"' not in request(url, "GET", "/")[1]
            assert request(url, "GET", path)[0] == 404

        control_socket = rig.socket if with_release else None
        with serve(console, runtime_socket, evidence, control_socket, observation_socket) as url:
            assert request(url, "GET", path)[0] == 200
            assert (b'id="control-release"' in request(url, "GET", "/")[1]) == with_release
            origin = url.origin

            def snapshot():
                status, body = request(url, "GET", path)
                assert status == 200
                return json.loads(body)

            with subprocess.Popen(
                ["node", Path(__file__).with_name("console-browser.mjs"), chrome, evidence, "observations"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
            ) as page:
                def marker(expected):
                    assert select.select([page.stdout], [], [], 9)[0], f"Browser did not reach {expected}"
                    assert page.stdout.readline().decode().strip() == expected

                try:
                    page.stdin.write((url.address.geturl() + "\n").encode())
                    marker("Ready")
                    started = snapshot()
                    assert started["connected"] and started["feedback"] is None
                    owner = rig.client()
                    grant = rig.call(owner, rig.acquire(1))["Granted"]["grant"]
                    submitted = rig.call(owner, rig.submit(1, grant, "HoldAndEnable"))
                    original = 2**64 - 1
                    release_path = f"/api/control/releases/{original}"
                    if with_release:
                        session = open_session(url, origin)
                        status, body = request(url, "POST", f"{release_path}/{grant}",
                                               origin=origin, session=session)
                        assert status == 200
                        assert request(url, "DELETE", "/api/control/session",
                                       origin=origin, session=session)[0] == 204
                        returned = json.loads(body)
                        assert request(url, "GET", release_path) == (200, body)
                    else:
                        assert request(url, "POST", f"{release_path}/{grant}", origin=origin)[0] == 404
                        assert request(url, "GET", release_path)[0] == 404
                        returned = rig.call(owner, release(original, "Grant", grant))
                    assert returned["Closed"]["handed_back"]
                    until = time.monotonic() + 2
                    while time.monotonic() < until:
                        live = snapshot()
                        if (live.get("receipt") or {}).get("operation") == {"kind": "Release", "number": original}:
                            break
                        time.sleep(.01)
                    else:
                        raise AssertionError(f"Missing release observation: {live}")
                    feedback, receipt = live["feedback"], live["receipt"]
                    assert live["feedback_fresh"] and live["last_gap"] is None
                    assert receipt["outcome"] == returned == rig.call(owner, query("Release", original))
                    assert feedback["transaction"] == submitted["Submitted"]["transaction"]
                    assert feedback["samples"][0][:2] == [17, "elbow"]
                    assert not feedback["samples"][0][2]["Measured"]["torque_enabled"]
                    assert rig.writes() == [(42, 2048), (40, 1), (40, 0)]
                    expected = {
                        "binding": live["started"]["binding"], "boot": feedback["finished_at"]["boot"],
                        "generation": str(feedback["transaction"]["generation"]),
                        "time": str(feedback["finished_at"]["ns"]), "release": str(original),
                    }
                    page.stdin.write((json.dumps(expected) + "\n").encode())
                    marker("Stale")
                    stale = snapshot()
                    assert stale["feedback"] == feedback and not stale["feedback_fresh"]
                    rig.crash()
                    marker("Disconnected")
                    disconnected = snapshot()
                    assert disconnected == {"connected": False}
                    rig.start(observe=True)
                    marker("Reconnected")
                    restarted = snapshot()
                    assert restarted["connected"] and restarted["started"] != started["started"]
                    assert restarted["feedback"] is None and restarted["receipt"] is None
                    assert page.wait(timeout=5) == 0
                finally:
                    if page.poll() is None:
                        page.terminate()
        # The idle observation connection must release the provider socket when the Console exits.
        with subprocess.Popen([supply.sdk_peer, "watch", observation_socket],
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0) as next_watch:
            try:
                assert select.select([next_watch.stdout], [], [], 2)[0], "Console left its idle watcher connected"
                assert json.loads(next_watch.stdout.readline())["Started"]["binding"] == "fixture-binding"
            finally:
                next_watch.terminate()
        (evidence / "observations.json").write_text(json.dumps({
            "live": live, "stale": stale, "disconnected": disconnected, "reconnected": restarted,
            "control_wire": rig.events,
        }, indent=2) + "\n")


def corrupt_handoff(upstream, path):
    # Forward complete requests. Alter only the negative handback reply.
    def forward(peer):
        with closing(socket.socket(socket.AF_UNIX)) as provider:
            provider.connect(str(upstream))
            with peer.makefile("rb") as requests, provider.makefile("rb") as outcomes:
                while (request := read_packet(requests)) is not None:
                    provider.sendall(packet(request))
                    reply = read_packet(outcomes)
                    assert reply is not None
                    outcome = json.loads(reply)
                    if isinstance(outcome, dict) and "Closed" in outcome:
                        assert outcome["Closed"]["handed_back"] is False, outcome
                        outcome["Closed"]["handed_back"] = "false"
                        reply = json.dumps(outcome).encode()
                    peer.sendall(packet(reply))
    return listen(path, forward)


def check(supply, console, chrome, evidence):
    prefix = "/api/control/releases/"
    with TemporaryDirectory(prefix="m3-console-control-") as temporary:
        temporary = Path(temporary)
        runtime_socket = temporary / "unused-task.sock"
        with serve(console, runtime_socket, evidence) as url:
            assert b'id="control-release"' not in request(url, "GET", "/")[1]
            assert request(url, "GET", prefix + "1")[0] == 404
        with serve(console, runtime_socket, evidence, temporary / "absent.sock") as url:
            origin = url.origin
            status, body = request(url, "POST", "/api/control/session", origin=origin)
            assert status == 503, (status, body)
            assert json.loads(body)["detail"] == "Could not open the selected control scope on this target."
        with closing(Rig(supply, temporary, evidence)) as rig:
            rig.start()
            with serve(console, runtime_socket, evidence, rig.socket, control_mode="absent") as url:
                origin = url.origin
                status, body = request(url, "POST", "/api/control/session", origin=origin)
                assert status == 503, (status, body)
                assert json.loads(body)["detail"] == "The selected control mode is unavailable on this target."
                assert rig.writes() == []
            with serve(console, runtime_socket, evidence, rig.socket) as url:
                origin = url.origin
                observer = rig.client()

                def activate(number):
                    owner = rig.client()
                    grant = rig.call(owner, rig.acquire(number))["Granted"]
                    held = rig.call(owner, rig.submit(number, grant["grant"], "HoldAndEnable"))
                    assert held["Submitted"]["axes"][0]["adoption"] == "Adopted", held
                    return owner, grant

                first_owner, first = activate(20)
                number = str(2**64 - 1)
                original_path = prefix + number
                release_path = f"{original_path}/{first['grant']}"
                assert request(url, "POST", release_path, origin=origin, include_instance=False)[0] == 409
                assert request(url, "POST", release_path, origin=origin,
                               headers={"X-Console-Instance": "previous-instance"})[0] == 409
                assert request(url, "POST", release_path, origin=origin)[0] == 403
                assert request(url, "POST", release_path, origin="http://untrusted.example")[0] == 403
                assert request(url, "POST", prefix + "18446744073709551616/1", origin=origin)[0] == 400
                assert rig.call(observer, query("Release", int(number))) == "NotFound"
                assert rig.writes() == [(42, 2048), (40, 1)]
                browser(chrome, evidence, url, "control", number, first["grant"])
                browser_receipt = (evidence / "control-release.json").read_bytes()
                assert request(url, "GET", original_path) == (200, browser_receipt)
                assert rig.call(observer, query("Release", int(number))) == json.loads(browser_receipt)
                assert json.loads(browser_receipt)["Closed"]["device_generation"] == first["device_generation"]
                assert rig.writes() == [(42, 2048), (40, 1), (40, 0)]
                first_owner.communicate(timeout=5)

                disconnected, second = activate(21)
                disconnected.stdin.close()
                disconnected.stdin = None
                disconnected.wait(timeout=5)
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    handback = rig.call(observer, query("Acquire", 21))
                    if isinstance(handback, dict) and handback.get("Closed", {}).get("handed_back"):
                        break
                    time.sleep(0.01)
                else:
                    raise AssertionError(f"Disconnected grant did not hand back: {handback}")
                writes = rig.writes()
                assert writes[-1] == (40, 0), writes
                denied = rig.call(observer, rig.submit(30, second["grant"], "HoldAndEnable"))
                assert "Denied" in denied and rig.writes() == writes, denied
                assert handback["Closed"]["device_generation"] == second["device_generation"]

                third_owner, third = activate(22)
                session = open_session(url, origin)
                assert request(url, "POST", "/api/control/session", origin=origin)[0] == 409
                assert request(url, "POST", "/api/control/session/pulse",
                               origin=origin, session="another-browser")[0] == 403
                assert request(url, "POST", f"{prefix}32/{third['grant']}", origin=origin)[0] == 403
                request(url, "POST", f"{prefix}32/{third['grant']}", origin=origin,
                        drop_reply=True, session=session)
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    status, recovered = request(url, "GET", prefix + "32")
                    if status == 429:
                        time.sleep(0.01)
                        continue
                    assert status == 200, (status, recovered)
                    disposition = json.loads(recovered)
                    if isinstance(disposition, dict) and disposition.get("Closed", {}).get("handed_back"):
                        break
                    time.sleep(0.01)
                else:
                    raise AssertionError(f"Original release did not settle: {recovered!r}")
                assert rig.call(observer, query("Release", 32)) == json.loads(recovered)
                assert rig.writes()[-1] == (40, 0)
                third_owner.communicate(timeout=5)
                (evidence / "recovered-release.json").write_bytes(recovered)
                # A browser that loses its connection sends no explicit close or further heartbeat.
                successor = open_session(url, origin)
                assert successor != session
                assert request(url, "POST", f"{prefix}32/{third['grant']}", origin=origin,
                               session=session)[0] == 403
                assert request(url, "GET", prefix + "32") == (200, recovered)
                assert request(url, "DELETE", "/api/control/session",
                               origin=origin, session=successor)[0] == 204

                _, fourth = activate(23)

                rig.moving_after_release = True
                browser(chrome, evidence, url, "control-unconfirmed", 33, fourth["grant"])
                unconfirmed = (evidence / "control-unconfirmed-release.json").read_bytes()
                assert rig.call(observer, query("Release", 33)) == json.loads(unconfirmed)
                assert json.loads(unconfirmed)["Closed"]["handed_back"] is False

            with corrupt_handoff(rig.socket, temporary / "wrong-type.sock") as wrong_type, \
                    serve(console, runtime_socket, evidence, wrong_type) as url:
                browser(chrome, evidence, url, "control-invalid", 33, fourth["grant"])
                assert request(url, "GET", prefix + "33")[0] == 503
                assert rig.call(observer, query("Release", 33)) == json.loads(unconfirmed)
            print(json.dumps({"disconnect": handback, "old_grant_submit": denied, "writes": rig.writes()}))
            (evidence / "control-pty.json").write_text(json.dumps(rig.events, indent=2) + "\n")
            with serve(console, runtime_socket, evidence, rig.socket) as url:
                origin = url.origin
                session = open_session(url, origin)
                rig.crash()
                assert request(url, "POST", "/api/control/session/pulse",
                               origin=origin, session=session)[0] == 503
                assert request(url, "POST", "/api/control/session/pulse",
                               origin=origin, session=session)[0] == 403


def main():
    if len(sys.argv) != 9 or sys.argv[-1] not in {"--release", "--observations"}:
        raise SystemExit("Usage: control-console.py CONTROL RECORD DEVICE SDK_PEER CONSOLE CHROME EVIDENCE "
                         "(--release|--observations)")
    executable, record, device, sdk_peer, console, chrome, evidence = map(Path, sys.argv[1:-1])
    supply = ControlSupply(executable, record, device, sdk_peer)
    evidence.mkdir(exist_ok=False)
    if sys.argv[-1] == "--observations":
        observation_only = evidence / "observation-only"
        observation_only.mkdir()
        observation_check(supply, console, chrome, observation_only, with_release=False)
        observation_check(supply, console, chrome, evidence, with_release=True)
    else:
        check(supply, console, chrome, evidence)


if __name__ == "__main__":
    main()
