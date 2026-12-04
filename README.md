<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# MimicVerse Onboard

MimicVerse Onboard is the software stack for MimicVerse M3.2. It supports
an RK3576 Board Runtime and a Linux development simulation using the same Web
Console and Task API.

## Board Runtime

The Board Runtime targets ARM64 Linux on the RK3576 board. Install
`board-runtime.tar` with its `release.json` and the approved board profile.

The Web Console, Task CLI, and Recorder are built in this repository and
included in the Board Runtime. From the operator network, open the HTTPS
address configured for the RK target. See the
[board applications guide](apps/README.md) for build and usage instructions.

**Downloads pending.** The archive and manifest will be available from
[Onboard Releases](https://github.com/mimicverse/onboard/releases).
See the [assembly and offline installation instructions](docs/assembly.md).

## Linux Simulation

Prepare the locked CPython 3.12 environment, verified Linux executables,
and the approved M3.2 Simulation Profile using the
[simulation guide](docs/simulation.md#prepare-the-host-and-inputs). From the
Onboard checkout, start the Console and MuJoCo 4.0.1 Studio WebViewer with:

```sh
"$SIM_VENV/bin/python" simulation/launch.py --profile "$SIMULATION_PROFILE"
```

The [motion function matrix](docs/simulation.md#m32-motion-functions) lists the
four M3.2 Skill IDs, their current wiring, and the pending qualification for
each. The Console's task lookup and device readback identify the original
operations.

## SDKs and Source

**SDK downloads pending.**

| Source repository | Use it to |
| --- | --- |
| [Skill Execution](https://github.com/mimicverse/onboard-skill-execution) | Implement skills and integrate skill execution. |
| [Robot Control](https://github.com/mimicverse/onboard-robot-control) | Integrate control policies or control the robot through the Robot Control API. |
| [Hardware Interface](https://github.com/mimicverse/onboard-hardware-interface) | Access devices through the Hardware Interface API or implement a replacement Hardware Backend. |

## Firmware Downloads

The Board Runtime release contains software assets. Hardware acceptance records
the installed Linux and gimbal firmware separately. Downloads will be available
after hardware acceptance.

| Firmware | Board target | Source repository | Download |
| --- | --- | --- | --- |
| Linux System Firmware | M3.2 (RK3576) | [Linux Firmware](https://github.com/mimicverse/linux-firmware) | Pending hardware acceptance |
| Gimbal Firmware | STM32G474CEU6 | [Gimbal Firmware](https://github.com/mimicverse/gimbal-firmware) | Pending hardware acceptance |

Each firmware release will include installation instructions, supported Onboard
versions, SHA-256 checksums, and licensing and source information.

## License

Onboard software is licensed under [GPL-3.0-only](LICENSE). Firmware releases include component-specific licenses.
