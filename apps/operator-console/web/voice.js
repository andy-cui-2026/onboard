/*
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
*/

if (element("voice-open")) {
  const voice = element("voice-open");
  const status = element("voice-status");
  const you = element("voice-you");
  const assistant = element("voice-assistant");
  const share = element("voice-camera-sharing");
  const cameraPanel = element("main-camera");
  const imageLimit = Number(share.dataset.imageLimit);
  const frameCanvas = document.createElement("canvas");
  const playbackLead = 0.12;
  const playbackLookahead = 0.24;
  let turn;
  let enabled = false;
  let generation = 0;
  let microphone;
  let capture;
  let capturePort;
  let capturing = false;
  let player;
  let playbackEnd = 0;
  let timer;
  let exchange = Promise.resolve();
  let queued = 0;
  let sharingSource;
  let imageTurn;
  let pendingImage;
  let lastFrame;
  let lastSample = -Infinity;
  voiceSwitchBlocker = () => enabled ? "Turn off Voice before switching targets." : undefined;

  function currentCamera() {
    if (!enabled || !capturing || document.hidden || consoleChanged) return;
    const video = cameraPanel?.querySelector("video:not([hidden])");
    if (video?.srcObject?.getVideoTracks().some(track => track.readyState === "live" && !track.muted)
        && !video.paused && video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA) {
      return video;
    }
    if (sampleRobotCamera) return cameraPanel?.querySelector("canvas:not([hidden])") ?? undefined;
  }

  function imageRequest(round, jpeg, signal, keepalive = false) {
    return consoleFetch("/api/realtime/image", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ turn: round.ticket, sequence: ++round.imageSequence, jpeg }),
      signal,
      keepalive,
    });
  }

  const syncSharing = () => {
    const source = currentCamera();
    share.hidden = !source;
    if (sharingSource === source) return;
    sharingSource = source;
    lastFrame = undefined;
    lastSample = -Infinity;
    pendingImage?.abort();
    if (imageTurn) {
      const previous = imageTurn;
      imageTurn = undefined;
      void imageRequest(previous, null, AbortSignal.timeout(1000), true).catch(() => {});
    }
  };
  if (cameraPanel) {
    new MutationObserver(syncSharing).observe(cameraPanel, {
      subtree: true, childList: true, attributes: true, attributeFilter: ["hidden"],
    });
    document.addEventListener("visibilitychange", syncSharing);
  }

  async function sampleLaptopCamera(video) {
    const key = video.currentTime;
    if (key === lastFrame || !video.videoWidth || !video.videoHeight) return;
    const scale = Math.min(1, 854 / video.videoWidth, 480 / video.videoHeight);
    frameCanvas.width = Math.max(1, Math.round(video.videoWidth * scale));
    frameCanvas.height = Math.max(1, Math.round(video.videoHeight * scale));
    frameCanvas.getContext("2d", { alpha: false }).drawImage(video, 0, 0, frameCanvas.width, frameCanvas.height);
    const jpeg = await new Promise(resolve => frameCanvas.toBlob(resolve, "image/jpeg", 0.7));
    return { key, jpeg };
  }

  async function sendCamera(round, source, signal) {
    const current = () => !signal.aborted && turn === round && currentCamera() === source;
    if (!current()) return;
    const frame = source instanceof HTMLVideoElement
      ? await sampleLaptopCamera(source)
      : await sampleRobotCamera(lastFrame, signal);
    if (!current() || frame?.jpeg?.type !== "image/jpeg" || frame.jpeg.size > imageLimit / 4 * 3) return;
    lastFrame = frame.key;
    const encoded = await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result);
      reader.onerror = reject;
      reader.readAsDataURL(frame.jpeg);
    });
    const prefix = "data:image/jpeg;base64,";
    if (!current() || !encoded.startsWith(prefix) || encoded.length - prefix.length > imageLimit) return;
    imageTurn = round;
    await imageRequest(round, encoded.slice(prefix.length), signal);
  }

  function scheduleCamera(round) {
    syncSharing();
    if (!sharingSource || pendingImage || performance.now() - lastSample < 1000) return;
    const source = sharingSource;
    const job = new AbortController();
    pendingImage = job;
    lastSample = performance.now();
    setTimeout(() => {
      const signal = AbortSignal.any([job.signal, AbortSignal.timeout(1000)]);
      void sendCamera(round, source, signal).catch(() => {}).finally(() => { pendingImage = undefined; });
    }, 0);
  }

  const display = (message) => {
    if (status.textContent !== message) status.textContent = message;
    status.hidden = false;
  };
  const rpc = async (operation, fields = {}, unload = false) => {
    const result = await call("/api/realtime", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ operation, ...fields }),
      keepalive: unload,
      signal: AbortSignal.timeout(4000),
    });
    if (result.status !== 200) throw Error(result.value.detail);
    return result.value;
  };
  const send = (operation, fields, allowed = () => true) => {
    const next = exchange.then(() => allowed() ? rpc(operation, fields) : undefined);
    exchange = next.catch(() => {});
    return next;
  };
  const setCapture = (active) => {
    if (capturing === active) return;
    capturing = active;
    capturePort?.postMessage(active);
    syncSharing();
  };
  const stopLocal = () => {
    clearTimeout(timer);
    setCapture(false);
    capturePort = undefined;
    microphone?.getTracks().forEach(track => track.stop());
    microphone = undefined;
    if (capture) void capture.close().catch(() => {});
    capture = undefined;
    if (player) void player.close().catch(() => {});
    player = undefined;
    playbackEnd = 0;
  };
  const off = (message) => {
    const old = turn;
    ++generation;
    enabled = false;
    turn = undefined;
    stopLocal();
    voice.setAttribute("aria-pressed", "false");
    display(message);
    if (old) void send("cancel", { turn: old.ticket }).catch(() => {});
  };

  const play = (encoded) => {
    if (!encoded || !player) return;
    const pcm = Uint8Array.from(atob(encoded), (byte) => byte.charCodeAt(0));
    const view = new DataView(pcm.buffer);
    const audio = player.createBuffer(1, pcm.length / 2, 24000);
    const samples = audio.getChannelData(0);
    for (let index = 0; index < samples.length; index++) samples[index] = view.getInt16(index * 2, true) / 32768;
    const source = player.createBufferSource();
    source.buffer = audio;
    source.connect(player.destination);
    if (playbackEnd <= player.currentTime) playbackEnd = player.currentTime + playbackLead;
    source.start(playbackEnd);
    playbackEnd += audio.duration;
  };
  const showText = (value) => {
    if (value.state !== "finishing" && value.state !== "complete") return;
    const input = value.input_transcript ?? "";
    const reply = value.assistant_text ?? "";
    if (you.textContent !== input) you.textContent = input;
    if (assistant.textContent !== reply) assistant.textContent = reply;
  };
  const previousCaptions = () => you.textContent || assistant.textContent;

  async function nextTurn(marker) {
    if (!enabled || marker !== generation) return;
    const remaining = player ? (playbackEnd - player.currentTime) * 1000 : 0;
    if (remaining > 0) await new Promise(resolve => setTimeout(resolve, remaining));
    if (!enabled || marker !== generation) return;
    display(previousCaptions() ? "Opening the next turn. Showing the previous captions." : "Connecting voice…");
    const opened = await send("open", {}, () => enabled && marker === generation);
    if (!opened) return;
    if (marker !== generation) {
      void send("cancel", { turn: opened.turn }).catch(() => {});
      return;
    }
    turn = { ticket: opened.turn, state: "connecting", imageSequence: 0 };
    void poll(turn, marker);
  }

  async function poll(round, marker) {
    const current = () => turn === round && marker === generation;
    if (!current()) return;
    const ticket = { turn: round.ticket };
    try {
      const previous = round.state;
      const value = await send("status", ticket, current);
      if (!value || !current()) return;
      if (["closed", "unavailable"].includes(value.state)) {
        setCapture(false);
        if (enabled && value.state === "closed" && (previous === "listening" || previous === "complete")) {
          turn = undefined;
          await nextTurn(marker);
        } else {
          off("The Realtime voice turn closed.");
        }
        return;
      }
      play(value.audio);
      showText(value);
      round.state = value.state;
      setCapture(enabled && value.state === "listening");
      const playbackRemaining = player ? (playbackEnd - player.currentTime) * 1000 : 0;
      if (value.state === "listening" && previous !== "listening") {
        display(previousCaptions() ? "Listening for the next turn. Showing the previous captions."
          : "Listening. Clear skill commands run on this target.");
      } else if (value.state === "finishing") {
        display(value.assistant_text ? "Assistant is replying." : "Waiting for a reply…");
      } else if (value.state === "complete") {
        if (value.skill_id && round.run === undefined) {
          round.run = runVoiceSkill?.(round.ticket, () => current() && enabled && !document.hidden,
            () => send("cancel", ticket)) ?? null;
        }
        const playing = player && (value.audio_pending || playbackRemaining > 0);
        display(round.run === null ? "Voice command could not start. Check Skills."
          : playing ? "Playing reply."
          : value.transcript_pending ? "Waiting for your transcription."
          : round.run ? "See Skills for the run result." : "Voice turn complete.");
        if (!value.audio_pending && !value.transcript_pending) {
          if (playbackRemaining > 0) {
            timer = setTimeout(() => void poll(round, marker), playbackRemaining);
          } else {
            await round.run;
            if (!current()) return;
            turn = undefined;
            await send("cancel", ticket);
            await nextTurn(marker);
          }
          return;
        }
      }
      const interval = value.state === "listening" ? 180 : 60;
      timer = setTimeout(() => void poll(round, marker), Math.max(interval, playbackRemaining - playbackLookahead * 1000));
    } catch {
      if (marker === generation) off("The voice service could not be reached.");
    }
  }

  const enable = async () => {
    if (enabled) return;
    if (!window.isSecureContext || !navigator.mediaDevices) {
      display("Use this console from a secure origin to start a microphone.");
      return;
    }
    clearTimeout(timer);
    enabled = true;
    const marker = ++generation;
    voice.setAttribute("aria-pressed", "true");
    display("Connecting microphone…");
    try {
      player = new AudioContext();
      await player.resume();
      if (marker !== generation) return;
      const stream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1 }, video: false });
      if (marker !== generation) {
        stream.getTracks().forEach(track => track.stop());
        return;
      }
      microphone = stream;
      capture = new AudioContext({ sampleRate: 16000 });
      if (capture.sampleRate !== 16000) throw Error("Microphone cannot provide 16 kHz audio.");
      await capture.audioWorklet.addModule("/voice-capture.js");
      if (marker !== generation) return;
      const worklet = new AudioWorkletNode(capture, "onboard-voice-capture", { numberOfOutputs: 0 });
      capturePort = worklet.port;
      queued = 0;
      capturePort.onmessage = ({ data }) => {
        if (marker !== generation || !capturing || turn?.state !== "listening") return;
        if (queued >= 8) {
          off("The microphone stream was interrupted.");
          return;
        }
        const round = turn;
        const current = () => marker === generation && capturing && turn === round;
        const pcm = btoa(String.fromCharCode(...new Uint8Array(data)));
        queued++;
        void send("audio", { turn: round.ticket, pcm }, current).then(value => {
          if (!value || !current()) return;
          if (value.state === "listening") scheduleCamera(round);
          else setCapture(false);
        }).catch(() => {
          if (current()) off("The microphone stream was interrupted.");
        }).finally(() => { if (marker === generation) queued--; });
      };
      capture.createMediaStreamSource(stream).connect(worklet);
      await capture.resume();
      if (marker === generation) await nextTurn(marker);
    } catch (error) {
      if (marker === generation) off(error.message || "Could not start the microphone.");
    }
  };

  voice.addEventListener("click", () => {
    if (enabled) off("Voice off.");
    else void enable();
  });
  addEventListener("pagehide", () => {
    ++generation;
    enabled = false;
    stopLocal();
    if (turn) void rpc("cancel", { turn: turn.ticket }, true).catch(() => {});
  });
}
