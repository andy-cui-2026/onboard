<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Assistant voice in the Operator Console

## Build for your target

- **Linux x86-64 MuJoCo.** Use the Console from the Linux runtime and build
  its matching Relay with `build_application realtime-relay` in the
  [Linux source build guide](../../docs/simulation.md#build-the-three-programs).
  The simulation launcher takes the
  [Realtime voice profile](../../docs/simulation.md#realtime-voice) and starts
  the Relay under its assigned service identity.
- **RK3576 ARM64 Board Runtime.** Build the Console and Relay with
  `apps/build/arm64.sh` and the approved linker and sysroot used for the
  other Board applications.

## Configure a directly managed relay

Use the following configuration when launching the Relay through your own
service manager.

Start the relay as its dedicated deployment identity using
`onboard-realtime-relay serve --config <profile.json>`. The version 1
profile supplies `socket`, `console_uid`, `endpoint`, `model`, `voice`,
`io_timeout_ms`, `turn_timeout_ms`, and `max_turns`. The current deployment uses
Alibaba Cloud Model Studio (Bailian), China (Beijing), with model
`qwen3.8-omni-flash-realtime`. Use the approved workspace's WSS URL through
`/api-ws/v1/realtime` and set the model separately. The service
adds the model query parameter and verifies TLS with the deployment's trust
store. Set `LoadCredential` for the service with the name `qwen-realtime`. The
relay reads the model-scoped bearer token from that file under
`$CREDENTIALS_DIRECTORY`. The profile, Console, and browser do not carry it. Use a service-owned runtime directory and a socket group that allows the
Console to connect. The relay checks the Console's Unix peer UID on each
connection. Have the service manager remove the old listener path during a
stopped service's restart, before the new process binds it.

Run `onboard-realtime-relay check-config --config <profile.json> --service-uid
<approved-uid>` to qualify the profile without opening a socket or reading the
credential. The JSON report includes `config_sha256`, `socket_path` and
`console_uid`. The relay checks that its effective UID differs from the Console
UID at launch. The Console's `check-config` report includes `realtime_relay`
with `socket_path`, `uid`, and `protocol` whenever realtime voice is enabled.
Both reports identify the same private wire `protocol` before service startup.

Enable the voice panel with `--motion-actions <absolute-profile>` and
`--realtime-turns <absolute-relay-socket> <relay-uid> <absolute-state-directory>
<retained-turns> <retention-ms>`. The Console verifies the relay peer UID. The
state directory must already exist and be private to the Console identity.
Set the retention window and capacity for original request recovery. A full
directory refuses new preparations until an entry has aged and the relay
confirms that the ticket cannot resolve again. Task Runtime still owns original
dispositions and their query window. Older entries retain the exact Task request
and do not use the relay during recovery.

## Use Assistant voice

Use a private loopback Console listener. For a remote browser, publish the
Console and its configured media routes through the approved HTTPS ingress.
Open the Console from that secure origin. In **Assistant**, **Voice** starts
off. Turn it on, allow microphone access, then speak when the panel shows **Listening**.
The configured Realtime provider detects sentence endings. The browser waits for
the current reply before listening for the next sentence.
Turning **Voice** off releases the microphone immediately and leaves the last
captions visible. Beside **Voice**, **You** shows the provider's transcription
of the microphone input and **Assistant** shows the reply text or audio transcript.
The last pair stays visible while the browser listens for the next sentence,
and the status identifies it as the previous turn. For the current turn, each
caption stays empty until its text is available. Each sentence uses the existing
bounded relay turn.

The relay requires the provider to confirm voice activity detection and nested
PCM settings for 16 kHz mono input and 24 kHz mono output before it accepts
microphone audio. Missing or conflicting confirmations make the turn
unavailable. The relay checks any output format reported at response creation
and completion against the same PCM settings. In **Voice details**, turn on
**Monitor audio** to hear the reply on this computer. The monitor defaults to
off. Turning it off stops playback immediately while Voice continues to listen.

Speak naturally about what you want the robot to do. Assistant uses the current
target's installed capabilities, their operating conditions and the current run
to choose a skill, ask for clarification or reply. The relay requires the
current turn's final input transcription and validates the identity, supported
operation and arguments of its single completed tool call. Control checks the
actual start pose when it receives the action.

**Voice details** links the model's action to its execution status. **Skills**
shows the run result and **Run details** shows the original request. Turning
**Voice** off prevents a pending selection from starting a run. While walking,
ask Assistant to adjust speed, set the speed to zero, check progress or cancel.
These operations use the current run. A zero speed retains the run for further
adjustments, and cancel ends it through the original request.

When **Voice** and the Assistant camera preview are both on, the page shows
**Camera sharing on** while listening. It samples the visible **Laptop camera**
or **Robot camera** at up to one JPEG per second and sends it with microphone
audio to the configured Realtime turn. Camera preview alone stays in the tab.
Turning either control off or losing the camera feed stops new image uploads
and clears the current turn's unsent image. The separate simulation sensor
previews do not feed the Assistant. The relay sends microphone audio before
any image and skips stale frames or frames the connection cannot accept
immediately.
