# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Launch Onboard in MuJoCo and open its Web Console."""

import argparse
from contextlib import ExitStack, contextmanager
from copy import deepcopy
import fcntl
from hashlib import sha256
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from uuid import uuid4


CHECKOUT = Path(__file__).resolve().parents[1]
if not __package__:
    sys.path.insert(0, str(CHECKOUT))

from simulation.camera_identity import CAMERA_EXECUTABLE, stage_camera_executable
from simulation.control_supply import PYTHON_DIRECTORY, stage_installed_control_runtime


PACKAGED = Path(__file__).suffix == ".pyc"
if PACKAGED:
    sys.path.insert(0, str(CHECKOUT / PYTHON_DIRECTORY))


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")
    return path


def validate_skill_profile(skill):
    if not isinstance(skill, dict):
        raise ValueError("Invalid simulation Skill configuration")
    if {"bounded_simulation", "bounded_motion_window"} & skill.keys():
        raise ValueError("The Simulation Profile cannot supply a bounded motion authorization")
    if any("locomotion_session" in method for method in skill.get("task_methods", ())):
        raise ValueError("Simulation Task methods must use independent motion actions")


def resolve_profile_paths(profile, directory):
    skill = profile.get("skill")
    if skill is None and "operator_joint" not in profile:
        raise ValueError("The simulation Profile requires a Skill configuration or single-motor control")
    if skill is not None:
        validate_skill_profile(skill)

    def resolve(value):
        path = Path(value)
        if path.is_absolute():
            return value
        if not path.parts or ".." in path.parts:
            raise ValueError("Invalid Profile-relative path")
        path = (directory / path).resolve()
        if not path.is_relative_to(directory):
            raise ValueError("Profile-relative path resolves outside the Profile directory")
        return str(path)

    profile["executables"] = {name: resolve(value) for name, value in profile["executables"].items()}
    profile["payload"]["directory"] = resolve(profile["payload"]["directory"])
    for field in ("runtime_directory", "state_directory"):
        profile[field] = resolve(profile[field])
    if skill is not None:
        library = skill["library"]
        library["manifest"] = resolve(library["manifest"])
        for entry in library["entries"]:
            for field in ("artifact", "verification"):
                entry[field] = resolve(entry[field])
    return profile


def load_profile(path):
    requested = Path(os.path.abspath(path))
    expected = None
    if (PACKAGED and requested.parts[-4:-2] == ("payload", "start-profiles")
            and requested.name == "profile.json" and requested.parents[3].resolve() == CHECKOUT):
        # Resolve installation aliases without following links within the profile member.
        member = Path(*requested.parts[-4:])
        for line in (CHECKOUT / "SHA256SUMS").read_text(encoding="utf-8").splitlines():
            digest, _, name = line.partition("  ")
            if name == member.as_posix():
                expected = digest
                break
    resolved = path.resolve(strict=True)
    if expected is not None and resolved != CHECKOUT / member:
        raise ValueError("Bundled Simulation Profile cannot use a symbolic link")
    data = resolved.read_bytes()
    if expected is not None and expected != sha256(data).hexdigest():
        raise ValueError("Bundled Simulation Profile SHA-256 differs")
    return resolve_profile_paths(json.loads(data), CHECKOUT if expected is not None else resolved.parent)


def is_linux_x86_64_elf(data):
    return (data.startswith(b"\x7fELF\x02\x01\x01") and len(data) >= 64
            and struct.unpack_from("<H", data, 18)[0] == 62)


def milliseconds(value):
    if type(value) is not int or value <= 0:
        raise ValueError("A launch timeout must be positive")
    return value / 1000


def address(port):
    if type(port) is not int or not 0 < port < 65536:
        raise ValueError("A simulation listener requires a fixed TCP port")
    return f"127.0.0.1:{port}"


def desktop_browser(profile):
    if "browser" not in profile:
        return None
    command = profile["browser"]
    if (not isinstance(command, list) or not command
            or any(not isinstance(arg, str) or not arg or "\0" in arg for arg in command)
            or not Path(command[0]).is_absolute()):
        raise ValueError("The Simulation Profile requires an absolute desktop browser command")
    return command


def console_media_arguments(groups):
    sizes = {"--camera-preview": 5, "--tactile-preview": 5,
             "--tactile-state": 6, "--tactile-electrode": 4}
    if not isinstance(groups, list):
        raise ValueError("Console media must be a list of sensor argument groups")
    arguments = []
    for group in groups:
        if (not isinstance(group, list) or not group or not all(isinstance(arg, str) for arg in group)
                or sizes.get(group[0]) != len(group)):
            raise ValueError("Invalid Console sensor argument group")
        arguments.extend(group)
    return arguments


def cpu_placement(profile, allowed):
    if "cpu_affinity" not in profile:
        return None
    placement = profile["cpu_affinity"]
    if not isinstance(placement, dict) or set(placement) != {"control", "services"}:
        raise ValueError("CPU affinity requires control and services CPU lists")

    def mask(name):
        cpus = placement[name]
        if not isinstance(cpus, list) or not cpus or any(type(cpu) is not int for cpu in cpus):
            raise ValueError(f"CPU affinity {name} must be a nonempty integer list")
        selected = set(cpus)
        if len(selected) != len(cpus) or not selected <= allowed:
            raise ValueError(f"CPU affinity {name} must contain distinct CPUs allowed to the launcher")
        return selected

    control, services = mask("control"), mask("services")
    if control & services:
        raise ValueError("Control and services CPU affinity must be disjoint")
    taskset = shutil.which("taskset")
    if taskset is None:
        raise ValueError("CPU affinity requires the Linux taskset utility")
    return str(Path(taskset).resolve(strict=True)), control, services


def project_joint_observations(profile, skill, control, paths, run_binding, uid, joints):
    sources = skill.get("observation_sources", {})
    settings = profile.get("control_observation")
    if settings is None and not sources:
        return {}
    if settings is None or not sources or set(settings) != {"capacity", "check_period"}:
        raise ValueError("Simulation joint observations require Control observation settings")
    if len(sources) > control["max_connections_per_endpoint"]:
        raise ValueError("Simulation joint observation demand exceeds Control endpoint capacity")

    socket_path = str(Path(paths["skill"]).with_name("observation.sock"))
    axis_ids = {joint["name"]: joint["id"] for joint in joints}
    result = {}
    for name, source in sources.items():
        if (source.get("kind") != "robot_control_joint"
                or {"axis", "socket_path", "run_binding"} & source.keys()
                or source.get("joint") not in axis_ids):
            raise ValueError(f"Invalid simulation joint observation source: {name}")
        result[name] = source | {"axis": axis_ids[source["joint"]], "socket_path": socket_path,
                                 "run_binding": run_binding}
    paths["observations"].append(settings | {
        "path": socket_path, "uid": uid, "feedback": True, "receipts": False,
    })
    control["control"]["observation_readers"] = len(result)
    return result


def head_asset(profile):
    operator = profile.get("operator_joint", {})
    if not isinstance(operator, dict):
        raise ValueError("Invalid simulation operator joint settings")
    legacy = operator.get("head_axes")
    selected = profile.get("head_axes", legacy)
    if selected is not None and (not isinstance(selected, str) or not selected):
        raise ValueError("Simulation head axes require a staged payload member")
    if legacy is not None and selected != legacy:
        raise ValueError("The single-motor head axes differ from the simulation head axes")
    return selected


def project(profile, run, state, uid, observer_cpus=None, *, robot_preview=None, enable_skill=True):
    control = deepcopy(profile["control"])
    skill = deepcopy(profile["skill"]) if enable_skill else None
    hardware = control["hardware"]
    hardware["observer_cpus"] = observer_cpus
    if {"scene", "head_axes"} & hardware.keys() or not isinstance(hardware["scenario"], dict):
        raise ValueError("A simulation requires the staged scene and an explicit physical scenario")
    scene_path = Path(profile["scene"])
    scene_name = scene_path.relative_to("payload").as_posix()
    scene_digest = profile["payload"]["sha256"][scene_name]
    hardware["scene"] = {"path": scene_path.as_posix(), "sha256": scene_digest}
    configured_modes = control["control"]["modes"]
    modes = {configured["name"]: configured for configured in configured_modes}
    if not modes or len(modes) != len(configured_modes):
        raise ValueError("The simulation Profile requires distinct Control modes")
    if "initial_pose" in hardware or "initial_pose" not in profile:
        raise ValueError("The simulation requires one top-level frozen initial pose")
    initial_path = Path(profile["initial_pose"])
    initial_digest = profile["payload"]["sha256"][initial_path.relative_to("payload").as_posix()]
    hardware["initial_pose"] = {"path": initial_path.as_posix(), "sha256": initial_digest}
    runtime_control = run / "control"
    runtime_skill = run / "skill"
    paths = {
        "lock": str(runtime_control / "lock"),
        "control": str(runtime_control / "control.sock"),
        "skill": str(runtime_control / "skill.sock"),
        "management": str(runtime_control / "manage.sock"),
        "observations": [],
    }
    control.update(
        sockets=paths,
        runtime_directory=str(runtime_control),
        persistent_directory=str(state / "control"),
        ledger=str(state / "control" / "originals.sqlite"),
        supervisor_uid=os.getuid(),
    )
    profile_binding = control["control"]["identity"]
    if not isinstance(profile_binding, str) or not profile_binding.strip():
        raise ValueError("The Simulation Profile requires a Control binding identity")
    # Each launch opens a new device. The Control ledger uses this binding to
    # distinguish historical grants from grants belonging to the new world.
    run_binding = f"{profile_binding}/{uuid4()}"
    control["control"]["identity"] = run_binding
    scene_inputs = [scene_digest, initial_digest, hardware["scenario"]]
    if head := head_asset(profile):
        path = Path(head)
        digest = profile["payload"]["sha256"][path.relative_to("payload").as_posix()]
        hardware["head_axes"] = {"path": path.as_posix(), "sha256": digest}
        scene_inputs.append({"head_axes_sha256": digest})
    if robot_preview is not None:
        scene, console_uid = robot_preview
        hardware["robot_pose"] = {
            "socket_path": str(runtime_control / "snapshots.sock"),
            "reader_uid": console_uid,
        }
        joints = [axis["name"] for axis in hardware["joints"]]
        if "head_axes" in hardware:
            joints.extend(scene.simulation.get("gimbal_joints", ()))
        write_json(run / "robot-preview.json", scene.preview_manifest("payload/scene", run_binding, joints))
    if skill is None:
        binding = control["control"]
        binding["modes"] = [modes[profile["operator_joint"]["mode"]]]
        binding["sources"] = []
        binding["device"].pop("policy_setup", None)
        binding["device"]["locomotion_session"] = False
        hardware.pop("motion", None)
        hardware["scenario"].pop("mode_actuation", None)
        return control, None, []

    actions, bindings, motion_bindings = project_motion_actions(profile, skill, modes, run_binding)
    if "head_axes" in hardware:
        for motion in bindings.values():
            mode = modes[motion["mode"]]
            scope = {"joints": {"resources": motion["resources"]}}
            if mode["scope"] not in ("fleet", scope):
                raise ValueError("Simulation locomotion requires the frozen body joint order")
            mode["scope"] = scope
    control["control"]["sources"] = [profile["control_source"] | {
        "uid": uid, "role": "skill_runtime",
        "modes": sorted({binding["mode"] for binding in bindings.values()}),
    }]
    observations = project_joint_observations(profile, skill, control, paths, run_binding,
                                             uid, hardware["joints"])
    sources = {binding["source"] for binding in motion_bindings.values()}
    if sources.intersection(observations):
        raise ValueError("Motion and joint observations require distinct evidence source names")
    motion = profile["motion"]
    ground = motion.get("transition_ground_geom")
    needs_ground = any(binding["kind"] == "transition" for binding in motion_bindings.values())
    if needs_ground and (not isinstance(ground, str) or not ground.strip()):
        raise ValueError("Transition evidence requires a scene ground plane geometry")
    if needs_ground:
        scene_inputs.append(ground)
    calibration_digest = sha256(json.dumps(scene_inputs, sort_keys=True,
                                           separators=(",", ":"), allow_nan=False).encode()).hexdigest()
    basis = {
        key: motion[key] for key in ("machine", "reference_frame", "reference_point", "calibration_version")
    }
    motion_path = str(runtime_control / "motion.sock")
    io_timeout = skill["limits"]["io_timeout_ms"]
    milliseconds(io_timeout)
    hardware["motion"] = basis | {
        "socket_path": motion_path, "client_uid": uid, "run_binding": run_binding,
        "bindings": motion_bindings, "max_age_ms": motion["max_age_ms"],
        "calibration_sha256": calibration_digest,
        "io_timeout": {"secs": io_timeout // 1000, "nanos": (io_timeout % 1000) * 1_000_000},
    }
    if needs_ground:
        hardware["motion"]["transition_ground_geom"] = ground
    skill.update(
        socket_path=str(runtime_skill / "task.sock"),
        database_path=str(state / "skill" / "tasks.sqlite"),
        robot_control={
            "socket_path": paths["skill"],
            "readback": skill["robot_control"]["readback"],
            "bindings": bindings,
        },
        observation_sources=observations | {source: basis | {
            "kind": "walk_motion", "socket_path": motion_path,
            "provider_uid": uid, "calibration_sha256": calibration_digest,
        } for source in sorted(sources)},
    )
    return control, skill, actions


def project_head_joints(control, run):
    from simulation.mujoco.scene_assets import read_simulation_settings

    hardware = control["hardware"]
    head = hardware["head_axes"]
    contents = (run / head["path"]).read_bytes()
    if sha256(contents).hexdigest() != head["sha256"]:
        raise ValueError("The simulation head axes do not match the staged payload")
    axes = json.loads(contents)
    scene = hardware["scene"]
    head_names = read_simulation_settings(run / scene["path"], scene["sha256"]).get("gimbal_joints")
    if (not isinstance(head_names, list) or len(head_names) != 3
            or not isinstance(axes, dict) or axes.keys() != {"schema_version", "pitch", "yaw", "roll"}):
        raise ValueError("The simulation requires three declared head actuators")
    joints = hardware["joints"]
    joint_ids = {joint["id"] for joint in joints}
    available_ids = [axis for axis in range(256) if axis not in joint_ids][:3]
    if len(available_ids) != 3:
        raise ValueError("The simulation has no unused device IDs for the head axes")
    hardware["joints"] = [*joints, *(
        {"id": device_id, "name": name, "limits_rad": axes[axis]["range_rad"]}
        for device_id, name, axis in zip(available_ids, head_names, ("pitch", "yaw", "roll"), strict=True)
    )]
    return head_names


def project_operator_joint(settings, control, uid, head_names):
    if (not isinstance(settings, dict)
            or settings.keys() - {"head_axes"} != {"mode", "source", "observation"}):
        raise ValueError("Invalid simulation operator joint settings")
    if uid is None or head_names is None:
        raise ValueError("Joint control requires a separate Console service identity and staged head actuators")
    binding = control["control"]
    source, observation = settings["source"], settings["observation"]
    if (not isinstance(source, dict) or source.keys() != {"identity", "generation"}
            or not isinstance(source["identity"], str) or not source["identity"].strip()
            or type(source["generation"]) is not int or source["generation"] <= 0
            or any(item["uid"] == uid or item["identity"] == source["identity"]
                   for item in binding["sources"])):
        raise ValueError("Joint control requires an independent Console source")
    if not isinstance(observation, dict) or observation.keys() != {"capacity", "check_period"}:
        raise ValueError("Invalid Console joint observation settings")
    mode = next((mode for mode in binding["modes"] if mode["name"] == settings["mode"]), None)
    if mode is None or mode["scope"] != "joint" or mode.get("tracking") is not None:
        raise ValueError("Joint control requires a configured single-joint Control mode")
    sockets = control["sockets"]
    observation_socket = Path(sockets["control"]).with_name("console-observation.sock")
    sockets["observations"].append(observation | {
        "path": str(observation_socket), "uid": uid, "feedback": True, "receipts": False,
    })
    binding["sources"].append(source | {"uid": uid, "role": "independent", "modes": [mode["name"]]})
    binding["observation_readers"] = binding.get("observation_readers", 0) + 1
    pitch, yaw, roll = head_names
    return [
        "--control-scope", "joint", sockets["control"], binding["identity"], mode["name"],
        "--observation-socket", observation_socket,
        "--head-joints", yaw, pitch, roll,
    ]


def simulation_identities(profile, realtime, *, launch_browser):
    settings = profile.get("services")
    camera = camera_provider_settings(profile)
    if settings is None and realtime is None and camera is None and "operator_joint" not in profile:
        return {}
    required = {"control_uid", "console_uid", "service_gid"}
    if launch_browser:
        required.add("browser_uid")
    if not isinstance(settings, dict) or not required <= settings.keys() <= required | {"browser_uid"}:
        raise ValueError("The simulation requires configured service identities")
    uids = {
        "control": settings["control_uid"],
        "console": settings["console_uid"],
    }
    if realtime is not None:
        uids["relay"] = realtime["relay_uid"]
    if camera is not None:
        uids["camera"] = camera["uid"]
    if launch_browser:
        uids["browser"] = settings["browser_uid"]
    group = settings["service_gid"]
    if (any(type(value) is not int or not 0 < value < 2**32 - 1
            for value in (*uids.values(), group))
            or len(set(uids.values())) != len(uids)):
        raise ValueError("The simulation requires distinct non-root service UIDs")
    return {
        name: {"user": uid, "group": group, "extra_groups": [], "umask": 0o007}
        for name, uid in uids.items()
    }


def camera_provider_settings(profile):
    settings = profile.get("camera_provider")
    if (settings is not None) != ("camera_provider" in profile.get("executables", {})):
        raise ValueError("A simulation camera requires both an executable and a configuration")
    if settings is None:
        return None
    if (not isinstance(settings, dict) or set(settings) != {"config", "uid"}
            or not isinstance(settings["config"], str)):
        raise ValueError("Invalid simulation camera provider settings")
    path = Path(settings["config"])
    if (path.is_absolute() or ".." in path.parts or not path.is_relative_to("payload")
            or path.relative_to("payload").as_posix() not in profile["payload"]["sha256"]):
        raise ValueError("The simulation camera configuration must be a locked payload member")
    return settings


def qualify_camera_provider(profile, control, run, console_origin, console_uid, identity, timeout, env):
    camera = profile["camera_provider"]
    supplied = Path(profile["executables"]["camera_provider"]).resolve(strict=True)
    binary = run / CAMERA_EXECUTABLE
    stage_camera_executable(supplied, binary)
    if not is_linux_x86_64_elf(binary.read_bytes()):
        raise ValueError("The simulation camera provider must be a Linux x86-64 ELF")
    share(binary, identity["group"], 0o550)
    directory = run / "camera"
    service_directory(directory, identity, 0o750)
    endpoint = directory / "camera.sock"
    scene = control["hardware"]["scene"]
    configuration = write_json(run / "camera.json", {
        "schema_version": 1,
        "camera_config": str(run / camera["config"]),
        "scene": {"path": str(run / scene["path"]), "sha256": scene["sha256"]},
        "gimbal_enabled": "head_axes" in control["hardware"],
        "world_binding": control["control"]["identity"],
        "console_origin": console_origin,
        "console_uid": console_uid,
        "io_timeout_ms": profile["console"]["io_timeout_ms"],
        "socket_path": str(endpoint),
    })
    share(configuration, identity["group"], 0o440)
    report = json.loads(check_configuration(
        [binary, "check-config", "--config", configuration], run, timeout,
        "Simulation camera configuration", env=env, **identity,
    ))
    expected = {"config_sha256", "protocol", "socket_path", "console_uid",
                "stream", "sensor_entity", "max_frame_bytes"}
    if (not isinstance(report, dict) or report.keys() != expected
            or report["protocol"] != "ONBCAM01"
            or report["config_sha256"] != sha256(configuration.read_bytes()).hexdigest()
            or report["socket_path"] != str(endpoint) or report["console_uid"] != console_uid
            or any(not isinstance(report[field], str) or not report[field]
                   for field in ("stream", "sensor_entity"))
            or type(report["max_frame_bytes"]) is not int or not 0 < report["max_frame_bytes"] < 2**32):
        raise ValueError("Simulation camera did not qualify its configured stream")
    argv = ["--camera-preview", str(endpoint), report["stream"], report["sensor_entity"],
            str(report["max_frame_bytes"])]
    return binary, configuration, endpoint, argv


def realtime_settings(profile):
    settings = profile.get("realtime")
    if settings is None:
        return None
    if not isinstance(settings, dict) or set(settings) != {
        "relay_uid", "credential_directory", "settings", "retained_turns", "retention_ms",
    }:
        raise ValueError("Invalid simulation Realtime settings")
    if not isinstance(settings["settings"], dict) or (
        {"version", "socket", "console_uid"} & settings["settings"].keys()
    ):
        raise ValueError("Realtime relay version, socket and Console UID are derived settings")
    return settings


def realtime_credentials(path, uid):
    directory = Path(path)
    if not directory.is_absolute():
        raise ValueError("Realtime credential directory must be absolute")
    directory = directory.resolve(strict=True)
    metadata = directory.stat()
    if (not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != uid
            or metadata.st_mode & 0o077):
        raise ValueError("Realtime credential directory must be private to the relay UID")
    if not (directory / "qwen-realtime").is_file():
        raise ValueError("Realtime service credential is missing")
    return directory


def check_configuration(command, run, timeout, description, **options):
    try:
        result = subprocess.run(command, cwd=run, capture_output=True, timeout=timeout, **options)
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"{description} qualification exceeded the startup timeout") from error
    if result.returncode != 0:
        raise ValueError(f"{description} rejected: {result.stderr.decode(errors='replace').strip()}")
    return result.stdout


def qualify_realtime(run, timeout, relay, config_path, relay_uid, console_uid, socket_path, console):
    report = json.loads(check_configuration([
        relay, "check-config", "--config", config_path, "--service-uid", str(relay_uid),
    ], run, timeout, "Realtime configuration"))
    protocol = report.get("protocol")
    if not isinstance(protocol, str) or not protocol or report != {
        "config_sha256": sha256(config_path.read_bytes()).hexdigest(),
        "socket_path": str(socket_path), "console_uid": console_uid, "protocol": protocol,
    } or console.get("realtime_relay") != {
        "socket_path": str(socket_path), "uid": relay_uid, "protocol": protocol,
    }:
        raise ValueError("Console Realtime configuration does not match the approved relay")


def service_directory(path, identity, mode, *, exist_ok=False):
    try:
        path.mkdir(mode=mode)
    except FileExistsError:
        if not exist_ok or path.is_symlink() or not path.is_dir():
            raise
        if identity and path.stat().st_uid != identity["user"]:
            raise ValueError(f"Persistent service directory has an unexpected owner: {path}")
    else:
        if identity:
            os.chown(path, identity["user"], identity["group"])
        path.chmod(mode)


def share(path, group, mode):
    os.chown(path, -1, group)
    os.chmod(path, mode)


def service_ready(notify, process, uid, name="Skill Runtime"):
    credentials = struct.Struct("3i")
    message, ancillary, flags, _ = notify.recvmsg(1024, socket.CMSG_SPACE(credentials.size))
    if (flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or not message.startswith(b"READY=1")
            or not any(level == socket.SOL_SOCKET and kind == socket.SCM_CREDENTIALS
                       and credentials.unpack(data)[:2] == (process.pid, uid)
                       for level, kind, data in ancillary)):
        raise RuntimeError(f"{name} did not authenticate its readiness notification")


def project_motion_actions(profile, skill, modes, run_binding):
    configured = profile["motion_actions"]
    if not isinstance(configured, list) or not configured:
        raise ValueError("The simulation Profile requires at least one motion action")
    methods = {(method["contract_id"], method["version"]): method for method in skill["task_methods"]}
    entries = {entry["id"]: entry for entry in skill["library"]["entries"]}
    resources = [axis["name"] for axis in profile["control"]["hardware"]["joints"]]
    actions, bindings, motion_bindings = {}, {}, {}
    for work in configured:
        if not isinstance(work, dict) or work.keys() != {"contract_id", "version", "goal"}:
            raise ValueError("A motion action requires a contract ID, version and goal")
        contract, version = work["contract_id"], work["version"]
        method = methods.get((contract, version))
        if (contract in actions or contract not in modes or method is None
                or method.get("decision") is not None):
            raise ValueError(f"Motion action must share the ID of a direct task method and Control mode: {contract}")
        if len(method["steps"]) != 1:
            raise ValueError(f"Motion action requires a single step: {contract}")
        step, = method["steps"]
        if step["entry_id"] != contract:
            raise ValueError(f"Motion action, Skill entry and Control mode must match: {contract}")
        binding_id = step["binding_id"]
        binding, = (binding for binding in entries[contract]["bindings"]
                    if binding["id"] == binding_id)
        targets = step["allowed_targets"]
        authority = method.get("manual_authorization_ms")
        if authority is not None and (type(authority) is not int or authority <= 0):
            raise ValueError(f"Motion action has invalid manual authority: {contract}")
        manual = authority is not None
        control_policy = modes[contract]["tracking"]["policy"]
        if "transition" in control_policy:
            direction = control_policy["transition"]["direction"]
            if direction != contract:
                raise ValueError(f"Transition action and Control direction must match: {contract}")
            if len(targets) != 1 or targets[0] is not True:
                raise ValueError(f"Transition action requires exactly one Boolean true target: {contract}")
            motion_kind = "transition"
            command = {"kind": "manual_transition" if manual else motion_kind}
        else:
            fields = {"forward_mm_per_s", "lateral_mm_per_s", "yaw_mrad_per_s"}
            if not targets or any(not isinstance(target, dict) or target.keys() != fields
                                  for target in targets):
                raise ValueError(f"Walk action requires velocity targets: {contract}")
            motion_kind = "walk"
            if manual:
                if len(targets) != 1:
                    raise ValueError(f"Manual Walk requires one approved initial target: {contract}")
                command = {"kind": "manual_walk", "target": targets[0]}
            else:
                command = {"kind": motion_kind, "targets": targets}
        control_binding = {"run_binding": run_binding, "mode": contract, "resources": resources}
        motion_binding = {"source": binding["evidence_source"], "kind": motion_kind}
        if (bindings.setdefault(binding_id, control_binding) != control_binding
                or motion_bindings.setdefault(binding_id, motion_binding) != motion_binding):
            raise ValueError(f"Motion binding has conflicting Control mode or evidence: {binding_id}")
        actions[contract] = {
            "contract_id": contract, "method_version": version,
            "goal": work["goal"], "object": binding["object"],
            "command": command,
        }
    return list(actions.values()), bindings, motion_bindings


def qualify_motion_evidence(profile, control, skill, actions, run, timeout, env):
    library = skill["library"]
    entries = {entry["id"]: entry for entry in library["entries"]}
    methods = {(method["contract_id"], method["version"]): method for method in skill["task_methods"]}
    modes = {mode["name"]: mode for mode in control["control"]["modes"]}
    hardware = control["hardware"]
    motion = hardware["motion"]
    inventory = profile["payload"]["sha256"]

    def payload_member(path):
        relative = Path(path).relative_to("payload").as_posix()
        return run / "payload" / relative, inventory[relative]

    def check(command, operation, **options):
        try:
            result = subprocess.run(command, cwd=run, env=env, text=True, capture_output=True,
                                    timeout=timeout, **options)
        except subprocess.TimeoutExpired as error:
            raise RuntimeError(f"{operation} exceeded the startup timeout") from error
        if result.returncode != 0:
            raise ValueError(result.stderr.strip() or f"{operation} failed")
        return result.stdout

    executables = profile["executables"]
    binary = Path(executables["control"]).resolve(strict=True)
    build = json.loads(binary.with_name("build.json").read_bytes())
    control_bytes = binary.read_bytes()
    if not is_linux_x86_64_elf(control_bytes):
        raise ValueError("Simulation Control must be a Linux x86-64 ELF")
    control_sha256 = sha256(control_bytes).hexdigest()
    if build["target"] != "x86_64-unknown-linux-gnu" or control_sha256 != build["artifact_sha256"]:
        raise ValueError("Simulation Control does not match its build record")
    control_artifact = {"target": "linux-x86_64", "sha256": control_sha256}
    sdk = build["archives"]["onboard-robot-control-sdk"]
    runtime = {"target": "linux-x86_64",
               "sha256": sha256(Path(executables["skill"]).read_bytes()).hexdigest()}
    control_path = write_json(run / "control.json", control)
    check([binary, "check-world", "--config", control_path, "--mode", actions[0]["contract_id"]],
          "MuJoCo world qualification")
    motions = []
    for action in actions:
        skill_id = action["contract_id"]
        entry = entries[skill_id]
        step, = methods[skill_id, action["method_version"]]["steps"]
        binding_id = step["binding_id"]
        binding = skill["robot_control"]["bindings"][binding_id]
        policy = modes[skill_id]["tracking"]["policy"]
        runtime_path = control["control"]["device"]["policy_setup"]["runtime"]
        runtime_digest = payload_member(runtime_path)[1]
        manifest, manifest_digest = payload_member(policy["manifest"])
        evidence, _ = payload_member(entry.pop("evidence"))
        model_digest = payload_member(policy["model"])[1]
        readback = json.loads(check([
            binary, "check-policy", "--config", control_path, "--mode", skill_id,
        ], f"Control policy check for {skill_id}"))
        transition = policy.get("transition")
        if (readback.get("binding") != binding["run_binding"]
                or readback.get("mode") != skill_id
                or readback.get("model_sha256") != model_digest
                or readback["assets"]["runtime"] != runtime_path
                or readback["runtime_sha256"] != runtime_digest
                or ("transition_grid" in readback) != (transition is not None)):
            raise ValueError(f"Control policy readback differs from the installation: {skill_id}")
        selection = {
            "binding_id": binding_id,
            "control": {
                "artifact": control_artifact,
                "motion_protection_sha256": readback["motion_protection_sha256"],
                "contract": json.loads(manifest.read_bytes())["contract"],
                "mode": binding["mode"], "manifest_sha256": manifest_digest,
                "model_sha256": model_digest,
            },
            "control_sdk": {key: sdk[key] for key in ("source_commit", "sha256")},
            "evidence_source": motion["bindings"][binding_id]["source"],
            "method_id": skill_id, "method_version": action["method_version"],
            "motion_basis": {key: motion[key] for key in (
                "machine", "reference_frame", "reference_point", "calibration_version", "calibration_sha256",
            )},
            "resources": binding["resources"],
            "scene_sha256": hardware["scene"]["sha256"],
            "skill_runtime": runtime,
        }
        if transition is not None:
            selection["control"].update(direction=transition["direction"],
                                        reference_sha256=payload_member(transition["reference"])[1])
            selection["transition_grid"] = readback["transition_grid"]
        motions.append({"report": entry["verification"], "evidence": str(evidence), "selection": selection,
                        "grid": readback["tracking_grid"], "receipt_capacity": readback["receipt_capacity"]})

    request = {"library": library["manifest"], "library_sha256": library["sha256"],
               "motions": motions, "task_methods": skill["task_methods"]}
    qualification = json.loads(check(
        [binary, "check-motion-evidence"], "Motion evidence qualification", input=json.dumps(request),
    ))
    if (not isinstance(qualification, dict) or set(qualification) != {"bounded_motion"}
            or type(qualification["bounded_motion"]) is not bool):
        raise ValueError("Invalid motion evidence qualification response")
    bounded_motion = qualification["bounded_motion"]
    if bounded_motion:
        skill["bounded_simulation"] = True
    return control_path, bounded_motion


def snapshot_environment(run, control_runtime=CHECKOUT):
    if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12):
        raise ValueError("Start Onboard with CPython 3.12")
    if PACKAGED:
        site = CHECKOUT / PYTHON_DIRECTORY
        if not site.is_dir():
            raise ValueError("Simulation release lacks its application-private Python dependencies")
    else:
        if sys.prefix == sys.base_prefix:
            raise ValueError("Start the source checkout with its locked virtual environment")
        site = Path(sys.prefix) / "lib" / "python3.12" / "site-packages"
    return os.environ | {
        "PYTHONPATH": os.pathsep.join(map(str, (control_runtime, site))),
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONPYCACHEPREFIX": str(run / "python-cache"),
        "PYTHONNOUSERSITE": "1",
        "PYTHONSAFEPATH": "1",
        "PYTHONHOME": sys.base_prefix,
        "LD_LIBRARY_PATH": str(Path(sys.base_prefix) / "lib"),
        "OPENBLAS_NUM_THREADS": "1",
    }


SCENE_MEMBER = Path("scene/scene.json")


def payload_members(profile):
    pins = profile["payload"]["sha256"]
    if Path(profile["scene"]) != Path("payload") / SCENE_MEMBER or SCENE_MEMBER.as_posix() not in pins:
        raise ValueError("The simulation payload requires a locked scene manifest")
    members = {}
    for name, digest in pins.items():
        path = Path(name)
        if path.is_absolute() or not path.parts or ".." in path.parts:
            raise ValueError(f"Invalid simulation payload member: {name}")
        if path != SCENE_MEMBER and path.is_relative_to(SCENE_MEMBER.parent):
            raise ValueError("Simulation scene members are declared by the scene manifest")
        if path in members:
            raise ValueError(f"Duplicate simulation payload member: {name}")
        members[path] = digest
    return members


def stage_payload(profile, run, *, stage_scene=None, description_manifest=None, required=None):
    if stage_scene is None:
        from simulation.mujoco.scene_assets import stage_scene

    payload = profile["payload"]
    inventory = payload_members(profile)
    if required is not None:
        if not required <= inventory.keys():
            raise ValueError("The single-motor simulation requires locked scene, pose and device inputs")
        inventory = {path: digest for path, digest in inventory.items() if path in required}
    source_input = Path(payload["directory"])
    try:
        source_identity = os.lstat(source_input)
    except OSError as error:
        raise ValueError(f"Simulation payload directory is unavailable: {source_input}") from error
    if stat.S_ISLNK(source_identity.st_mode) or not stat.S_ISDIR(source_identity.st_mode):
        raise ValueError("Simulation payload directory must be a real directory")
    source = source_input.resolve(strict=True)
    staged_scene = None
    for path, expected in inventory.items():
        target = run / "payload" / path
        if path == Path("description/manifest.json") and description_manifest is not None:
            data = description_manifest
        else:
            installed = source / path
            try:
                resolved = installed.resolve(strict=True)
            except OSError as error:
                raise ValueError(f"Simulation payload member is unavailable: {path}") from error
            if not resolved.is_relative_to(source):
                raise ValueError(f"Simulation payload member resolves outside its source: {path}")
            if installed.is_symlink() or installed.parent.is_symlink():
                raise ValueError(f"Simulation payload member cannot be opened safely: {path}")
            if path == SCENE_MEMBER:
                target.parent.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                staged_scene = stage_scene(resolved, expected, target)
                continue
            data = resolved.read_bytes()
        if sha256(data).hexdigest() != expected:
            raise ValueError(f"Simulation payload digest mismatch: {path}")
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with target.open("xb") as member:
            member.write(data)
    return staged_scene


def prepare_launch(profile, run, state, control_uid, console_uid, observer_cpus, timeout, env, *, enable_skill):
    required = None
    if not enable_skill:
        paths = [profile["scene"], profile["initial_pose"], head_asset(profile)]
        if camera := camera_provider_settings(profile):
            paths.append(camera["config"])
        required = {Path(path).relative_to("payload") for path in paths if path is not None}
    scene = stage_payload(profile, run) if required is None else stage_payload(profile, run, required=required)
    reader = os.getuid() if console_uid is None else console_uid
    control, skill, actions = project(
        profile, run, state, control_uid, observer_cpus, robot_preview=(scene, reader), enable_skill=enable_skill,
    )
    head = project_head_joints(control, run) if "head_axes" in control["hardware"] else None
    operator = profile.get("operator_joint")
    operator_argv = project_operator_joint(operator, control, console_uid, head) if operator is not None else []
    if skill is None:
        control_path = write_json(run / "control.json", control)
        return control, operator_argv, actions, control_path, None, None, None, {}

    host = project_s2_host(profile, skill, run)
    skill_binary = Path(profile["executables"]["skill"])
    if not skill_binary.is_absolute():
        raise ValueError("The Simulation Profile requires an absolute Skill executable path")
    control_path, bounded = qualify_motion_evidence(profile, control, skill, actions, run, timeout, env)
    skill_path = write_json(run / "skill.json", skill)
    manual = {action["contract_id"]: action["method_version"] for action in actions
              if action["command"]["kind"] in ("manual_walk", "manual_transition")}
    report = {}
    if host is not None or bounded or manual or profile.get("realtime") is not None:
        report = qualify_managed_configuration(
            run, timeout, [skill_binary], skill_path, "Skill Runtime",
        )
    if manual:
        methods = (report.get("motion_qualification") or {}).get("task_methods", [])
        approved = {method["contract_id"]: method["version"] for method in methods
                    if method.get("manual_authorization_ms") is not None}
        if approved != manual:
            raise ValueError("Console manual actions differ from the qualified Skill methods")
    if host is not None:
        host_command, host_path, _ = host
        qualify_s2_host(run, timeout, report, host_command, host_path)
    return control, operator_argv, actions, control_path, skill_path, skill, host, report


def project_s2_host(profile, skill, run):
    decisions = [method["decision"] for method in skill["task_methods"]
                 if (method.get("decision") or {}).get("kind") == "s2"]
    host = profile.get("s2_host")
    if host is None and not decisions:
        return None
    if host is None or not decisions or set(host) != {"entry", "settings"}:
        raise ValueError("S2 task methods require one configured simulation S2 Host")

    def installed_path(value):
        path = Path(value)
        member = path.relative_to("payload").as_posix()
        if member not in profile["payload"]["sha256"]:
            raise ValueError("The S2 entry and authority must be locked simulation payload members")
        return run / path

    node = Path(profile["executables"]["s2_node"])
    if not node.is_absolute():
        raise ValueError("The simulation S2 Host requires an absolute Node executable")
    entry = installed_path(host["entry"])
    settings = dict(host["settings"])
    if {"socket_path", "release_digest"} & settings.keys():
        raise ValueError("The simulation S2 socket and Skill Library digest are derived settings")
    directory = run / "s2"
    directory.mkdir(mode=0o700)
    bridge = {"socket_path": str(directory / "host.sock"), "frame_bytes": settings["frame_bytes"]}
    for decision in decisions:
        if bridge.keys() & decision.keys():
            raise ValueError("The simulation S2 bridge is configured once in the S2 Host")
        decision.update(bridge)
    settings.update(bridge, release_digest=skill["library"]["sha256"],
                    authority_module=str(installed_path(settings["authority_module"])))
    return [node, entry], write_json(run / "s2.json", settings), directory


def qualify_managed_configuration(run, timeout, command, path, component):
    checked = json.loads(check_configuration(
        [*command, "check-config", "--config", path], run, timeout, f"{component} configuration",
    ))
    if checked["config_sha256"] != sha256(path.read_bytes()).hexdigest():
        raise ValueError(f"{component} configuration qualification digest differs")
    return checked


def apply_assistant_descriptions(actions, skill, qualification):
    if qualification.get("library_sha256") != skill["library"]["sha256"]:
        raise ValueError("Assistant capability Library differs from the installed Skill Library")
    methods = {(method["contract_id"], method["version"]): method
               for method in qualification["task_methods"]}
    fields = ("role", "applicable_scenario", "predispatch_information", "exit_condition")
    for action in actions:
        identity = action["contract_id"], action["method_version"]
        steps = methods.get(identity, {}).get("steps", [])
        contract = steps[0].get("contract", {}) if len(steps) == 1 else {}
        if (len(steps) != 1 or steps[0]["entry_id"] != identity[0]
                or (contract.get("id"), contract.get("version")) != identity
                or any(not isinstance(contract.get(field), str) or not contract[field].strip()
                       for field in fields)):
            raise ValueError(f"Missing verified Assistant description for {identity[0]}")
        action["assistant"] = {field: contract[field] for field in fields}


def qualify_s2_host(run, timeout, skill_report, command, host_path):
    required = skill_report["s2_bridge_requirements"]
    offered = qualify_managed_configuration(run, timeout, command, host_path, "S2 Host")["s2_bridge_offer"]
    if required != [offered]:
        raise ValueError("The simulation S2 Host offer differs from the Skill Runtime requirement")


def start_s2_host(runtime, resources, command, config, directory, identity):
    endpoint = runtime.run / "s2.ready"
    notify = resources.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
    notify.bind(str(endpoint))
    if identity:
        share(endpoint, identity["group"], 0o660)
    runtime.start("s2-host", [*command, "serve", "--config", config], env=os.environ | {
        "NOTIFY_SOCKET": str(endpoint), "RUNTIME_DIRECTORY": str(directory),
    }, identity=identity)

    def receive():
        runtime.wait(lambda: select.select([notify], [], [], 0)[0], "the S2 Host notification")
        data, descriptors, flags, _ = socket.recv_fds(notify, 1024, 1)
        for descriptor in descriptors:
            os.close(descriptor)
        if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC):
            raise RuntimeError("Truncated S2 Host notification")
        return data, len(descriptors)

    ready, descriptors = receive()
    if descriptors or b"READY=1" not in ready.splitlines():
        raise RuntimeError("The S2 Host did not confirm readiness")
    if receive() != (b"BARRIER=1", 1) or not (directory / "host.sock").is_socket():
        raise RuntimeError("The S2 Host readiness barrier did not complete")


class Runtime:
    OPTIONAL_SERVICES = {"realtime-relay": "Realtime voice", "camera": "Simulation camera"}

    def __init__(self, run, state, startup_timeout, shutdown_timeout, *, independent_operator=False):
        self.run = run
        self.state = state
        self.startup_timeout = startup_timeout
        self.shutdown_timeout = shutdown_timeout
        self.services = []
        self.stopping = False
        self.reported_optional_exits = set()
        self.optional_services = self.OPTIONAL_SERVICES
        if independent_operator:
            self.optional_services = self.optional_services | {"skill": "Skill Runtime", "s2-host": "Skill S2 Host"}

    def start(self, name, argv, *, env=None, pipe=False, shutdown_timeout=None,
              identity=None):
        with (self.state / f"{name}.log").open("ab") as log:
            process = subprocess.Popen(
                argv, cwd=self.run, env=env, stdout=subprocess.PIPE if pipe else log,
                stdin=subprocess.DEVNULL,
                stderr=log, start_new_session=True, **(identity or {}),
            )
        self.services.append((name, process, shutdown_timeout or self.shutdown_timeout))
        return process

    def stop(self, *, start=0):
        failures = []
        for name, process, timeout in reversed(self.services[start:]):
            live = process.poll() is None
            if live and name == "browser":
                os.killpg(process.pid, signal.SIGTERM)
            elif live:
                process.terminate()
            try:
                result = process.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                if name in self.optional_services:
                    self.report_optional_exit(name, -signal.SIGKILL, detail=f"{name} did not drain")
                else:
                    failures.append(f"{name} did not drain")
            else:
                expected = (0, -signal.SIGTERM) if name in {
                    "browser", "console", "realtime-relay",
                } else (0,)
                if result not in expected:
                    if name in self.optional_services:
                        self.report_optional_exit(name, result)
                    else:
                        failures.append(self.exit_message(name, result))
        del self.services[start:]
        if failures:
            raise RuntimeError(", ".join(failures))

    def signal_stop(self, *_):
        self.stopping = True

    def exit_message(self, name, status):
        return f"{name} exited with status {status}; see {self.state / (name + '.log')}"

    def report_optional_exit(self, name, status, *, detail=None):
        if name not in self.reported_optional_exits:
            detail = detail or self.exit_message(name, status)
            print(f"{self.optional_services[name]} unavailable: {detail}",
                  file=sys.stderr, flush=True)
            self.reported_optional_exits.add(name)

    @contextmanager
    def managed(self):
        try:
            yield
        except BaseException:
            try:
                self.stop()
            except (OSError, RuntimeError) as error:
                print(f"Onboard simulation shutdown: {error}", file=sys.stderr)
            raise
        else:
            self.stop()

    def check(self, *, startup=False):
        for name, process, _ in self.services:
            status = process.poll()
            if status is None:
                continue
            if not startup and name in self.optional_services:
                self.report_optional_exit(name, status)
            elif not startup and name == "browser" and status == 0:
                self.stopping = True
            else:
                raise RuntimeError(self.exit_message(name, status))

    def wait(self, ready, name):
        deadline = monotonic() + self.startup_timeout
        while not ready():
            self.check(startup=True)
            if self.stopping or monotonic() >= deadline:
                raise RuntimeError(f"Waiting for {name} was interrupted or timed out")
            sleep(.02)


def launch(profile):
    if profile["schema_version"] != 1:
        raise ValueError("Unsupported Simulation Profile version")
    independent_operator = "operator_joint" in profile
    enable_skill = profile.get("skill") is not None
    if enable_skill:
        validate_skill_profile(profile["skill"])
    elif not independent_operator:
        raise ValueError("The simulation Profile requires a Skill configuration or single-motor control")
    executables = profile["executables"]
    console_address = address(profile["console"]["port"])
    console_origin = f"http://{console_address}/"
    browser = desktop_browser(profile)
    media = profile["console"].get("media", [])
    media_argv = console_media_arguments(media)
    startup_timeout = milliseconds(profile["startup_timeout_ms"])
    shutdown_timeout = milliseconds(profile["shutdown_timeout_ms"])
    realtime = realtime_settings(profile)
    camera = camera_provider_settings(profile)
    if camera is not None and any(group[0] == "--camera-preview" for group in media):
        raise ValueError("The simulation camera and an external camera cannot both supply the main image")
    identities = simulation_identities(profile, realtime, launch_browser=browser is not None)
    if identities and os.geteuid() != 0:
        raise ValueError("The simulation requires a supervisor for separate service UIDs")
    control_identity = identities.get("control")
    browser_identity = identities.get("browser")
    console_identity = identities.get("console")
    console_uid = None if console_identity is None else console_identity["user"]
    relay_identity = identities.get("relay")
    camera_identity = identities.get("camera")
    control_uid = os.getuid() if control_identity is None else control_identity["user"]
    required_executables = ["control", "console"]
    if realtime is not None:
        try:
            if not Path(executables["realtime_relay"]).is_absolute():
                raise ValueError("The simulation requires an absolute Realtime relay executable path")
            credentials = realtime_credentials(realtime["credential_directory"], relay_identity["user"])
        except (KeyError, OSError, ValueError) as error:
            if not independent_operator:
                raise
            realtime = None
            print(f"Realtime relay unavailable: {error}", file=sys.stderr, flush=True)
    if camera is not None:
        required_executables.append("camera_provider")
    if any(not Path(executables[name]).is_absolute() for name in required_executables):
        raise ValueError("The Simulation Profile requires absolute executable paths")
    allowed_cpus = os.sched_getaffinity(0)
    placement = cpu_placement(profile, allowed_cpus)
    base = Path(profile["runtime_directory"]).resolve(strict=True)
    if any(character in str(base) for character in ",:\n\r"):
        raise ValueError("Invalid simulation socket directory")
    state = Path(profile["state_directory"]).resolve()
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with ExitStack() as resources:
        lock = os.open(state / "launch.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        resources.callback(os.close, lock)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run = Path(resources.enter_context(TemporaryDirectory(dir=base, prefix="ob-")))
        control_runtime = run / "control-runtime"
        stage_installed_control_runtime(Path(executables["control"]).resolve(strict=True), control_runtime)
        env = snapshot_environment(run, control_runtime)
        sys.path.insert(0, str(control_runtime))
        resources.callback(sys.path.remove, str(control_runtime))
        if identities:
            group = control_identity["group"]
            share(state, group, 0o710)
            share(run, group, 0o750)
        service_directory(state / "control", control_identity, 0o700, exist_ok=True)
        service_directory(run / "control", control_identity, 0o750)
        if browser is not None:
            service_directory(run / "browser", browser_identity, 0o700)
        if realtime is not None:
            relay_directory = run / "realtime"
            turn_state = state / "realtime"
            service_directory(relay_directory, relay_identity, 0o750)
            service_directory(turn_state, console_identity, 0o700, exist_ok=True)
        observer_cpus = sorted(placement[2]) if placement is not None else None
        prepare_args = (profile, run, state, control_uid, console_uid, observer_cpus, startup_timeout, env)
        try:
            if enable_skill:
                service_directory(state / "skill", control_identity, 0o700, exist_ok=True)
                service_directory(run / "skill", control_identity, 0o750)
            prepared = prepare_launch(*prepare_args, enable_skill=enable_skill)
        except (KeyError, OSError, RuntimeError, ValueError) as error:
            if not independent_operator or not enable_skill:
                raise
            if (run / "payload").exists():
                shutil.rmtree(run / "payload")
            prepared = prepare_launch(*prepare_args, enable_skill=False)
            print(f"Skill Runtime unavailable: {error}", file=sys.stderr, flush=True)
        control, operator_argv, actions, control_path, skill_path, skill, host, skill_report = prepared
        if skill_path is None:
            realtime = None
        elif realtime is not None:
            apply_assistant_descriptions(actions, skill,
                                         skill_report.get("motion_qualification") or {})

        if identities:
            for shared in (control_runtime, run / "payload"):
                for directory, _, files in os.walk(shared):
                    share(directory, group, 0o750)
                    for name in files:
                        share(Path(directory) / name, group, 0o440)
        manual_actions = any(action["command"]["kind"] in ("manual_walk", "manual_transition") for action in actions)
        console_control_argv = []
        idle_ms = profile["console"].get("control_idle_ms")
        if manual_actions or operator_argv:
            if idle_ms is None:
                raise ValueError("Console motion requires console.control_idle_ms")
            milliseconds(idle_ms)
            console_control_argv = ["--control-idle-ms", str(idle_ms), *operator_argv]
        elif idle_ms is not None:
            raise ValueError("Console control idle timeout requires a motion session or joint control")

        motion_path = write_json(run / "motion-actions.json", actions) if skill_path is not None else None
        model_path = run / "robot-preview.json"
        pose_socket = run / "control" / "snapshots.sock"
        if camera is not None:
            camera_binary, camera_path, camera_socket, camera_argv = qualify_camera_provider(
                profile, control, run, console_origin, console_uid, camera_identity, startup_timeout, env,
            )
            media_argv.extend(camera_argv)
        console_argv = [
            executables["console"], console_address,
        ]
        if skill is not None:
            console_argv.append(skill["socket_path"])
        console_argv.extend([
            str(profile["console"]["io_timeout_ms"]), "--http-workers", str(profile["console"]["workers"]),
            *console_control_argv, "--robot-preview", model_path, "--robot-pose-socket", pose_socket, *media_argv,
        ])
        configs = [control_path]
        if motion_path is not None:
            console_argv.extend(["--motion-actions", motion_path])
            configs.extend([skill_path, motion_path])
        if realtime is not None:
            relay_uid = relay_identity["user"]
            if str(console_uid) not in skill["principals"]:
                raise ValueError("The Realtime Console UID must be an approved Task principal")
            relay_socket = relay_directory / "relay.sock"
            relay_path = write_json(run / "realtime.json", realtime["settings"] | {
                "version": 1, "socket": str(relay_socket), "console_uid": console_uid,
            })
            configs.append(relay_path)
            console_argv.extend([
                "--realtime-turns", relay_socket, str(relay_uid), turn_state,
                str(realtime["retained_turns"]), str(realtime["retention_ms"]),
            ])
        if console_control_argv or media_argv or realtime is not None:
            binary, *arguments = console_argv
            console = json.loads(check_configuration(
                [binary, "check-config", *arguments], run, startup_timeout, "Console configuration",
            ))
        if realtime is not None:
            qualify_realtime(run, startup_timeout, executables["realtime_relay"], relay_path,
                             relay_uid, console_uid, relay_socket, console)
        if host is not None:
            host_command, host_path, host_directory = host
            configs.append(host_path)
            if control_identity:
                os.chown(host_directory, control_uid, group)
        control_argv = [executables["control"], "serve", "--config", control_path]
        if placement is not None:
            taskset, control_cpus, service_cpus = placement
            control_argv[:0] = [taskset, "--cpu-list", ",".join(map(str, sorted(control_cpus)))]
            os.sched_setaffinity(0, service_cpus)
            resources.callback(os.sched_setaffinity, 0, allowed_cpus)
        if identities:
            for config in (*configs, model_path):
                share(config, group, 0o440)
        runtime = Runtime(run, state, startup_timeout, shutdown_timeout, independent_operator=independent_operator)
        # Services can send shutdown notifications until their processes exit.
        notification_sockets = resources.enter_context(ExitStack())
        resources.enter_context(runtime.managed())
        for event in (signal.SIGINT, signal.SIGTERM):
            signal.signal(event, runtime.signal_stop)
        runtime.start("control", control_argv, env=env, identity=control_identity)
        control_endpoints = [pose_socket]
        if skill_path is not None:
            control_endpoints.append(Path(control["sockets"]["skill"]))
        if operator_argv:
            control_endpoints.append(Path(control["sockets"]["control"]))
            control_endpoints.extend(Path(source["path"]) for source in control["sockets"]["observations"]
                                     if source["uid"] == console_uid)
        runtime.wait(lambda: all(path.is_socket() for path in control_endpoints), "Control")

        def start_skill_services():
            if skill_path is None:
                return
            first_service = len(runtime.services)
            try:
                if host is not None:
                    start_s2_host(runtime, notification_sockets, host_command, host_path, host_directory, control_identity)
                notify = notification_sockets.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
                notify.setsockopt(socket.SOL_SOCKET, socket.SO_PASSCRED, 1)
                skill_notify = run / "skill.ready"
                notify.bind(str(skill_notify))
                if identities:
                    share(skill_notify, group, 0o660)
                skill_process = runtime.start("skill", [
                    executables["skill"], "serve", "--config", skill_path,
                ], env=os.environ | {
                    "NOTIFY_SOCKET": str(skill_notify),
                    "RUNTIME_DIRECTORY": str(run / "skill"),
                    "STATE_DIRECTORY": str(state / "skill"),
                }, identity=control_identity)
                runtime.wait(lambda: select.select([notify], [], [], 0)[0], "Skill Runtime")
                service_ready(notify, skill_process, control_uid)
            except (OSError, RuntimeError, ValueError) as error:
                if not independent_operator:
                    raise
                print(f"Skill Runtime unavailable: {error}", file=sys.stderr, flush=True)
                runtime.reported_optional_exits.add("skill")
                runtime.stop(start=first_service)
                return
            if realtime is not None:
                first_service = len(runtime.services)
                try:
                    runtime.start("realtime-relay", [
                        executables["realtime_relay"], "serve", "--config", relay_path,
                    ], env={"CREDENTIALS_DIRECTORY": str(credentials)}, identity=relay_identity)
                    runtime.wait(relay_socket.is_socket, "Realtime relay")
                except (OSError, RuntimeError) as error:
                    if not independent_operator:
                        raise
                    print(f"Realtime relay unavailable: {error}", file=sys.stderr, flush=True)
                    runtime.stop(start=first_service)

        if not independent_operator:
            start_skill_services()
        console = runtime.start("console", console_argv, pipe=True, identity=console_identity)
        runtime.wait(lambda: select.select([console.stdout], [], [], 0)[0], "Console")
        if console.stdout.readline().decode().strip() != console_origin:
            raise RuntimeError("Console did not report its configured loopback origin")
        if camera is not None:
            camera_notify_path = run / "camera.ready"
            camera_notify = notification_sockets.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM))
            camera_notify.setsockopt(socket.SOL_SOCKET, socket.SO_PASSCRED, 1)
            camera_notify.bind(str(camera_notify_path))
            share(camera_notify_path, camera_identity["group"], 0o660)
            camera_process = runtime.start("camera", [
                camera_binary, "serve", "--config", camera_path,
            ], env=env | {"NOTIFY_SOCKET": str(camera_notify_path)}, identity=camera_identity)
            runtime.wait(lambda: select.select([camera_notify], [], [], 0)[0], "Simulation camera")
            service_ready(camera_notify, camera_process, camera_identity["user"], "Simulation camera")
            if not camera_socket.is_socket():
                raise RuntimeError("Simulation camera did not open its configured stream")
        if browser is not None:
            browser_argv = [arg.replace("{profile}", str(run / "browser")) for arg in browser]
            browser_env = None
            if browser_identity:
                browser_env = os.environ | {name: str(run / "browser") for name in (
                    "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
                )}
            runtime.start("browser", [*browser_argv, console_origin], env=browser_env, identity=browser_identity)
        print(f"Open Web Console at {console_origin}", flush=True)
        print("Onboard simulation ready", flush=True)
        if independent_operator:
            start_skill_services()
        while not runtime.stopping:
            sleep(.05)
            runtime.check()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", type=Path, required=True,
                        help="Simulation profile JSON, such as profile.json in the extracted runtime")
    args = parser.parse_args()
    launch(load_profile(args.profile))


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, RuntimeError) as error:
        sys.exit(f"Onboard simulation: {error}")
