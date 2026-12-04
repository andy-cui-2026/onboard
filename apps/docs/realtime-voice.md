<!--
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
-->

# Assistant voice in the Operator Console

Build the ARM64 Console and `realtime-relay` with `apps/build/arm64.sh` and the
same approved linker and sysroot used for the other Board applications.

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

Use a private loopback Console listener. For a remote browser, publish the
Console and its configured media routes through the approved HTTPS ingress.
Open the Console from that secure origin. In **Assistant**, **Voice** starts
off. Turn it on, allow microphone access, then speak when the panel shows **Listening**. The
configured Realtime provider detects sentence endings, and the browser waits
for the current reply and its audio before listening for the next sentence.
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
and completion against the same PCM settings. The browser plays the reply.
Speak one clear command to run an installed skill directly on the current
target. The relay checks that the final input transcription and the single
completed tool call identify the same installed skill in the same turn.
Playback and caption rendering can continue while the run starts. Questions,
quoted instructions, and missing or mismatched input leave the turn as a
conversation. If the assistant asks for clarification, say the command in one sentence.

| Skill | Example English command | Example Mandarin command |
| --- | --- | --- |
| Bipedal Walk | Start bipedal walk. | 双足向前走。 / 请用双足向前走。 |
| Bipedal to Quadrupedal | Switch to all fours. | 切换到四足。 |
| Quadrupedal Walk | Walk forward on all fours. | 四足向前走。 |
| Quadrupedal to Bipedal | Switch to two legs. | 切换到双足。 |

You can say **Start** or **Run** followed by a unique installed skill name.

Watch **Skills** for the run result. Use **Run details** to check the original
request. Each voice turn can submit at most one run. Turning **Voice** off
prevents a pending selection from starting a new run. For an active Walk,
**Stop** sets its speed to zero. **Cancel skill** withdraws the original run.

When **Voice** and the Assistant camera preview are both on, the page shows
**Camera sharing on** while listening. It samples the visible **Laptop camera**
or **Robot camera** at up to one JPEG per second and sends it with microphone
audio to the configured Realtime turn. Camera preview alone stays in the tab.
Turning either control off or losing the camera feed stops new image uploads
and clears the current turn's unsent image. The separate simulation sensor
previews do not feed the Assistant. The relay sends microphone audio before
any image and skips stale frames or frames the connection cannot accept
immediately.
