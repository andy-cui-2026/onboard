<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Run the M3.2 simulation

On a Linux x86-64 development host, Onboard runs the Rust control stack against
one MuJoCo 4.0.1 world. The Web Console uses the same Task API as the Board
Runtime. Its Robot 3D Canvas reads immutable pose frames from the simulation
world.

## 安装 Linux 桌面发行包

这是运行仿真的最快方式。需要 Linux x86-64、glibc 2.35 或更新版本、
带共享 `libpython3.12.so.1.0` 的 CPython 3.12、本机浏览器，以及能以
UID 0 运行监督进程的 `sudo` 或同等服务管理器。运行包内含私有 Python
依赖、四姿 Profile、场景和配套 Skill Library，可离线运行，无需 pip、虚拟环境或云端凭据。

从实际桌面运行版 Release 下载 `mujoco-runtime.tar.gz`，再将发行正文的整包摘要
设为 `RUNTIME_SHA256`。当前公开的模型版 v0.1.0 提供 URDF、MJCF 和 ONNX 三份模型，
运行包的版本和摘要以运行版发行页为准。
[Onboard Releases](https://github.com/mimicverse/onboard/releases) ·
[M3 Robot Models v0.1.0](https://github.com/mimicverse/onboard/releases/tag/m3-linux-v0.1.0)

在下载目录运行以下命令。短父目录给 Unix socket 路径留空间，`0755` 的父目录和
`0711` 的 `runtime` 目录允许服务账号遍历。

```sh
printf '%s  %s\n' "$RUNTIME_SHA256" mujoco-runtime.tar.gz | sha256sum --check --strict &&
install_parent=$(mktemp -d /var/tmp/m3.XXXXXX) &&
chmod 0755 "$install_parent" &&
tar -xzf mujoco-runtime.tar.gz -C "$install_parent" &&
INSTALL_ROOT="$install_parent/onboard-simulation" &&
cd "$INSTALL_ROOT" &&
sha256sum --check --strict SHA256SUMS &&
install -d -m 0711 runtime
```

在解包根目录运行下面的命令，默认加载双足起姿。随包 `services` 为 Control 和
Console 指定不同的运行身份。先从当前用户的 PATH 取得解释器路径，再交给 `sudo`。

```sh
python_bin=$(command -v python3.12) &&
sudo -- "$python_bin" -I -S -B simulation/launch.pyc --profile profile.json
```

未配置 `services` 的 Profile 可以直接启动：

```sh
python3.12 -I -S -B simulation/launch.pyc --profile profile.json
```

保持启动终端开启。launcher 就绪后打印 `Console origin`，直接在本机浏览器
打开这个环回地址。使用现有浏览器时可省略 `browser` 和 `browser_uid`。关闭标签
只离开页面，用启动终端的 Ctrl+C 结束仿真。

Profile 配置了 `browser` 时，launcher 会把同一地址直接打开到可见桌面浏览器。
关闭 launcher 启动的浏览器也会结束本次运行。
打开桌面浏览器时保留桌面会话的 `DISPLAY`、`XAUTHORITY`、`WAYLAND_DISPLAY`
和 `XDG_RUNTIME_DIR`，将 `browser_uid` 设为当前桌面用户。

### 选择起姿

四姿发行包默认用 `profile.json` 启动双足站姿。切换起姿时先退出仿真，
再从同一个解包目录把对应路径直接传给 `--profile`。

| 要体验的技能 | `--profile` 路径 |
| --- | --- |
| 双足走 | `profile.json` |
| 四足走 | `payload/start-profiles/quadrupedal-home/profile.json` |
| 双足转四足 | `payload/start-profiles/standing-measured/profile.json` |
| 四足转双足 | `payload/start-profiles/gorilla-measured/profile.json` |

例如，从四足起姿启动：

```sh
sudo -- "$python_bin" -I -S -B simulation/launch.pyc \
  --profile payload/start-profiles/quadrupedal-home/profile.json
```

随包起姿使用解包根目录下的运行文件，自配 Profile 的相对路径以其文件所在目录为准。

### 可选 Assistant 语音

按同版运行交付的说明安装并核验同源 Relay。在解包根保存独立的语音 Profile，
为其配置 `executables.realtime_relay` 和 `realtime`。使用自己的 WSS 地址、模型、
音色和独立 Relay UID，把 `qwen-realtime` 凭据保存在 Relay 私有目录，启动命令的
`--profile` 指向这份语音 Profile。字段和凭据约定见 [Realtime voice](#realtime-voice)。

<a id="准备宿主和供件"></a>

## 从固定源码构建并运行

构建各程序需要 Git、Bash、rustup、C 编译器和链接器、系统开发头文件、binutils，
以及带共享库和 `venv`、`pip` 的 CPython 3.12。Rust 版本由各检出的
`rust-toolchain.toml` 固定。为复现已发二进制的摘要，还需使用该版本记录的
编译环境和构建输入。先确认 `cargo`、`rustc` 和 `python3.12` 在当前终端的
PATH 上。通过 rustup 安装时，应先按其安装提示加载环境，再设置构建用的空
`CARGO_HOME`。

### 取得同版输入

用当次 `release.json` 中 `executables.console`、`executables.control` 和
`executables.skill` 的仓库、完整提交和树固定三个检出。对每条记录，把
`SOURCE_REPOSITORY`、`SOURCE_COMMIT`、`SOURCE_TREE` 和目标目录 `SOURCE_DIR`
设为对应值后执行：

```sh
git clone "https://github.com/$SOURCE_REPOSITORY.git" "$SOURCE_DIR" &&
git -C "$SOURCE_DIR" switch --detach "$SOURCE_COMMIT" &&
test "$(git -C "$SOURCE_DIR" rev-parse 'HEAD^{tree}')" = "$SOURCE_TREE"
```

使用你要运行的发行版记录中的提交。公开模型版提供几何和策略原料，
完整源码复建还需要以下同版输入。

| 输入 | 获取和核验 |
| --- | --- |
| Rust SDK 与第三方 crate | 从固定检出的 `build/inputs/`、Control 的 `inputs/` 与 `simulation/inputs/`、Skill 的 `inputs/` 读取原归档和锁。Onboard 的 `build/inputs/onboard-robot-control-sdk-*.crate` 提供同版公开 Control SDK。Cargo 或 Onboard 的归档准备入口按锁从 crates.io 下载第三方 crate。 |
| Python wheelhouse | 从同版 Robot Control 供件取得 `wheelhouse/`，以 `simulation/mujoco/requirements-linux-x86_64-cp312.txt` 的版本和 SHA-256 为准。也可从 PyPI 下载锁定的 MuJoCo Core 和 NumPy wheel，再从同版发行输入取得 Actuator Model wheel。Actuator Model 1.4.0 没有 PyPI 下载，使用 sdist 时须按该版构建记录生成同摘要 wheel。 |
| 已批准的仿真数据 | 已校验的同版运行包包含场景及网格、执行器参数、四个起姿、策略和转姿轨迹、ONNX Runtime 动态库与许可、Wasm、Skill Library、资格报告和证据。显式配套输入也须保留相同的目录、批准 Profile 和摘要。 |
| 完整封包身份 | 封包时使用与所选 Profile 匹配的 `export-materials.json`、原 Control 构建记录及配套源身份。镜像和私有工位目录无需挂载。各内容的取得位置以该版本的对应源码和材料清单为准。 |

只取得三个公开模型归档时，可以检查模型；启动和封包还需要表中的配套输入。

手动准备 wheelhouse 时，在 Linux x86-64 上将 `CONTROL_SRC` 和 `SIM_WHEELHOUSE`
分别设为 Control 检出和 wheelhouse 的绝对路径。下载后把同版 Actuator Model
wheel 放入同一目录。Control 构建会按完整 requirements 核验这三个文件。

```bash
mkdir -p "$SIM_WHEELHOUSE" &&
public_requirements=$(mktemp) &&
sed '/^actuator-model==/d' \
  "$CONTROL_SRC/simulation/mujoco/requirements-linux-x86_64-cp312.txt" > "$public_requirements" &&
python3.12 -m pip --isolated download --index-url https://pypi.org/simple \
  --only-binary=:all: --require-hashes -r "$public_requirements" -d "$SIM_WHEELHOUSE" &&
rm "$public_requirements"
```

### 从源码构建三个程序

在同一个 Bash 里执行以下步骤。把 `ONBOARD_SRC`、`CONTROL_SRC`、`SKILL_SRC`
设为各自干净检出的绝对路径，`SIM_WHEELHOUSE` 设为同版 wheelhouse 的绝对路径。
`INSTALL_ROOT` 使用已校验的同版数据目录，例如前一节的解包根。联网预取锁定输入后，
三个正式构建命令均离线使用锁。

```bash
set -e
BUILD_ROOT=$(mktemp -d /var/tmp/m3src.XXXXXX)
chmod 0755 "$BUILD_ROOT"
export CARGO_HOME="$BUILD_ROOT/cargo"
mkdir "$CARGO_HOME"
SIM_VENV="$BUILD_ROOT/venv"
python3.12 -m venv "$SIM_VENV"
CONTROL_SDK="$ONBOARD_SRC/build/inputs/onboard-robot-control-sdk-0.1.0.crate"

(
  cd "$CONTROL_SRC"
  ci/prepare.sh --all
  cargo fetch --locked --manifest-path simulation/control/Cargo.toml \
    --target x86_64-unknown-linux-gnu
  "$SIM_VENV/bin/python" ci/build_simulation.py --python "$SIM_VENV/bin/python" \
    --control-sdk "$CONTROL_SDK" --wheelhouse "$SIM_WHEELHOUSE" \
    --target-dir "$BUILD_ROOT/control-target" --destination "$BUILD_ROOT/control"
)
(cd "$BUILD_ROOT/control" && sha256sum --check --strict SHA256SUMS)

(
  cd "$SKILL_SRC"
  python3.12 -B ci/prepare.py
  cargo fetch --locked --manifest-path runtime/Cargo.toml --target x86_64-unknown-linux-gnu
  CARGO_TARGET_DIR="$BUILD_ROOT/skill-target" ci/build_runtime.sh
)

build_application() (
  cd "$ONBOARD_SRC"
  source apps/build/application.sh
  select_application "$1"
  stage="$BUILD_ROOT/$1"
  mkdir "$stage"
  CARGO_ARCHIVES_FETCH=1 prepare_application "$stage"
  export CARGO_TARGET_DIR="$stage/target"
  CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; printf '%s' "${app_remap[*]}")
  export CARGO_ENCODED_RUSTFLAGS
  application_cargo --config "$stage/cargo.toml" build --release --locked --offline -p "$app_package"
)
build_application console
```

`build_application realtime-relay` 可另建同版 Assistant Relay。Skill 的 SDK
归档和双架构正式供件从其发布入口 `ci/board_intake.py --build-release` 生成；
上面的 `ci/build_runtime.sh` 只生成本机运行所需的 Linux 程序。

复建已有发行组合时，Control 使用该版原 SDK 归档。即使 SDK 版本号相同，从另一
提交重新打包也会改变其来源记录，可能得到不同的 Control ELF。

### 用源码构建的程序启动

复用已有批准数据时，先核对重建的 Control 和 Skill Runtime 的实际 ELF SHA-256。
两者须与原来通过资格核验的制品相同；如果内容变化，需要为新制品生成匹配的
资格报告和 Library。再把三份重建程序的实际路径写进一份新的 Profile。
下面以解包根的默认 Profile 为例。

```bash
SIM_CONTROL_SUPPLY="$BUILD_ROOT/control"
"$SIM_VENV/bin/python" -m pip --isolated install --no-index \
  --find-links "$SIM_CONTROL_SUPPLY/wheelhouse" --only-binary=:all: --require-hashes \
  -r "$SIM_CONTROL_SUPPLY/simulation/mujoco/requirements-linux-x86_64-cp312.txt"

"$SIM_VENV/bin/python" -B - "$INSTALL_ROOT" "$BUILD_ROOT" <<'PY'
import hashlib
import json
from pathlib import Path
import sys

installed, build = (Path(path).resolve(strict=True) for path in sys.argv[1:])
release = json.loads((installed / "release.json").read_bytes())
profile = json.loads((installed / "profile.json").read_bytes())
rebuilt = {
    "console": build / "console/target/release/onboard-console",
    "control": build / "control/bin/onboard-simulation-control",
    "skill": build / "skill-target/release/onboard-skill-execution-runtime",
}
for role, path in rebuilt.items():
    with path.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    print(f"{role} {digest} {path}")
    if role in {"control", "skill"} and digest != release["executables"][role]["sha256"]:
        raise SystemExit(f"{role} differs from the approved release")
    profile["executables"][role] = str(path)
with (installed / "profile-from-source.json").open("x", encoding="utf-8") as output:
    output.write(json.dumps(profile, indent=2) + "\n")
PY

install -d -m 0711 "$INSTALL_ROOT/runtime"
cd "$ONBOARD_SRC"
sudo -- "$SIM_VENV/bin/python" -B simulation/launch.py \
  --profile "$INSTALL_ROOT/profile-from-source.json"
```

### 从已批准输入导出完整发行包

完整包需要上表中的运行载荷和资格材料。若复用已经解包的同版数据，保留原目录，
让 `SIMULATION_PROFILE` 指向这个数据根的批准 Profile。ONNX Runtime 同目录保留
该版本原许可证和第三方声明，按 `ort-license` 和 `ort-notices` 的资产名锁入
`payload.sha256`。场景的 `scene/scene.json` 记录 URDF、MJCF、执行器参数及
网格的相对路径和摘要。

在干净的固定 Onboard 检出中，使用上述已锁定的 CPython 环境。将批准的
Profile 和实际制品来源写入由 `SIMULATION_RELEASE_MATERIALS` 指定的
`export-materials.json`，并以批准的材料摘要设定
`APPROVED_SIMULATION_RELEASE_MATERIALS_SHA256`。材料 schema 为 `1`，包含原
`profile_sha256` 和 `executables`。各活动 Linux 制品按 Profile 的键登记，
每条给出 `repository`、`source_commit`、`source_tree` 和 `sha256`。
`control` 直接使用供方的 `control-material.json`，包括原 `build.json` 的摘要
`source_build_record_sha256`。同时登记 `console` 和 `skill`，
启用语音时登记 `realtime_relay`。配置仿真主图时，使用
`camera-material.json` 的原件登记 `camera_provider`。导出器将批准的
相机配置、ELF 和 `bin/camera-build.json` 纳入同一发行归档和校验清单。
发行时按实际入口选定 Profile。使用现有浏览器时省略 `browser`。自动打开桌面时，
填写 Chromium 的绝对路径、`--user-data-dir={profile}` 和可见浏览器参数。
导出时使用 Linux x86-64 CPython 3.12，提供锁定的 wheelhouse。

```sh
cd "$ONBOARD_SRC"
"$SIM_VENV/bin/python" simulation/export_release.py \
  --profile "$SIMULATION_PROFILE" --materials "$SIMULATION_RELEASE_MATERIALS" \
  --materials-sha256 "$APPROVED_SIMULATION_RELEASE_MATERIALS_SHA256" \
  --wheelhouse "$SIM_CONTROL_SUPPLY/wheelhouse" --output "$BUILD_ROOT/mujoco-runtime.tar.gz"
```

若从独立的 Description 供件取几何，同时追加 `--description`（包含
`manifest.json` 的 `runtime-geometry/` 目录）和 `--description-sha256`
（该清单的批准 SHA-256，须与 Profile 中 `description/manifest.json` 的摘要一致）。
导出器按清单复制场景成员，用本次 Control 供件的场景读取器校验归档内容。启动器
按供方构建记录的摘要核验 ELF 和运行文件，加载本次运行目录中已核对的字节码。

归档包括 launcher 字节码、`profile.json`、`release.json`、`SHA256SUMS`、按
wheel 哈希安装的应用私有 Python 字节码、动态库、数据和许可，以及 Linux 制品、
Skill Library 和已核验的场景、模型。原 wheel 是封包输入。Control 与其
`build.json` 同目录，归档记录构建原件摘要和 Python 版本。安装步骤使用解包根内的
`runtime` 与 `state`。指定宿主绝对路径时，应预置 Profile 需要的目录、宿主程序和可选凭据。

## 操作 Web Console

Use an absolute path to the approved Profile. The launcher verifies and stages
its payload, then publishes the loopback origin. It also opens that origin in the desktop browser when configured.
Select a configured skill in the Console's Motion panel to submit a Task. The Console
can look up the task by task ID or by the original submission ID. Its withdrawal
action uses that same original submission ID. Withdrawal can prevent admission
or cancel an admitted task. Use **Check device handback** to read the original
Control receipts. The Task state, the original Release, and the later Acquire
settlement have separate readbacks. A ready Console with a rendered robot model
establishes startup and preview. Motion and safe handback require execution
receipts and separate physical evidence.

## Simulation Profile

The simulation launcher accepts JSON `schema_version: 1`. Build the Profile
from the reviewed M3.2 inputs and versioned Control and Skill configurations.
Concurrent instances require separate state directories and loopback ports.

| Field | Contract |
| --- | --- |
| `runtime_directory`, `state_directory` | Runtime parent and persistent directory for original Task and Control ledgers and service logs. Service accounts must be able to traverse the runtime parent. The launcher controls access to each private run directory. |
| `startup_timeout_ms`, `shutdown_timeout_ms` | Bounds for startup phases and supervised shutdown. |
| `cpu_affinity` | Optional, disjoint nonempty `control` and `services` Linux CPU lists within the launcher's current mask. Control, policy inference, and the plant use `control`. The launcher, UI, services, and Rust snapshot and motion observers use `services`. |
| `executables` | Absolute or Profile-relative paths for bundled `control`, `skill`, and `console`. Set `realtime_relay` for Realtime voice. Use an absolute path for `s2_node` when configured. |
| `browser` | 可选。从 launcher 输出的本机环回地址直接打开 Console。自动打开桌面浏览器时填写以绝对可执行路径开头的参数数组。`{profile}` 展开为独立浏览器目录，launcher 在最后追加同一环回地址。 |
| `console` | Loopback `port`, HTTP `workers`, and `io_timeout_ms`. A Motion Console needs at least three HTTP workers for regular requests, withdrawal, and device readback. |
| `console.media` | 可选。为本次部署已提供的感知流配置 Console 参数，每个选项及其参数组成一个字符串数组。主图用 `--camera-preview`，左右触觉图分别用 `--tactile-preview`，压力及接触用 `--tactile-state`，电极显示名用 `--tactile-electrode`。套接字使用 Console 进程可访问的绝对路径。参数顺序和单位见 [Console 说明](../apps/README.md)。 |
| `camera_provider` | 可选。指定 `config` 为 `payload/` 下锁定的相机配置，指定独立服务 `uid`，并在 `executables.camera_provider` 指向同批 `onboard-simulation-camera`。该配置启用时由 launcher 投影唯一主图来源，`console.media` 仍可给其他感知通道配置。 |
| `services` | Supply `control_uid`, `console_uid`, and the shared `service_gid` for joint control or Realtime. Set a distinct non-root `browser_uid` when this Profile starts a desktop browser with separate service identities. Run the supervising launcher with effective UID 0 when using separate identities. |
| `payload` | Source `directory` and `sha256` map keyed by relative member path. Include the approved digest for `scene/scene.json`. The scene manifest inventories its own assets. Each configured model, manifest, and transition reference is referenced under `payload/`. |
| `control`, `control_source` | Versioned Control config and Skill Runtime source `identity` and `generation`. The config binds the frozen scene and digest, axes and limits, clock budgets, receipt capacity, and stopped-velocity criterion. `control.device.policy_setup` binds ONNX Runtime and the `same_step` attitude source. |
| `skill`, `motion_actions` | Skill Runtime managed Profile v5 and a list of Console actions with `contract_id`, `version`, and `goal`. The action, its single direct Skill entry, and the Control mode share the same ID. Give Walk methods velocity targets and transition methods exactly one Boolean `true` target. For each motion entry, supply its report-bound `evidence` as a locked path under `payload/`. The launcher consumes that input before passing the remaining configuration to Skill Runtime. The Skill readback concurrency plus two execution and settlement connections must fit the Control Skill endpoint. |
| `scene` | Required path `payload/scene/scene.json`. |
| `initial_pose` | Required relative path to a frozen pose under `payload/` with a matching SHA-256 in the payload inventory. Assign one initial pose to the world. |
| `motion` | `machine`, `reference_frame`, `reference_point`, `calibration_version`, and `max_age_ms` for original motion evidence. For transition actions, `transition_ground_geom` names the fixed scene plane used to measure the height of the floating base origin. |
| `s2_host` | Required for configured S2 methods. `entry` names a locked `payload/` member. `settings` follow S2 Host schema 1 and include the frame limit, authority module, and credential file. |
| `control_observation` | Required for configured Skill Runtime joint observations. Supply the Robot Control permit's `capacity` and `check_period`. |
| `operator_joint` | 可选。启用 Console 的逐轴控制。逐轴控制使用 `services.console_uid`，语音可独立配置。填写共用的 `idle_ms`、独立的 `source`、只读 `observation`、无 tracking 的 `joint` 模式 `mode`，以及锁定在 `payload/` 中的头部执行器配置 `head_axes`。 |

四姿 Profile 的 `tracking.policy.joints` 已将策略侧的 `model_joint`
`left_elbow_pitch_joint`、`right_elbow_pitch_joint` 分别绑定到场景侧的
`fleet_joint` `left_elbow_joint`、`right_elbow_joint`。保留配套 Profile 中的
映射，并使用其锁定的 MJCF。

启用逐轴控制后，Console 可选同一 Fleet 的 26 个轴。机身关节和头部 Yaw、Pitch、Roll
使用相同的单轴申请、目标位置、反馈和原号交还。四个 locomotion policy 仍绑定场景
`joint_order` 中的原 23 个机身轴。头轴名称和链条顺序由场景的 `gimbal_joints`
声明。锁定的 `head_axes` 文件包含 `schema_version: 1` 和 `pitch`、`yaw`、`roll`，
每个轴定义 `home_rad`、`range_rad`、`max_speed_rad_s`、`max_torque_nm`、
`kp_nm_per_rad`、`kd_nm_s_per_rad` 以及模拟机构的被动回中刚度
`centering_stiffness_nm_per_rad` 和被动阻尼 `passive_damping_nm_s_per_rad`。
停机后，MuJoCo 继续计算被动响应，Robot Control 依据实测速度和扭矩状态确认已交还。

装配 Linux 发行包时，从固定 Onboard 提交复制同一份
[`head-actuators-with-passive.json`](../simulation/inputs/head-actuators-with-passive.json)
到 `payload/gimbal/head-actuators-with-passive.json`，将其 SHA-256 写入各起姿
Profile 的 `payload.sha256`，并以这一载荷路径填写 `operator_joint.head_axes`。
头轴文件变更会更新校准与运动保护摘要。按各起姿的实际输入重新采集并绑定资格后，
使用正常导出入口生成发行包。

`control.hardware.scenario` can select actuator settings, `support_geoms`,
`self_collision`, and `actuation_delay_steps`. The frozen scene supplies the
robot geometry, identified actuator parameters, and the physics grid. Delay is
in physics substeps and may be at most one Control period. Motion evidence
binds the scene digest, initial pose digest, selected scenario,
and any configured transition ground geometry. Each
Control mode reports the exact digest of its own loaded model.

Before starting services, the launcher checks the installed Skill Library,
report and evidence digests. Qualification binds the selected Skill method,
binding, Control materials, control grid, scene, motion source and calibration.
Every installed Task method that references a motion Entry must match its
approved direct method and binding. Control cold-loads each selected policy
and reports its tracking grid, Fleet receipt capacity, and any transition
schedule. The tracking grid must cover the approved plan. The configured
Fleet receipt capacity must also include the preceding `HoldAndEnable`
receipt. Fleet checks the remaining capacity again when admitting a plan.
Each new execution retains its own run binding in device receipts.

有时限的仿真证据绑定该次安装所选的单项技能及批准目标。启动器通过资格核验后，
才在生成的 Skill Runtime 配置中启用 `bounded_simulation`，并在启动服务前校验该配置。
操作台待机不消耗动作预算。
有限任务仍由 Skill Runtime 在本次任务准入时应用 `skill.limits.task_window_ms`。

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

### 仿真主图

配置 `camera_provider` 时，使用同批 Linux 仿真相机供件，以及宿主发行版的
`libEGL.so.1` 和支持无窗口 EGL OpenGL 的驱动。相机供件从干净的发行主线构建，
复用 Onboard 已锁定的 HWI 归档和现有离线 Cargo 源：

```sh
"$SIM_VENV/bin/python" simulation/camera_supply.py --output "$SIM_CAMERA_SUPPLY"
(cd "$SIM_CAMERA_SUPPLY" && sha256sum --check --strict SHA256SUMS)
```

`SIM_CAMERA_SUPPLY` 指向待生成的供件目录。将 `executables.camera_provider`
指向其 `bin/onboard-simulation-camera`。供件记录含相机 Cargo 锁、实际 HWI SDK
和同一 Onboard 提交对应的 ELF 摘要。渲染代码已嵌入相机程序。

相机配置用
`schema_version: 1`、`stream`、`sensor_entity`、`parent_body`、
`position_m`、`xyaxes`、`vertical_fov_deg`、`width_px`、`height_px`、
`stride_bytes` 和 `frame_interval`。位姿相对于 `parent_body`，
`world` 表示场景固定相机。`xyaxes` 依次给出两个单位正交轴，相机沿局部负 Z
观察。`frame_interval` 依次给出秒数与帧数。分辨率和行宽须满足 NV12。

运行时 launcher 依据已装发行清单或独立供方原记录复算相机 ELF 和构建记录。
同一已核验的私有副本用于配置预检和启动，供方使用独立 UID 并绑定当前仿真实例。Console 就绪后，
供方从同一实例读取最新姿态，在独立场景副本中成像。首帧就绪后可以打开正常
页面，使用同一个 Assistant 画布查看具名主图。姿态短暂缺失时清除该流的旧帧，
当前绑定恢复后继续供图。普通本机体验可以省略该配置，沿用笔记本相机入口。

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

A simulation launch opens one world from the frozen initial pose and
qualifies every configured locomotion model. Each mode retains its own
observation binding, command limits, and model identity.
The launcher projects authorized motion actions from the Profile to the
Console. Both command families use the same Task API and original submission
identity. A single provider supplies Walk motion and transition posture
evidence from the original Control grids in the same world. Use the same
directional ID for a transition's action contract, verified Skill entry,
Control mode, and `tracking.policy.transition.direction`. Rust Control
qualifies the actual model and reference for that direction. The provider
reports the last adopted physics step, its sample time,
the height above the configured ground plane, and body-frame gravity.
Both Walk modes declare
`mg_command_semantics=forward_m_per_s,lateral_m_per_s,yaw_rad_per_s`.
For each Walk mode, provide `tracking.policy.entry` with the approved
`projected_gravity`, `gravity_error_rad`, `joint_error_rad`, and
`angular_speed_rad_per_s`. Control checks the current feedback against that
window and the loaded model's HOME before enabling the mode. The initial pose
selection does not authorize motion.

A frozen `initial_pose` JSON file declares `joint_positions_rad` keyed by
scene joint name, `root_position_m` with three values, and
`root_orientation_wxyz` with four values. The launcher and plant verify the
pose file SHA-256. Prepare the pose from the approved measured posture or
the qualified Walk HOME during input preparation. Record the source asset
and digest alongside the generated pose digest. Rust Control separately
loads and qualifies each ONNX model and manifest.

| Skill ID | Display name | Configuration and current wiring | Open qualification |
| --- | --- | --- | --- |
| `bipedal_walk` | Bipedal Walk | Supply the command-qualified ONNX, manifest, and matching one-step task binding. The policy derivative records the source model's HOME as the explicit action offset while preserving its graph. The Rust Walk loader, MuJoCo world, and Console support the configured mode and task. | Complete nominal motion and continuous unpowered handback for the approved M3.2 limits and final Profile. |
| `quadrupedal_walk` | Quadrupedal Walk | Supply the command-qualified ONNX, manifest, independent joint order, HOME, and root pose. The same loader, world, and Console support the configured mode and task. Record any simulation target-limit derivative separately from its source bytes. | Close the approved limit binding, nominal handback, and end-to-end timing under the final Profile. |
| `bipedal_to_quadrupedal` | Bipedal to Quadrupedal Transition | Configure the direction, locked reference, and entry and tracking limits under `tracking.policy.transition`. Checkpoint 449 samples the forward phase from the shared body reference. Bind the verified transition method and terminal posture source. | Qualify the complete transition and the subsequent Quadrupedal Walk using actual feedback from the same world. |
| `quadrupedal_to_bipedal` | Quadrupedal to Bipedal Transition | Configure the direction, locked reference, and entry and tracking limits under `tracking.policy.transition`. Checkpoint 400 uses the reverse phase and interpolates the two measured endpoint poses. Bind the verified transition method and terminal posture source. | Qualify the complete transition and the subsequent Bipedal Walk using actual feedback from the same world. |

Use the four original ONNX files under `policies/` at the [fixed Skill
Development main revision](https://github.com/mimicverse/skill-development/tree/9a8393bf9bbedc47256bf036728171cadae9ad2c/policies).
The [input manifest](https://github.com/mimicverse/skill-development/blob/9a8393bf9bbedc47256bf036728171cadae9ad2c/README.md#m32-policy-inputs)
records the original SHA-256 values and the shared transition reference.
Record exact approved policy, derived policy, and manifest digests in the
artifact and Profile records. Both Walk derivatives add the command semantics
for the Rust loader. The loader rejects transition originals at a Walk mode.
Control generates `phase,target_pitch_rad,target_height_m` within each
authorized transition activation.
Use actual feedback from the same world to qualify the source pose between
actions. Startup and model queries establish the deployment identity. Motion
and handback require separate evidence. Use the approved Board Profile on RK3576.

## Stop and read back settlement

Send SIGINT or SIGTERM to the launcher. Closing a browser process started by the launcher also ends that run. It stops the
Console and the configured Realtime relay before draining Skill Runtime. It then
stops the configured S2 Host and drains Control. The launcher exits
with failure when a required service cannot drain within the configured bound.
It retains the original requests, unresolved device receipts, and logs in
`state_directory`.

During a Walk slot, the device write, physics steps, and feedback sampling
share the original Control deadline. Joint feedback and inertial feedback are
from one step. The Console reads the latest immutable pose frame without
taking the physics lock. A preview failure does not complete or cancel
an already admitted Task.

Console 的机身观测与 26 个关节角使用同一个 `sampled_at_ns`。
`angular_velocity_rad_s` 给出基座局部 XYZ 角速度，单位为 rad/s。
`projected_gravity` 给出同一坐标系中的单位重力方向。

有限 Walk 计划包含零速阶段。手动选轴、拖动、松手和释放期间，支架在安装的
`initial_pose` 位置和朝向承托基座，关节继续接受实际物理求解。步态取得机身关节
控制、完成使能并锁存目标后，第一个获准的物理步才脱架。每个步态或转姿独立
启动，并在本次仿真的同一世界中执行。

Walk 的 **Stop** 和 **X** 将当前 Run 的三项速度归零并保持支撑，随后可继续
调速。转姿执行一次，到位后保持。

跌倒后保留世界里的实际姿态。断链、反馈失效和保护停止继续按原 Control 合同
禁扭、采样停稳与交还。只有操作者对原 Skill 选择 **Cancel skill** 才请求回到
已安装支撑位置。该操作也适用于已保护停止或已交还的原 Skill。仿真按同一世界、
同代已确认交还和设备锁下无新写者执行回架，物理时间和步号连续。交还待确认或
`Closed(false)` 时保留现场。动作结果和保护失败按原号查回。

A new launch creates
a new world and run binding. The existing ledger retains prior Task and Control
results, and a prior grant that still occupies the physical scope blocks new
authorization. A fresh world's initial pose cannot settle the old grant. Use a
separate state directory for a new independent trial. Use the approved M3.2
configuration and actual device feedback for board qualification.
