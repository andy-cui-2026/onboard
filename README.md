<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# MimicVerse Onboard

Onboard provides the M3.2 Web Console and the tools to assemble a Linux MuJoCo
simulation or an RK3576 board runtime. The Console connects to one target at a time.

[Build the Console and Task CLI](apps/README.md#reference-task-client) using the
[SDK archives included in this repository](build/inputs). [Robot Control](https://github.com/mimicverse/onboard-robot-control)
runs the policies and controls the joints. [Skill Execution](https://github.com/mimicverse/onboard-skill-execution)
runs tasks and manages their lifecycle.

To run the robot or simulator, supply matching runtime executables, a deployment
profile, a Skill Library, and the models and geometry it references. See the
[Linux simulation guide](docs/simulation.md) or the [RK3576 assembly guide](docs/assembly.md).

## Linux MuJoCo

- [运行包首次启动](docs/simulation.md#安装-linux-桌面发行包)说明如何离线校验和启动运行包，以及如何选择四种起姿。
- [从固定源码构建并运行](docs/simulation.md#从固定源码构建并运行)说明三个程序的构建入口、配套输入和封包要求。
- [M3 Robot Models v0.1.0](https://github.com/mimicverse/onboard/releases/tag/m3-linux-v0.1.0)提供 URDF、MJCF 和 ONNX 模型。

Onboard is licensed under [GPL-3.0-only](LICENSE). The bundled SDK archives include
their own licenses.
