<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Onboard

<a id="m32-onboard"></a>

Onboard is the runtime of the Gorino Robotics Suite. Open the Web Console to run skills in MuJoCo, control their execution and inspect results on Linux x86-64. Physical robot support will use the same task and control interfaces.

<a id="linux-mujoco"></a>

- [Run Onboard](docs/simulation.md#run-on-linux) in MuJoCo. Download the runtime and its matching instructions from [Onboard Releases](https://github.com/mimicverse/onboard/releases).
- [See how Onboard fits together](#where-to-work).
- [Contribute](CONTRIBUTING.md).

<a id="working-on-m32"></a>

## Where to work

### Onboard

A [target profile](docs/simulation.md#simulation-profile) selects the services and permissions. The Web Console sends tasks to Skill Execution and displays task results and observations. The [application integration guide](apps/README.md) covers additional applications and configurations. See the [RK3576 board integration reference](docs/assembly.md) for physical-device development.

### Robot Control

Robot Control grants access to a device, enforces motion limits and deadlines, and records when the device is handed back. [Robot Control repository](https://github.com/mimicverse/onboard-robot-control)

### Skill Execution

Skill Execution owns tasks and their revisions. Each run records the program’s output and an independent verdict on its observed effect. [Skill Execution repository](https://github.com/mimicverse/onboard-skill-execution)

Onboard is licensed under [GPL-3.0-only](LICENSE). SDK archives carry their own licenses.

## Contributing

[Contribution guide](CONTRIBUTING.md)
