<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# M3.2 Linux simulation

<a id="standalone-models"></a>

## Run on Linux

Download the Linux simulation runtime from the [Onboard Release](https://github.com/mimicverse/onboard/releases) for your version. Its run guide lists the host requirements, checksum and launch command. Open the local Web Console URL printed by the launcher.

### Use the Web Console

Under **Head and motor control**, choose an axis from **Single motor** or select
it in **Robot 3D**. Both views select the same axis. Adjust the target within the
**Configured range** and watch **Measured position**. Select **Release control**
and check that Robot Control confirms handback. Single-motor control can operate
when skills are unavailable. If Control reports that the device is occupied,
check handback for the original run before requesting control again.

To run a skill, wait for Skill Runtime to be ready and use a profile with the
matching motion qualification.

1. With the default profile, choose **Bipedal Walk** under **Skills** and select **Run skill**.
2. Adjust **Walk speed**. **Stop** sets the commanded speed to zero. The skill stays active.
3. Select **Cancel skill** to request cancellation. Open **Run details** to check cancellation and device release. Check the result for confirmation that the robot returned to the starting stand. If a result is pending, use **Run details** to check the original request.
4. Press Ctrl+C in the launch terminal to shut down. See [shutdown and settlement](#stop-and-read-back-settlement) for service logs and stored results.

### Choose a start pose

Choose a starting pose to match the skill you want to run. The default profile starts M3.2 on two legs. To switch poses, shut down the simulator and restart it from the extraction directory with `--profile` and the path below.

| Skill in the Web Console | Start profile |
| --- | --- |
| Bipedal Walk | `profile.json` |
| Quadrupedal Walk | `payload/start-profiles/quadrupedal-home/profile.json` |
| Bipedal to Quadrupedal Transition | `payload/start-profiles/standing-measured/profile.json` |
| Quadrupedal to Bipedal Transition | `payload/start-profiles/gorilla-measured/profile.json` |

The bundled profiles use paths relative to the extraction directory. A custom profile resolves relative paths from its own directory.

### Optional Assistant voice

Build `onboard-realtime-relay` from the same Onboard revision as the Console.
In the extraction directory, create a separate profile that specifies
`executables.realtime_relay` and `realtime`. Supply your own WSS endpoint,
model, voice, dedicated relay UID, and private `qwen-realtime` credential.
Pass the new profile to `--profile`. See [Realtime voice](#realtime-voice)
for configuration and service requirements.

<a id="get-the-release-inputs"></a><a id="build-the-three-programs"></a><a id="run-the-programs-you-built"></a>

## Project geometry from standalone model archives

For Linux simulation export, use the URDF and MJCF archives from the same
model revision. Pass their published SHA-256 values to the projector:

```sh
python3 -m build.release_assets project-model-packages \
  --urdf "$URDF_ARCHIVE" --urdf-sha256 "$URDF_SHA256" \
  --mjcf "$MJCF_ARCHIVE" --mjcf-sha256 "$MJCF_SHA256" \
  --output "$PROJECTION"
```

The command prints the projection manifest digest. Use that digest and the
two archive digests to select the projection in the simulation materials:

```json
{
  "manifest_sha256": "<projection manifest SHA-256>",
  "packages": {
    "urdf": "<URDF archive SHA-256>",
    "mjcf": "<MJCF archive SHA-256>"
  }
}
```

Place this object under `source.description` in `scene/scene.json`. Update the
profile pins for `scene/scene.json` and `description/manifest.json`, then pass
the projection directory and manifest digest using `--description` and
`--description-sha256`.

## Build from source

Open **Build from source** on the matching [Onboard Release](https://github.com/mimicverse/onboard/releases).
Use its `release-inputs.json` and guides to obtain the three source revisions,
build environment, four versioned SDK archives and approved runtime inputs.
Follow those guides to build the Web Console, Robot Control and Skill Runtime
and assemble them with the matching profiles, models and skills.

To match an existing runtime, find `executables.console.source_commit`, `executables.control.source_commit` and `executables.skill.source_commit` in its `release.json`.

### Export a complete runtime from approved inputs

Keep the approved Profile and its referenced files together. A release that
supports rebuilding without the prebuilt runtime needs a public input set with
the Profile, its payload, the Skill Library, and the verification files it
references. List the exact releases or source revisions and digests for these
inputs in the Onboard Release. Link to the same inputs from other repositories
and the project site. Keep the runtime archive as the single ready-to-run download.

Set `SIMULATION_PROFILE` and `SIMULATION_RELEASE_MATERIALS` to the absolute
paths of the approved profile and its matching `export-materials.json`.
Set `APPROVED_SIMULATION_RELEASE_MATERIALS_SHA256` to the manifest's verified,
approved SHA-256. For the published manifest, use the value in the release's
build-input checksum list.
A complete runtime needs the referenced scene, geometry, actuator parameters,
start poses, policy models, transition reference, ONNX Runtime, Skill Wasm,
Skill Library, and qualification evidence. Keep the ONNX Runtime license and
notices locked as `ort-license` and `ort-notices` in `payload.sha256`.

The material manifest records the selected `profile_sha256` and active
`executables`. Each executable has a repository, source commit, source tree,
and SHA-256. For Control, use the supplier's `control-material.json` with
the original `source_build_record_sha256`. Optional Relay and simulated
camera executables need their matching build records. The released
`export-materials.json` describes the exact released inputs. Use a matching
manifest and approval if you substitute files or change the profile.

After following **Rebuild the three Linux programs**, return to the host shell
if you built in the isolated build shell. The export uses that guide's `WORK`,
`ONBOARD_SRC` and `CPYTHON_ROOT`. Set `VERSION` to the matching Release
version without the leading `v`. The first command prints the title, tag,
platform and archive name for that version. Export writes the named archive
under `WORK`. Keep the Control executable, build record and wheelhouse
together in the Control supply.

```bash
SIM_CONTROL_SUPPLY="$WORK/control/output/native"
cd "$ONBOARD_SRC"
"$CPYTHON_ROOT/bin/python3.12" -B -m build.release_assets linux-release-name --release-version "$VERSION"
"$CPYTHON_ROOT/bin/python3.12" -B simulation/export_release.py \
  --profile "$SIMULATION_PROFILE" --materials "$SIMULATION_RELEASE_MATERIALS" \
  --materials-sha256 "$APPROVED_SIMULATION_RELEASE_MATERIALS_SHA256" \
  --executable console "$WORK/console-target/release/onboard-console" \
  --executable control "$SIM_CONTROL_SUPPLY/bin/onboard-simulation-control" \
  --executable skill "$WORK/skill-target/release/onboard-skill-execution-runtime" \
  --wheelhouse "$SIM_CONTROL_SUPPLY/wheelhouse" \
  --release-version "$VERSION" --output-directory "$WORK"
```

The executable paths are local to this build. The exporter reads the approved
Profile unchanged, checks the executable digests and the Control build record,
then writes portable executable paths into the output. Omit an override when
the Profile already points to the correct executable. Reuse the same source
and input digests when verifying the archive in a fresh directory.

When sourcing geometry from a separate Description projection, also pass
`--description` with its `runtime-geometry/` directory and
`--description-sha256` with the approved manifest hash. It must match the
profile's `description/manifest.json` digest. The exporter checks the scene
against the Control supplier's scene loader and packages the verified runtime
files, bytecode, private Python dependencies, and licenses.

## Simulation Profile

The launcher reads a JSON profile with `schema_version: 1`. Build it from the reviewed M3.2 inputs and the matching Robot Control and Skill Execution configurations. Give each concurrent instance its own state directory and loopback port.

| Field | Contract |
| --- | --- |
| `runtime_directory`, `state_directory` | Runtime parent and persistent directory for original Task and Control ledgers and service logs. Service accounts must be able to traverse the runtime parent. The launcher controls access to each private run directory. |
| `startup_timeout_ms`, `shutdown_timeout_ms` | Bounds for startup phases and supervised shutdown. |
| `cpu_affinity` | Optional, disjoint nonempty `control` and `services` Linux CPU lists within the launcher's current mask. Control, policy inference, and the plant use `control`. The launcher, UI, services, and Rust snapshot and motion observers use `services`. |
| `executables` | Absolute or Profile-relative paths for `control` and `console`. Provide `skill` when enabling skills. Set `realtime_relay` for Realtime voice and use an absolute path for `s2_node` when configured. |
| `browser` | Optional. Supply an argument array starting with the browser's absolute executable path. The launcher expands `{profile}` to a separate browser directory and appends the loopback URL. |
| `console` | Loopback `port`, HTTP `workers`, and `io_timeout_ms`. A Web Console configured for motion needs at least three HTTP workers for regular requests, withdrawal, and device readback. |
| `console.media` | Optional. Give each Console media option and its arguments as one string array. Use `--camera-preview` for the main image, `--tactile-preview` for each tactile image, `--tactile-state` for pressure and contact, and `--tactile-electrode` for electrode labels. Use absolute socket paths accessible to the Console. From the extracted runtime directory, run `bin/onboard-console --help` for argument order and units. |
| `camera_provider` | Optional. Set `config` to a locked camera configuration under `payload/` and assign a dedicated service `uid`. Point `executables.camera_provider` to the matching `onboard-simulation-camera`. The launcher supplies the main image stream. Use `console.media` for other streams. |
| `services` | Supply `control_uid`, `console_uid`, and the shared `service_gid` for joint control or Realtime. Set a distinct non-root `browser_uid` when this Profile starts a desktop browser with separate service identities. Run the supervising launcher with effective UID 0 when using separate identities. |
| `payload` | Source `directory` and `sha256` map keyed by relative member path. Lock the scene manifest and initial pose for every launch, plus the head actuator file for single-motor control. The scene manifest inventories the geometry and other scene assets. Skill profiles also lock each configured policy model, manifest, and transition reference under `payload/`. |
| `control`, `control_source` | Required Control configuration binds axes and limits, clock budgets, receipt capacity, and the stopped-velocity criterion. For skills, add `control_source` with a dedicated `identity` and `generation`. Set `control.control.device.policy_setup` to bind ONNX Runtime and the `same_step` attitude source. |
| `skill`, `motion_actions` | Optional when `operator_joint` is set. To enable skills, supply a managed Skill Runtime Profile v5 and Console actions with `contract_id`, `version`, and `goal`. The action, its single direct Skill entry, and the Control mode share the same ID. Give Walk methods velocity targets and transition methods exactly one Boolean `true` target. Supply each motion entry's report-bound `evidence` as a locked path under `payload/`. The launcher consumes that input before passing the remaining configuration to Skill Runtime. Skill readback concurrency plus two execution and settlement connections must fit the Control Skill endpoint. |
| `scene` | Required path `payload/scene/scene.json`. |
| `initial_pose` | Required relative path to a frozen pose under `payload/` with a matching SHA-256 in the payload inventory. Assign one initial pose to the world. |
| `motion` | Required for skills. Set `machine`, `reference_frame`, `reference_point`, `calibration_version`, and `max_age_ms` for original motion evidence. For transition actions, `transition_ground_geom` names the fixed scene plane used to measure the height of the floating base origin. |
| `s2_host` | Required for configured S2 methods. `entry` names a locked `payload/` member. `settings` follow S2 Host schema 1 and include the frame limit, authority module, and credential file. |
| `control_observation` | Required for configured Skill Runtime joint observations. Supply the Robot Control permit's `capacity` and `check_period`. |
| `console.control_idle_ms` | Console idle timeout in milliseconds. Required for manual motion or single-joint control. |
| `operator_joint` | Optional. Enable single-motor control under `services.console_uid` with a dedicated `source`, a read-only `observation`, and an untracked `joint` `mode`. Set `head_axes` here or at the top level to a locked actuator file under `payload/`. If both fields are present, their paths must match. |

When reusing a custom profile from an earlier release, move its existing
`operator_joint.idle_ms` value to `console.control_idle_ms` and remove the old
key. Keep the value in milliseconds. For manual motion without single-joint
control, set `console.control_idle_ms` directly and omit `operator_joint`.

### Joint mapping and head actuators

In all four bundled profiles, `tracking.policy.joints` maps the policy's
`left_elbow_pitch_joint` and `right_elbow_pitch_joint` to the Fleet's
`left_elbow_joint` and `right_elbow_joint`, respectively. Keep these mappings
and use the locked MJCF that comes with the profile.

Single-joint control exposes 26 Fleet axes, including head yaw, pitch, and
roll. All use the same grant, position target, feedback, and numbered
handback. The locomotion policies use the 23 body axes in `joint_order`.
The scene's `gimbal_joints` defines the head axes and their order. The locked
`head_axes` file uses `schema_version: 1` and defines `pitch`, `yaw`, and `roll`.
Each axis has `home_rad`, `range_rad`, `max_speed_rad_s`, `max_torque_nm`,
`kp_nm_per_rad`, `kd_nm_s_per_rad`, `centering_stiffness_nm_per_rad`, and
`passive_damping_nm_s_per_rad`. After a single-joint stop, MuJoCo continues
the passive response while Control checks velocity and torque for handback.

When building from source, copy the selected checkout’s
`simulation/inputs/head-actuators-with-passive.json` to `payload/gimbal/head-actuators-with-passive.json`. Set
`operator_joint.head_axes` to that path and record its SHA-256 in each
profile's `payload.sha256`. If the settings change, qualify each affected start
pose again before exporting. The settings contribute to the calibration and
motion protection digests.

`control.hardware.scenario` can select actuator settings, `support_geoms`,
`self_collision`, and `actuation_delay_steps`. The frozen scene supplies the
robot geometry, identified actuator parameters, and the physics grid. Delay is
in physics substeps and may be at most one Control period.

The locked scene can also configure `simulation.body_joint_backlash_rad`
and `simulation.multi_ccd`. Policy feedback includes configured encoder
play, while rendering and return to the stand use the physical joints.

Use `scenario.mode_actuation` to bind `kp_fw`, `kd_fw` and `delay_steps`
to individual Control modes. A mode may also set `vin` and select its
support geometry and CCD settings. Control applies these settings before it
enables the actuators. An optional `entry_targets_rad` seeds actuator history
and the delay queue at the first authorized locomotion tick. During a receiver handoff, the
selected command applies the receiving mode's proportional gain and preserves
the delay queue. Both stages use the same derivative gain. Control resolves the
receiver from the tracking policy's `terminal.receiver_mode`. If
`mode_actuation` is set, it must cover all tracking modes.

For a velocity policy, `delay_actor_body_one_tick` delays the actor's
angular velocity and projected gravity. Protection uses live feedback.
`min_home_gravity_alignment` sets the ongoing orientation guard.
`home_ramp` sets the duration and position threshold for a smooth move
from measured joint angles to the policy HOME before the actor starts.

Set `terminal.kind` to select how the motion ends. `endpoint_hold` keeps the
Bipedal to Quadrupedal Transition policy running at the endpoint until the
measured state settles. `receiver_handoff` blends the Quadrupedal to Bipedal
Transition policy into zero-command Bipedal Walk once the measured state
settles. Both rules require `settling` limits for duration, timeout, gravity,
angular speed, and sample continuity. `receiver_handoff` also requires
`receiver_mode`, `duration`, and `standing_joint_error_rad`, and uses the
receiving mode's posture envelope during the blend. Control records completion when
the device adopts the corresponding command. A finite plan can use
`fixed_pose` with a receiving mode, a duration, and a compensation factor.

Motion evidence binds the scene digest, initial pose digest, selected
scenario, and any configured transition ground geometry. Each Control mode
reports the digest of its loaded model.

### Skill admission

When the profile configures skills, the launcher checks the installed Skill
Library, report and evidence digests before starting services. Qualification
binds the selected Skill method, binding, Control materials, control grid,
scene, motion source and calibration.
Every installed Task method that references a motion Entry must match its
approved direct method and binding.

With `operator_joint` enabled, Control and the Console can start when skill
material is missing or fails qualification. The launcher reports the failure
and uses the single-motor configuration with the locked scene, initial pose,
head actuator file, and shared Control runtime and protection settings.
The Skill Library, Skill Runtime, policy models, and ONNX Runtime are used by
the skill path. A profile without `operator_joint` requires qualified skills
to start.

When both controls are configured and qualified, the Console starts before
Skill Runtime. Skills are available once Skill Runtime is ready. If Skill
Runtime fails to start or exits, the launcher keeps healthy Control and
Console services running. Robot Control still owns the device decision.
An active or unsettled skill grant can block a motor grant until Control
confirms handback for the original generation.

Control cold-loads each selected policy
and reports its tracking grid, Fleet receipt capacity, and any transition
schedule. The tracking grid must cover the approved plan. The configured
Fleet receipt capacity must also include the preceding `HoldAndEnable`
receipt. Fleet checks the remaining capacity again when admitting a plan.

Each new execution retains its own run binding in device receipts.

Bounded simulation evidence binds each selected skill and its approved
targets. After qualification, the launcher enables `bounded_simulation` in
the generated Skill Runtime configuration and checks it before startup.
Idle time at the Console does not consume a task's budget. Skill Runtime
applies `skill.limits.task_window_ms` when it admits a bounded task.

For a Skill source in `skill.observation_sources`, use `kind: robot_control_joint`
and a joint from `control.hardware.joints`. The launcher derives the axis ID,
world binding, and feedback-only socket. Use distinct names for joint and
motion sources. Other source fields follow the Skill Runtime
contract.

S2 methods use `decision.kind: "s2"` with approved `memories`. Keep the S2 Host
bundle layout and lock its entry, package manifest, and imported authority
files in `payload.sha256`. In `s2_host.settings`, set `frame_bytes` once and
reference `authority_module` under `payload/`. The launcher derives the private
socket and release digest from the Skill Library binding and matches the two
providers' `check-config` reports before startup. The Host reads its own
`credential_file` and completes its readiness barrier before Skill Runtime
starts. Production Assistant voice and field Recall require their own confirmed
inputs and acceptance evidence.

### Simulated camera

For a configured `camera_provider`, use the matching Linux simulation camera
build, the host's `libEGL.so.1`, and a driver that supports headless EGL
OpenGL. Build from the clean Onboard release checkout with the locked HWI
archive and prepared offline Cargo inputs.

```sh
"$SIM_VENV/bin/python" simulation/camera_supply.py --output "$SIM_CAMERA_SUPPLY"
(cd "$SIM_CAMERA_SUPPLY" && sha256sum --check --strict SHA256SUMS)
```

Set `SIM_CAMERA_SUPPLY` to a new output directory and point
`executables.camera_provider` to its `bin/onboard-simulation-camera`. The
build record identifies the Cargo lock, HWI SDK, Onboard revision, and ELF
digest. The executable contains the renderer.

The camera configuration uses `schema_version: 1`, `stream`, `sensor_entity`,
`parent_body`, `position_m`, `xyaxes`, `vertical_fov_deg`, `width_px`,
`height_px`, `stride_bytes`, and `frame_interval`. The pose is relative to
`parent_body`. Use `world` for a fixed camera. `xyaxes` gives two orthogonal
unit axes, and the camera looks along its local negative Z axis.
`frame_interval` gives seconds and frames, in that order. Use NV12-compatible
dimensions and stride.

The launcher verifies the camera binary and build record, then uses the same
verified copy for configuration checks and startup under the dedicated UID.
The camera reads poses from the current simulation instance and renders a
separate scene copy. Once the first frame is ready, the named stream appears
in the Assistant canvas. If pose data becomes unavailable, the camera clears
the stale frame and resumes on the same binding when poses return. Leave
`camera_provider` unset to use the laptop camera entry.

### Realtime voice

Supply the matching Linux x86-64 Console and `onboard-realtime-relay` from
the same approved application revision. To enable voice, add a `realtime`
object to the Simulation Profile:

| Field | Contract |
| --- | --- |
| `relay_uid` | Dedicated non-root relay UID, distinct from all other simulation service UIDs. |
| `credential_directory` | Absolute deployment-provisioned directory owned by the relay UID with no group or other access. It contains the approved `qwen-realtime` credential file. |
| `settings` | The relay's approved `endpoint`, `model`, `voice`, `io_timeout_ms`, `turn_timeout_ms`, and `max_turns`. The launcher supplies the relay version, Unix socket, and Console UID. |
| `retained_turns`, `retention_ms` | Console capacity and retention for original voice request recovery. |

Run the supervising launcher with effective UID 0 so it can start the services
under their assigned identities. Authorize the Console UID in the Skill
Runtime Profile. The launcher qualifies the relay config and the Console's
expected endpoint before starting services. It creates a private persistent
voice state directory for the Console and passes `CREDENTIALS_DIRECTORY`
only to the relay. The relay starts before the Console. If it exits after
startup, the launcher reports the voice outage and continues supervising the
existing Task and Control services.

Validate provider connectivity from the relay service account in its actual
network environment. Confirm DNS resolution of the approved WSS hostname
and TCP reachability to the preferred resolved address. Use the endpoint
hostname for SNI and the system CA store for certificate verification. DNS
resolution, TCP, TLS, and the WebSocket upgrade share the configured
`settings.io_timeout_ms` budget. Verify that the deployed relay opens an
authenticated provider session.

Use the Console's [Assistant voice controls](../apps/docs/realtime-voice.md)
for recording, playback, and direct skill commands. The Console sends a
clear voice command through the same Task Runtime as the Skills panel.

## M3.2 motion functions

A motion profile selects the ONNX model and manifest for each action under
`payload/models/` and a shared reference for posture transitions.

A launch creates one world at the selected pose. For each action, the Console, direct Skill method and Control mode use the same action ID. A transition also sets that ID in `tracking.policy.transition.direction`. Control qualifies the model, reference and live entry conditions before enabling motion.

Both walking modes declare `mg_command_semantics=forward_m_per_s,lateral_m_per_s,yaw_rad_per_s`. Under `tracking.policy.entry`, supply `projected_gravity`, `gravity_error_rad`, `joint_error_rad` and `angular_speed_rad_per_s`. Control compares current feedback with this envelope and the model's HOME. For transitions, the motion provider reports the last adopted physics step, sample time, height above the configured ground plane and body-frame gravity.

A frozen `initial_pose` JSON file declares `joint_positions_rad` keyed by
scene joint name, `root_position_m` with three values, and
`root_orientation_wxyz` with four values. The launcher and plant verify the
pose file SHA-256. Prepare the pose from the approved measured posture or
the qualified Walk HOME during input preparation. Record the source asset
and digest alongside the generated pose digest. Rust Control separately
loads and qualifies each ONNX model and manifest.

Qualify each action on the target profile whenever its approved inputs change.

| Skill ID | Display name | Configuration | Qualification checks |
| --- | --- | --- | --- |
| `bipedal_walk` | Bipedal Walk | Supply the command-qualified ONNX, manifest, and matching one-step task binding. The policy derivative records the source model's HOME as the explicit action offset while preserving its graph. The Rust Walk loader, MuJoCo world, and Console support the configured mode and task. | Verify commanded motion within the configured limits and use continuous feedback to confirm unpowered handback. |
| `quadrupedal_walk` | Quadrupedal Walk | Supply the command-qualified ONNX, manifest, independent joint order, HOME, and root pose. The same loader, world, and Console support the configured mode and task. Record any simulation target-limit derivative separately from its source bytes. | Confirm that the profile applies the approved limits. Verify handback and measure end-to-end command timing. |
| `bipedal_to_quadrupedal` | Bipedal to Quadrupedal Transition | Configure the forward direction, locked reference, and entry and tracking limits under `tracking.policy.transition`. Bind the verified transition method and terminal posture source. | Use feedback from the same world to confirm that the robot settles in the quadrupedal posture before handback. |
| `quadrupedal_to_bipedal` | Quadrupedal to Bipedal Transition | Configure the reverse direction, locked reference, and entry and tracking limits under `tracking.policy.transition`. Bind the verified transition method and terminal posture source. | Use feedback from the same world to confirm that the robot stands and the device adopts the zero-command Bipedal Walk receiver. |

Record the source model, deployed model, and manifest SHA-256 values in the
artifact and profile records. Both deployed Walk models carry the command
semantics required by the Rust loader. The loader rejects transition models
at a Walk mode.
Control generates `phase,target_pitch_rad,target_height_m` within each
authorized transition activation.
Use actual feedback from the same world to qualify the source pose between
actions. Startup and model queries establish the deployment identity. Motion
and handback require separate evidence. Use the approved Board Profile on RK3576.

## Stop and read back settlement

Press Ctrl+C in the launch terminal or send SIGTERM to the launcher. Closing
a browser started by the launcher also ends that session. The launcher stops
the services it started in reverse order. With single-motor control and a
running Skill Runtime, Skill Runtime stops before the Console, and Control
stops last. A profile without single-motor control stops the Console before
Skill Runtime, then Control. A running Realtime relay stops before Skill
Runtime. A running S2 Host stops after Skill Runtime and before Control.
If a required service fails to drain, the launcher exits with an error.
Logs and original receipts remain in `state_directory`.

During a Walk slot, the device write, physics steps, and feedback sampling
share the original Control deadline. Joint feedback and inertial feedback are
from one step. The Console reads the latest immutable pose frame without
taking the physics lock. A preview failure does not complete or cancel
an already admitted Task.

The body pose and 26 joint angles share one `sampled_at_ns`.
`angular_velocity_rad_s` reports local XYZ angular velocity in rad/s.
`projected_gravity` is the unit gravity vector in the same frame.

Bounded Walk plans include a zero-speed phase. During single-joint jog and
release, the stand supports the base at the installed `initial_pose` while
MuJoCo continues solving the joint physics. During a locomotion run, the stand
releases on the first authorized physics step after the body joints are
granted, enabled, and given a target. Each walk or transition runs separately
in that session's world.

During a walk, **Stop** and **X** set all three velocity components to zero.
The run stays active so you can adjust the speed again. A transition runs
once and holds its final posture. Falls leave the robot in the simulated
posture. A lost connection, invalid feedback, or a protection stop follows
the normal Control stop and handback procedure.

To request a return to the starting stand, select **Cancel skill** on the original run. Robot Control fences that run’s writer and checks that no newer writer has taken over. It disables torque, restores and verifies the starting pose in the same world, then confirms handback on the original numbered release. The physics clock and step count continue.

You can still cancel a protected run or one that has already handed back
control while its original generation remains eligible. A pending receipt
or `Closed(false)` leaves handback unconfirmed. After a disconnect, reopen **Run history**, enter the original **Task ID**,
select **Look up**, then **Check device release**. After a normal shutdown,
the original Acquire receipt can confirm handback once Control verifies
continuous torque-off feedback. A return to the starting pose has its own
explicit cancellation receipt. Wait for confirmed handback before starting
another action on that device.

A new launch creates
a new world and run binding. The existing ledger retains prior Task and Control
results, and a prior grant that still occupies the physical scope blocks new
authorization. A fresh world's initial pose cannot settle the old grant. Use a
separate state directory for a new independent trial. Use the approved M3.2
configuration and actual device feedback for board qualification.
