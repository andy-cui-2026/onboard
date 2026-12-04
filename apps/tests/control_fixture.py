# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Managed Robot Control on an isolated HD1910 PTY, with public SDK peers."""

from contextlib import closing
from hashlib import file_digest
from importlib.util import module_from_spec, spec_from_file_location
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shlex
import socket
import struct
import subprocess
import termios
from threading import Event, Thread
import time
import tomllib
import tty


BOOT = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
# ci/fixtures/hd1910_device.py in the 51d03bd8 corresponding source attachment.
DEVICE_SHA256 = "56d75bae24c91b534a0dd6730a44a3d56b54ba5af145d02a74a60e3e6f68274c"
BINDING = "fixture-binding"


def digest(path):
    with path.open("rb") as source:
        return file_digest(source, "sha256").hexdigest()


def deadline(seconds, boot=BOOT, offset=0):
    return {"boot": boot, "ns": time.monotonic_ns() + int((offset + seconds) * 1e9)}


def duration(ms):
    seconds, rest = divmod(ms, 1000)
    return {"secs": seconds, "nanos": rest * 1_000_000}


def query(kind, number):
    return {"Query": {"kind": kind, "number": number}}


def release(number, target, grant):
    return {"Release": {"number": number, "target": {target: grant}}}


class ControlSupply:
    def __init__(self, executable, record, device, sdk_peer):
        executable, record, device, sdk_peer = [path.resolve(strict=True)
                                                for path in (executable, record, device, sdk_peer)]
        provider = json.loads(record.read_bytes())
        if (provider["repository"], provider["role"], provider["contract_version"], provider["sha256"]) != (
            "mimicverse/onboard-robot-control", "robot-control", "1", digest(executable),
        ):
            raise ValueError("Robot Control build record does not describe the provided executable")
        lock = Path(__file__).with_name("control-sdk-peer") / "Cargo.lock"
        sdk, = [package for package in tomllib.loads(lock.read_text())["package"]
                if package["name"] == "onboard-robot-control-sdk"]
        if (provider["archives"][sdk["name"]]["sha256"] != sdk["checksum"]
                or sdk["checksum"] not in provider["sdk_inputs"]):
            raise ValueError("Robot Control and the SDK peer require the same SDK archive")
        if digest(device) != DEVICE_SHA256:
            raise ValueError("HD1910 device fixture differs from the pinned supply")
        spec = spec_from_file_location("hd1910_device", device)
        self.device = module_from_spec(spec)
        spec.loader.exec_module(self.device)
        self.command = [*shlex.split(os.environ.get("CONTROL_SERVICE_RUNNER", "")), executable]
        self.sdk_peer = sdk_peer
        print(f"Robot Control {provider['source_commit']} and public SDK {sdk['checksum']}", flush=True)
        for path in (executable, record, device, sdk_peer):
            print(f"{digest(path)}  {path}", flush=True)


class Rig:
    def __init__(self, supply, directory, evidence, *, clock_offset=0, boot=BOOT):
        self.supply = supply
        self.directory = Path(directory)
        self.runtime = self.directory / "run"
        self.state = self.directory / "state"
        self.config = self.directory / "control.json"
        self.log = evidence / "control.stderr"
        self.runtime.mkdir()
        self.state.mkdir()
        self.clock_offset = clock_offset
        self.boot = boot
        self.master, self.slave = pty.openpty()
        tty.setraw(self.slave)
        self.registers = {17: supply.device.register_file(17)}
        self.events = []
        self.server = None
        self.clients = []
        self.failure = None
        self.moving_after_release = False
        self.stopping = Event()
        self.receiver = Thread(target=self.exchange)
        self.receiver.start()

    @property
    def socket(self):
        return self.runtime / "control.sock"

    @property
    def observations(self):
        return self.runtime / "observations.sock"

    @property
    def receipts(self):
        return self.runtime / "receipts.sock"

    def exchange(self):
        pending = bytearray()
        try:
            while not self.stopping.is_set():
                if not select.select([self.master], [], [], .02)[0]:
                    continue
                pending.extend(os.read(self.master, 4096))
                while len(pending) >= 4 and len(pending) >= pending[3] + 4:
                    size = pending[3] + 4
                    frame = bytes(pending[:size])
                    del pending[:size]
                    replies, writes = self.supply.device.handle(frame, self.registers)
                    self.events.append({"tx": frame.hex(), "writes": writes})
                    if self.moving_after_release and any(
                        write["register"] == self.supply.device.TORQUE and write["value"] == 0 for write in writes
                    ):
                        struct.pack_into("<H", self.registers[17], self.supply.device.POSITION + 2, 50)
                    for reply in replies:
                        os.write(self.master, reply)
        except (OSError, ValueError) as error:
            self.failure = error

    def profile(self, observe, deny):
        inside_uid = 0 if self.clock_offset else os.getuid()
        observation_uid = inside_uid ^ int(deny)
        return {
            "version": 2,
            "runtime_directory": str(self.runtime), "persistent_directory": str(self.state),
            "sockets": {role: str(self.runtime / f"{role}.sock") for role in
                        ("lock", "control", "skill", "management")} | {"observations": [
                {"path": str(path), "uid": observation_uid, "feedback": feedback,
                 "receipts": True, "capacity": 8, "check_period": duration(10)}
                for path, feedback in ((self.observations, True), (self.receipts, False))
            ] if observe else []},
            "ledger": str(self.state / "control.sqlite"),
            "supervisor_uid": inside_uid,
            "startup_budget": duration(3000), "local_io_budget": duration(2000),
            "shutdown_check_period": duration(10), "max_connections_per_endpoint": 4,
            "hardware": {"handoff_bound": duration(5), "receipt_capacity": 16, "buses": [{
                "endpoint": os.ttyname(self.slave), "baud": 115200, "transfer_timeout": duration(200),
                "read_groups": [{"reply_bound": duration(200), "motors": [{
                    "id": 17, "joint": "elbow", "raw_zero": 2048, "direction": 1,
                    "calibrated_limits_rad": [-1, 1], "control_limits_rad": [-0.5, 0.5],
                    "max_current_counts": 350, "max_speed_counts": 100,
                }]}],
                "write_profile": {"adoption_bound": duration(2), "revoke_readback_bound": duration(40)},
            }]},
            "control": {
                "identity": BINDING, "valid_for": duration(60_000), "reclaim_after": duration(60_000),
                "sources": [{"uid": inside_uid, "identity": "fixture-operator", "generation": 1,
                             "role": "independent", "modes": ["discrete"]}],
                "modes": [{"name": "discrete", "priority": 0, "preempts": [], "scope": "fleet",
                           "synchronized_feedback": False}],
                "observation_readers": 2 if observe else 0,
                "max_grant": duration(20_000), "protection_budget": duration(1000),
                "device": {"max_feedback_age": duration(500), "max_sample_span": duration(200),
                           "adoption_margin": duration(5), "stopped_velocity_rad_per_s": 0.0,
                           "stop_confirmation": {"minimum_duration": duration(1), "max_sample_gap": duration(400)}},
            },
        }

    def start(self, *, observe=False, deny=False):
        profile = self.profile(observe, deny)
        self.config.write_text(json.dumps(profile, indent=2) + "\n")
        command = self.supply.command
        if self.clock_offset:
            boot_file = self.directory / "boot-id"
            boot_file.write_text(self.boot + "\n")
            command = ["unshare", "--user", "--map-root-user", "--mount", "--time", "--fork", "--kill-child",
                       "--propagation", "private", f"--monotonic={self.clock_offset}",
                       "/bin/sh", "-c",
                       'mount --bind "$1" /proc/sys/kernel/random/boot_id && shift && exec "$@"',
                       "sh", boot_file, *command]
        notify_path = self.directory / "notify.sock"
        with closing(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)) as notify, self.log.open("ab") as log:
            notify.bind(str(notify_path))
            notify.settimeout(5)
            env = os.environ | {"NOTIFY_SOCKET": str(notify_path), "RUNTIME_DIRECTORY": str(self.runtime),
                                "STATE_DIRECTORY": str(self.state)}
            self.server = subprocess.Popen([*command, "serve", "--config", self.config], env=env,
                                           stdout=log, stderr=subprocess.STDOUT)
            try:
                assert notify.recv(512).startswith(b"READY=1\nSTATUS=Standby"), self.log
            except TimeoutError as error:
                raise RuntimeError(self.log.read_text()) from error
            finally:
                notify_path.unlink()

    def revoke(self, endpoint):
        result = subprocess.run([*self.supply.command, "revoke-observation", "--config", self.config, endpoint],
                                capture_output=True, text=True, timeout=5, check=True)
        assert json.loads(result.stdout) == {"binding": BINDING, "state": "Controlling"}, result

    def client(self):
        process = subprocess.Popen([self.supply.sdk_peer, "call", self.socket], stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.clients.append(process)
        return process

    def call(self, peer, request):
        peer.stdin.write(json.dumps(request) + "\n")
        peer.stdin.flush()
        assert select.select([peer.stdout], [], [], 4)[0], "SDK peer did not respond"
        response = peer.stdout.readline()
        assert response, peer.stderr.read()
        return json.loads(response)

    def acquire(self, number):
        return {"Acquire": {"number": number, "binding": BINDING, "mode": "discrete", "resources": ["elbow"],
                            "until": deadline(18, self.boot, self.clock_offset)}}

    def submit(self, number, grant, command):
        return {"Submit": {"number": number, "grant": grant, "command": command,
                           "until": deadline(6, self.boot, self.clock_offset)}}

    def writes(self):
        assert self.failure is None, self.failure
        return [(write["register"], write["value"]) for event in self.events for write in event["writes"]]

    def crash(self):
        if self.server is not None and self.server.poll() is None:
            self.server.kill()
            self.server.wait(timeout=5)
        for client in self.clients:
            if client.poll() is None:
                client.kill()
            client.communicate(timeout=5)
        self.clients.clear()
        fcntl.ioctl(self.slave, termios.TIOCNXCL)
        for path in self.runtime.glob("*.sock"):
            if path.is_socket():
                path.unlink()

    def close(self):
        try:
            self.crash()
        finally:
            self.stopping.set()
            self.receiver.join(timeout=3)
            os.close(self.master)
            os.close(self.slave)
        assert not self.receiver.is_alive() and self.failure is None, self.failure
