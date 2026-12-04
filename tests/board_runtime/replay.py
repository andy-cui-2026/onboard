# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Cold-install and exercise one approved ARM64 Board Runtime in an isolated test environment."""

import argparse
from contextlib import ExitStack, closing, contextmanager
from importlib.util import module_from_spec, spec_from_file_location
import json
import os
from pathlib import Path
import pty
import select
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
from time import monotonic, sleep
import tty
from urllib.parse import urlsplit

from tests.support.assembly import archive_installer, install_args, save, sha256

from . import browser, tasks
from .devices import Fleet


FIXTURE_FILES = {
    "qemu", "chrome", "node", "cross_gcc", "camera_fixture", "touch_fixture",
    "hd1910_fixture", "g474_fixture", "s2_authority", "s2_model", "choice_client",
    "application_client", "board_operator", "export_mixed", "export_pose",
}
RECORDER_EXPORT = Path(__file__).resolve().parents[2] / "apps/tests/recorder_export.py"


def read(path):
    return json.loads(path.read_bytes())


def fixed_inputs(args):
    assert sha256(args.inputs) == args.inputs_sha256, "Fixture lock identity differs"
    lock = read(args.inputs)
    assert set(lock) == {"manifest_sha256", "profile_sha256", "sysroot", "files"}
    assert set(lock["files"]) == FIXTURE_FILES
    assert sha256(args.profile) == lock["profile_sha256"], "Approved profile identity differs"
    assert sha256(args.release / "release.json") == lock["manifest_sha256"], "Manifest identity differs"
    files = {}
    for name, approval in lock["files"].items():
        assert set(approval) == {"path", "sha256"}
        path = args.inputs.parent / approval["path"]
        assert sha256(path) == approval["sha256"], f"Fixture identity differs: {name}"
        files[name] = path.absolute()
    sysroot = (args.inputs.parent / lock["sysroot"]).resolve(strict=True)
    assert (sysroot / "lib/ld-linux-aarch64.so.1").is_file()
    lock["sysroot"] = str(sysroot)
    return files, lock


def device_module(root, files, lock, name):
    fixture = root / f"{name}.py"
    shutil.copyfile(files[name], fixture)
    assert sha256(fixture) == lock["files"][name]["sha256"], name
    spec = spec_from_file_location(name, fixture)
    module = module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@contextmanager
def arm_userspace(root, sysroot, files):
    os.environ["QEMU_LD_PREFIX"] = str(sysroot)
    registration = root / "binfmt"
    registration.mkdir()
    subprocess.run(["mount", "-t", "binfmt_misc", "binfmt_misc", registration], check=True)
    magic = r"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\xb7\x00"
    mask = r"\xff\xff\xff\xff\xff\xff\xff\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff"
    entry = registration / "onboard-test-aarch64"
    try:
        (registration / "register").write_text(f":{entry.name}:M::{magic}:{mask}:{files['qemu']}:F")
        yield
    finally:
        if entry.exists():
            entry.write_text("-1")
        subprocess.run(["umount", registration], check=True)


def project_paths(value, original, root):
    if isinstance(value, str) and value.startswith(original + "/"):
        return str(root) + value.removeprefix(original)
    if isinstance(value, list):
        return [project_paths(item, original, root) for item in value]
    if isinstance(value, dict):
        return {key: project_paths(item, original, root) for key, item in value.items()}
    return value


def fixture_argument(argument, values):
    if not isinstance(argument, dict) or "value" not in argument:
        return argument
    return str(values[argument["value"]])


def extract(package, members, name, destination):
    member = members[name]
    with package.extractfile(member.get("path", name)) as source, destination.open("xb") as output:
        shutil.copyfileobj(source, output)
    assert sha256(destination) == member["build"]["sha256"], name


@contextmanager
def service(command, log, *, environment=None, output=False):
    with log.open("wb") as stream, subprocess.Popen(
        command, stdout=subprocess.PIPE if output else stream,
        stderr=stream, env=environment, umask=0o007,
    ) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=12)


def wait_for(process, path, log):
    deadline = monotonic() + 6
    while not path.exists():
        assert process.poll() is None and monotonic() < deadline, log.read_text()
        sleep(.025)


@contextmanager
def notification(path):
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as peer:
        peer.bind(str(path))
        peer.settimeout(12)
        yield peer


def directories(settings):
    return {"RUNTIME_DIRECTORY": settings["runtime_directory"],
            "STATE_DIRECTORY": settings["persistent_directory"]}


@contextmanager
def control(out, board, entry, name, settings):
    endpoint = Path(settings["sockets"]["control"])
    notify_path = Path(settings["runtime_directory"]).parent / f"{name}-notify.sock"
    config = board / f"config/{name}.json"
    log = out / f"control-{name}.stderr"
    env = os.environ | directories(settings) | {"NOTIFY_SOCKET": str(notify_path)}
    with notification(notify_path) as notify, service([*entry, name], log, environment=env, output=True) as process:
        assert select.select([process.stdout], [], [], 15)[0], "No Control readiness"
        line = process.stdout.readline()
        assert line, log.read_text()
        ready = json.loads(line)
        save(out / f"control-{name}.ready.json", ready)
        expected = {"binding": settings["control"]["identity"], "state": "Standby",
                    "configuration_sha256": sha256(config)}
        assert ready == expected, ready
        assert notify.recv(512).startswith(b"READY=1\n")
        try:
            yield process
        finally:
            drained = json.loads(subprocess.check_output(
                [board / "payload" / name, "drain", "--config", config], cwd=board, timeout=10,
            ))
            save(out / f"control-{name}.drained.json", drained)
            assert drained == {"binding": ready["binding"], "state": "Drained"}, drained
            process.terminate()
            assert process.wait(timeout=12) == 0
            assert notify.recv(512).startswith(b"STOPPING=1\n") and not endpoint.exists()


def setup_s2(stack, root, out, release, members, settings, files):
    work = root / "s2"
    work.mkdir(mode=0o700)
    node = work / "fixture-node"
    with tarfile.open(release / "board-runtime.tar") as package:
        extract(package, members, "s2-node", node)
        extract(package, members, "s2-choice-library", work / "library.pb")
    node.chmod(0o700)
    credential = work / "credential"
    credential.write_text("fixture-credential")
    credential.chmod(0o600)

    def endpoint(name, arguments):
        log = out / f"s2-{name}-fixture.log"
        process = stack.enter_context(service([node, files[f"s2_{name}"], *arguments], log))
        address = work / f"{name}.endpoint"
        wait_for(process, address, log)
        url = address.read_text()
        assert urlsplit(url).hostname == "127.0.0.1", url
        return url

    authority = endpoint("authority", [work, "complete"])
    settings["messages_endpoint"] = endpoint("model", ["--model", work, "complete", authority])
    settings["authority_settings"] = {"endpoint": authority}
    return work


def start_s2(stack, root, out, entry, work, socket_path):
    path = root / "s2-notify.sock"
    peer = stack.enter_context(notification(path))
    environment = os.environ | {"NOTIFY_SOCKET": str(path), "RUNTIME_DIRECTORY": str(work)}
    process = stack.enter_context(service([*entry, "s2-node"], out / "s2-host.log", environment=environment))
    ready = peer.recv(1024).decode()
    assert ready.startswith("READY=1") and socket_path.is_socket(), ready
    barrier, descriptors, flags, _ = socket.recv_fds(peer, 1024, 1)
    for descriptor in descriptors:
        os.close(descriptor)
    assert barrier == b"BARRIER=1" and len(descriptors) == 1 and not flags & socket.MSG_CTRUNC, barrier
    return process, ready


def install(root, out, release, profile):
    boot = archive_installer(root, release=release)
    board = root / "board"
    command = [boot, *install_args(root, board, profile=profile, release=release)]
    received = subprocess.check_output(command, timeout=60)
    onboard = board / "payload/onboard"
    assert received == subprocess.check_output([onboard, "inspect", "--installation", board], timeout=60)
    (out / "install-receipt.json").write_bytes(received)
    entry = [onboard, "exec", "--installation", board,
             "--manifest-sha256", sha256(release / "release.json"), "--profile-sha256", sha256(profile), "--artifact"]
    return board, entry, command


def media(stack, root, out, entry, instances, files, values):
    libraries = {}
    for name in ("camera", "touch"):
        library = root / f"{name}.so"
        subprocess.run([files["cross_gcc"], "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                        "-o", library, files[f"{name}_fixture"], "-ldl"], check=True)
        libraries[name] = library
    left = None
    for instance, config in instances.items():
        args = [fixture_argument(argument, values) for argument in config["arguments"]]
        endpoint = Path(args[args.index("--socket") + 1])
        assert endpoint.is_relative_to(root)
        endpoint.parent.mkdir(parents=True)
        env = {}
        if args[0] == "serve":
            assert args[args.index("--video-node") + 1] == "/dev/null"
            env = {"QEMU_SET_ENV": f"LD_PRELOAD={libraries['camera']}", "CAMERA_FIXTURE_CONTINUOUS": "1"}
            if "--tactile-side" in args:
                usb = endpoint.parent / "usb-camera"
                interface = usb / "interface"
                interface.mkdir(parents=True)
                for folder, kind in ((usb, "usb_device"), (interface, "usb_interface")):
                    (folder / "subsystem").symlink_to("/sys/bus/usb")
                    (folder / "uevent").write_text(f"DEVTYPE={kind}\n")
                for field, flag in (("idVendor", "--usb-vid"), ("idProduct", "--usb-pid"), ("serial", "--usb-serial")):
                    value = args[args.index(flag) + 1]
                    (usb / field).write_text((value if field == "serial" else f"{int(value):04x}") + "\n")
                env["CAMERA_FIXTURE_USB_DEVICE"] = str(interface)
            else:
                assert args[args.index("--media-node") + 1] == "/dev/null"
        elif args[0] == "pressure":
            device = Path(args[args.index("--iio-directory") + 1])
            assert device.is_relative_to(root)
            device.mkdir(parents=True)
            label = args[args.index("--calibration-iio-name") + 1]
            node = args[args.index("--calibration-of-node") + 1]
            driver = args[args.index("--calibration-driver") + 1]
            (device.parent / "uevent").write_text(f"OF_FULLNAME={node}\nDRIVER={driver}\n")
            for field, value in (("name", label), ("in_voltage0_raw", "40"), ("in_voltage0_scale", "0.25")):
                (device / field).write_text(value + "\n")
        else:
            assert args[args.index("--evdev") + 1] == "/dev/null"
            bus, address = (int(args[args.index(flag) + 1]) for flag in ("--i2c-bus", "--i2c-address"))
            i2c_device = root / f"i2c-{bus}" / f"{bus}-{address:04x}"
            device = i2c_device / "input"
            device.mkdir(parents=True)
            of_node = root / "device-tree" / f"touchkey@{address:x}"
            of_node.mkdir(parents=True)
            (i2c_device / "of_node").symlink_to(of_node)
            (of_node / "linux,keycodes").write_bytes(struct.pack(">12I", 11, 2, 3, 4, 5, 6, 7, 8, 9, 10, 30, 48))
            env = {"QEMU_SET_ENV": f"LD_PRELOAD={libraries['touch']}", "TACTILE_FIXTURE_DEVICE": str(device)}
        log = out / f"{instance}.log"
        process = stack.enter_context(service([*entry, instance], log, environment=os.environ | env))
        if "--tactile-side" in args and args[args.index("--tactile-side") + 1] == "left":
            assert left is None
            left = process
        wait_for(process, endpoint, log)
    assert left is not None
    return left


def web(stack, root, out, entry, instances, files, values, fleet, gimbal_socket, gimbal_events, recordings, network_pid):
    left = media(stack, root, out, entry, instances, files, values)
    console = stack.enter_context(service([*entry, "onboard-console"], out / "console.log", output=True))
    assert select.select([console.stdout], [], [], 10)[0], "Console did not print its URL"
    printed_url = console.stdout.readline().decode().strip()
    url = urlsplit(printed_url)
    origin = f"{url.scheme}://{url.netloc}"
    assert url.scheme in {"http", "https"} and url.hostname == "192.0.2.1"
    assert printed_url in {origin, origin + "/"}
    page = ["nsenter", "-t", network_pid, "-n", sys.executable, "-B", "-m", "tests.board_runtime.page", out]
    first = subprocess.check_output(page, input=origin + "\n", text=True, timeout=18)
    witness = Path(fleet.settings["runtime_directory"]) / "witness.sock"
    browser.verify(origin, out, files["board_operator"], fleet, gimbal_socket, gimbal_events,
                   witness, recordings, files["node"], files["chrome"], network_pid)
    subprocess.run([*page, "before-stop"], input=origin + "\n", text=True, timeout=18, check=True)
    left.terminate()
    left.wait(timeout=6)
    continued = subprocess.check_output([*page, "left-stopped"], input=origin + "\n", text=True, timeout=18)
    save(out / "console-same-page.json", {"first": json.loads(first), "continued": json.loads(continued), "origin": origin})
    return origin


def replay(args, out, root, files, lock):
    archive = args.release / "board-runtime.tar"
    manifest = read(args.release / "release.json")
    assert sha256(archive) == manifest["archive_sha256"]
    members = {item["id"]: item for item in manifest["release"]["board_runtime"]["artifacts"]}
    profile = read(args.profile)
    skill_template = next(item for item in profile["inputs"] if item["artifact"] == "skill-runtime")
    original = Path(skill_template["config"]["settings"]["database_path"]).parents[1]
    assert original.is_absolute() and len(original.parts) > 2
    profile = project_paths(profile, str(original), root)
    inputs = {item["artifact"]: item for item in profile["inputs"]}
    values = profile.get("values", {})
    out.mkdir()
    save(out / "fixed-inputs.json", lock)

    def settings(name):
        return inputs[name]["config"]["settings"]

    s2 = settings("s2-node")
    recorder_args = inputs["onboard-recorder"]["arguments"]

    hd1910 = device_module(root, files, lock, "hd1910_fixture")
    g474 = device_module(root, files, lock, "g474_fixture")
    with ExitStack() as stack:
        stack.enter_context(arm_userspace(root, Path(lock["sysroot"]), files))
        master, slave = pty.openpty()
        stack.callback(os.close, master)
        stack.callback(os.close, slave)
        tty.setraw(slave)
        endpoint = os.ttyname(slave)
        bus, = settings("robot-control")["hardware"]["buses"]
        bus["endpoint"] = endpoint
        work = setup_s2(stack, root, out, args.release, members, s2, files)
        selected = save(out / "profile.json", profile)
        board, entry, command = install(root, out, args.release, selected)
        save(out / "commands.json", {"install": list(map(str, command)), "launch_prefix": list(map(str, entry))})
        resolved = {}
        for name in ("robot-control", "gimbal-control", "skill-runtime", "s2-node"):
            configuration = board / f"config/{name}.json"
            shutil.copyfile(configuration, out / f"resolved-{name}.json")
            resolved[name] = read(configuration)
        fleet_config, gimbal_config = resolved["robot-control"], resolved["gimbal-control"]
        skill, s2 = resolved["skill-runtime"], resolved["s2-node"]
        task_socket, s2_socket = (Path(item["socket_path"]) for item in (skill, s2))
        assert s2_socket.parent == work and Path(s2["credential_file"]) == work / "credential"
        recordings = Path(fixture_argument(recorder_args[2], values))
        for path in (recordings, *(Path(path) for item in (fleet_config, gimbal_config)
                                   for path in directories(item).values()),
                     task_socket.parent, Path(skill["database_path"]).parent):
            assert path.is_relative_to(root)
            path.mkdir(parents=True)
        verified_bus, = fleet_config["hardware"]["buses"]
        assert verified_bus["endpoint"] == endpoint
        fleet = stack.enter_context(closing(Fleet(fleet_config, hd1910, master)))
        gimbal_endpoint = Path(gimbal_config["hardware"]["endpoint"])
        assert gimbal_endpoint.is_relative_to(root)
        cdc = stack.enter_context(closing(g474.Cdc(
            gimbal_endpoint.parent, endpoint=gimbal_endpoint,
            firmware=gimbal_config["hardware"]["firmware"],
        )))
        gimbal_socket = Path(gimbal_config["sockets"]["control"])
        control_processes = [
            stack.enter_context(control(out, board, entry, name, settings))
            for name, settings in (("robot-control", fleet_config), ("gimbal-control", gimbal_config))
        ]
        started = start_s2(stack, root, out, entry, work, s2_socket)
        notify_path = root / "skill-notify.sock"
        notify = stack.enter_context(notification(notify_path))
        env = os.environ | {"NOTIFY_SOCKET": str(notify_path),
                            "RUNTIME_DIRECTORY": str(Path(skill["socket_path"]).parent),
                            "STATE_DIRECTORY": str(Path(skill["database_path"]).parent)}
        runtime = stack.enter_context(service([*entry, "skill-runtime"], out / "skill.log", environment=env))
        ready = notify.recv(1024).decode()
        assert ready.startswith("READY=1") and Path(skill["socket_path"]).is_socket(), ready
        recorder = stack.enter_context(service([*entry, "onboard-recorder"], out / "recorder.log"))
        wait_for(recorder, Path(fixture_argument(recorder_args[1], values)), out / "recorder.log")
        preflight = subprocess.check_output([board / "payload/onboard-task", skill["socket_path"],
                                             "5000", "preflight", "0"], timeout=10)
        (out / "task-preflight.json").write_bytes(preflight)
        witness = Path(fleet_config["runtime_directory"]) / "witness.sock"
        tasks.verify(fleet, board, witness, out, skill, work, started, files, lock["manifest_sha256"], sha256(selected))
        with ExitStack() as media_stack:
            origin = web(media_stack, root, out, entry, profile["media"], files, values, fleet,
                         gimbal_socket, cdc.events, recordings, args.browser_network_pid)
        assert all(process.poll() is None for process in (runtime, recorder, *control_processes))
        export = out / "recorder-export"
        export.mkdir()
        for key, name in (("export_mixed", "mixed.mcap"), ("export_pose", "pose.mcap")):
            shutil.copyfile(files[key], export / name)
        with (export / "run.log").open("wb") as log:
            subprocess.run([sys.executable, "-B", RECORDER_EXPORT, board / "payload/onboard-recorder", export],
                           check=True, timeout=65, stdout=log, stderr=subprocess.STDOUT)
        runtime.terminate()
        assert runtime.wait(timeout=10) == 0
        stopped = notify.recv(1024).decode()
        assert stopped.startswith("STOPPING=1") and not Path(skill["socket_path"]).exists(), stopped
        save(out / "result.json", {"manifest_sha256": lock["manifest_sha256"], "profile_sha256": sha256(selected),
                                   "console_origin": origin, "skill_ready": ready, "skill_stopped": stopped})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("release", "profile", "inputs", "output"):
        parser.add_argument(f"--{name}", type=lambda path: Path(path).absolute(), required=True)
    parser.add_argument("--inputs-sha256", required=True)
    parser.add_argument("--browser-network-pid", required=True)
    args = parser.parse_args()
    assert Path("/proc/self/uid_map").read_text().split()[-1:] == ["1"], "Use the isolated replay launcher"
    files, lock = fixed_inputs(args)
    with TemporaryDirectory(prefix="onboard-board-") as temporary:
        replay(args, args.output, Path(temporary), files, lock)


if __name__ == "__main__":
    main()
