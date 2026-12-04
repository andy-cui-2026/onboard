/*
SPDX-FileCopyrightText: 2026 mimicverse.ai
SPDX-License-Identifier: GPL-3.0-only
*/

import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const [browser, evidence, scenario, ...parameters] = process.argv.slice(2);
const checksControl = ["control", "control-unconfirmed", "control-invalid"].includes(scenario);
const checksJog = ["jog", "jog-expiry", "jog-lookup", "jog-late-hold", "jog-lost-first-write", "jog-endpoints"].includes(scenario);
const checksRecorder = ["recorder", "teaching-archive", "teaching-workflow"].includes(scenario);
const checksTeachingScope = scenario === "teaching-scope" && parameters.length === 1;
const checksGimbal = scenario === "gimbal" || scenario === "board";
const simulateExpiredCancel = scenario === "manual-walk" && parameters.length === 2
  && parameters[1] === "expired-cancel";
const checksManualWalk = scenario === "manual-walk" && (parameters.length === 1 || simulateExpiredCancel);
const checksManualTransition = scenario === "manual-transition" && parameters.length === 1;
const checksManualMotion = checksManualWalk || checksManualTransition;
const checksHandbackRecovery = scenario === "handback-recovery" && parameters.length === 0;
const checksCancelRecovery = scenario === "cancel-recovery" && parameters.length === 1
  && ["confirmed", "unconfirmed", "mismatched", "lost-reply", "repeated", "pending", "busy-history"].includes(parameters[0]);
const input = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const startupUrl = (await input.next()).value;
assert.ok(browser && startupUrl && evidence);
assert.ok(["choice", "observations", "observation-clock", "preview", "local-camera", "walk-task"].includes(scenario)
  || checksJog || checksRecorder || checksGimbal || checksTeachingScope || checksManualMotion
  || checksHandbackRecovery || checksCancelRecovery
  || ((scenario === "task" || checksControl) && parameters.length === 2));

if (checksManualMotion) {
  const launch = new URL(startupUrl);
  assert.equal(launch.protocol, "http:");
  assert.equal(launch.hostname, "127.0.0.1");
}

async function until(predicate, description, timeoutMs = 6000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const value = await predicate();
    if (value) return value;
    await delay(50);
  }
  throw new Error(`Timed out waiting for ${description}`);
}

const profile = await mkdtemp(join(tmpdir(), "m3-console-browser-"));
const processHandle = spawn(browser, [
  "--headless=new",
  ...(scenario === "board" ? ["--no-proxy-server", "--no-sandbox", "--disable-setuid-sandbox"] : []),
  ...((["preview", "board"].includes(scenario) || checksManualMotion) ? ["--use-angle=swiftshader", "--enable-unsafe-swiftshader"] : []),
  ...(scenario === "local-camera" ? ["--use-fake-device-for-media-stream", "--use-fake-ui-for-media-stream"] : []),
  "--disable-background-networking",
  "--disable-dev-shm-usage",
  "--no-first-run",
  "--remote-debugging-port=0",
  `--user-data-dir=${profile}`,
  "about:blank",
], { stdio: ["ignore", "ignore", "inherit"] });
let socket;

try {
  const port = await until(async () => {
    if (processHandle.exitCode !== null) throw new Error("Browser exited during startup");
    const address = await readFile(join(profile, "DevToolsActivePort"), "utf8")
      .catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return "";
      });
    return address.split("\n", 1)[0];
  }, "the Chrome DevTools port");
  const tabs = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const page = tabs.find((tab) => tab.type === "page");
  assert.ok(page);
  socket = new WebSocket(page.webSocketDebuggerUrl);
  await once(socket, "open");
  const pending = new Map();
  let sequence = 0;
  socket.addEventListener("message", ({ data }) => {
    const reply = JSON.parse(data);
    const waiter = pending.get(reply.id);
    if (waiter) {
      pending.delete(reply.id);
      clearTimeout(waiter.timeout);
      if (reply.error) waiter.reject(new Error(reply.error.message));
      else waiter.resolve(reply.result);
    }
  });
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++sequence;
    const timeout = setTimeout(() => reject(new Error(`No reply to ${method}`)), 6000);
    pending.set(id, { resolve, reject, timeout });
    socket.send(JSON.stringify({ id, method, params }));
  });
  const evaluate = async (expression, awaitPromise = false) => {
    const result = await send("Runtime.evaluate", { expression, awaitPromise, returnByValue: true });
    assert.ok(!result.exceptionDetails, JSON.stringify(result.exceptionDetails));
    return result.result.value;
  };
  const field = (id) => `document.getElementById(${JSON.stringify(id)})`;
  const text = (id, value, timeoutMs) => until(
    () => evaluate(`${field(id)}?.textContent === ${JSON.stringify(value)}`),
    `${id} to show ${value}`, timeoutMs,
  );
  const click = (id) => evaluate(`${field(id)}.click()`);
  const cameraPressed = (id, pressed) => evaluate(
    `${field(id)}.textContent === "Camera" && ${field(id)}.getAttribute("aria-pressed") === "${pressed}"`,
  );
  const changeMode = (mode) => evaluate(`{
    const mode = ${field("lookup-mode")};
    mode.value = ${JSON.stringify(mode)};
    mode.dispatchEvent(new Event("change"));
  }`);
  const lookupTask = async (id) => {
    await evaluate(`${field("task-id")}.value = ${JSON.stringify(id)}`);
    await click("find");
    await text("result-id", id);
  };
  const screenshot = async (name) => {
    const image = await send("Page.captureScreenshot", { format: "png" });
    await writeFile(join(evidence, name), Buffer.from(image.data, "base64"));
  };
  const checkNarrowLayout = async () => {
    await send("Emulation.setDeviceMetricsOverride", {
      width: 390, height: 840, deviceScaleFactor: 1, mobile: true,
    });
    assert.ok(await evaluate("document.documentElement.scrollWidth === window.innerWidth"));
  };

  async function verifyHandbackRecovery() {
    const states = [
      [null, "Device release recovery status is unavailable."],
      ["waiting_for_settlement", "Waiting for the original execution to settle."],
      ["waiting_for_control", "Waiting for Robot Control to confirm the original acquisition outcome."],
      ["unavailable", "Device release recovery is unavailable for this execution."],
    ];
    const readback = [];
    await until(() => evaluate(`!${field("walk-check-handback")}.hidden`), "the original run's device release");
    for (const [status, message] of states) {
      await evaluate(`window.handbackReplay.status = ${JSON.stringify(status)}`);
      await click("walk-check-handback");
      const detail = await until(() => evaluate(`(() => {
        const detail = ${field("walk-handback")}.textContent;
        return detail.includes(${JSON.stringify(message)}) && detail;
      })()`), message);
      assert.equal(await evaluate(`${field("walk-recover-release")}.hidden`), true);
      assert.deepEqual(await evaluate("window.handbackReplay.posts"), []);
      readback.push({ status, detail });
    }
    await evaluate('window.handbackReplay.status = "ready"');
    await click("walk-check-handback");
    await until(() => evaluate(`!${field("walk-recover-release")}.hidden && !${field("walk-recover-release")}.disabled`),
      "Retry device release after the provider reports Ready");
    await click("check-handback");
    await until(() => evaluate(`!${field("handback-receipts")}.hidden
      && ${field("handback-receipts")}.textContent.includes("Device release can be retried.")`),
    "the read-only receipt view to show Ready");
    assert.deepEqual(await evaluate("window.handbackReplay.posts"), []);
    await click("walk-recover-release");
    const settled = await until(() => evaluate(`(() => {
      const detail = ${field("walk-handback")}.textContent;
      return detail.startsWith("Device release confirmed.") && ${field("walk-recover-release")}.hidden && detail;
    })()`), "the original release recovery receipt");
    assert.match(settled, /Recovery release 2 · confirmed/);
    const { original, posts } = await evaluate("window.handbackReplay");
    assert.deepEqual(posts, [{ execution: "18446744073709551615", original }]);
    await writeFile(join(evidence, "handback-recovery.json"), JSON.stringify({ readback, posts, settled }, null, 2));
  }

  async function verifyCancelRecovery() {
    const [reply] = parameters;
    const repeated = reply === "repeated" || reply === "busy-history";
    const pending = reply === "pending";
    const confirmed = reply === "confirmed" || reply === "lost-reply";
    const retryState = confirmed ? "confirmed" : pending || reply === "mismatched" ? "pending" : "unconfirmed";
    const saved = () => evaluate('JSON.parse(sessionStorage.getItem("onboard-walk-original"))');
    const hasDetail = (detail) => evaluate(`${field("walk-handback")}.textContent.includes(${JSON.stringify(detail)})`);
    await until(() => evaluate(`!${field("walk-stop")}.hidden && !${field("walk-stop")}.disabled`),
      "the original protected run's Cancel skill");
    await evaluate(`${field("walk-handback")}.closest("details").open = true`);
    await click("walk-stop");
    await until(() => hasDetail("Explicit cancellation 4 · unconfirmed"), "the first cancellation receipt");
    assert.equal((await saved()).pending, true);
    assert.equal(await hasDetail("Device release confirmed."), true);
    await until(() => evaluate(`!${field("walk-recover-release")}.disabled
      && !${field("walk-recover-release")}.hidden`), "the original execution's Retry device release");
    assert.deepEqual(await evaluate("window.cancelWrites"), [{ path: "/api/motion/cancel", original: [41, 56], after: null }]);

    await click("walk-recover-release");
    await until(async () => await hasDetail(`Cancellation retry 5 · ${retryState}`)
      && (await saved()).pending === !confirmed, "readback of the same execution after retry");
    assert.equal(await hasDetail("Explicit cancellation 4 · unconfirmed"), true);
    assert.equal(await hasDetail("Recovery release 3 · confirmed"), true);
    const writes = [
      { path: "/api/motion/cancel", original: [41, 56], after: null },
      { path: "/api/motion/recover-handback/1", original: [41, 56], after: "4" },
    ];
    assert.deepEqual(await evaluate("window.cancelWrites"), writes);
    assert.equal(await evaluate(`${field("walk-start")}.disabled`), !confirmed);
    if (pending) {
      await until(() => evaluate(`!${field("walk-recover-release")}.hidden && !${field("walk-recover-release")}.disabled`),
        "the same retry while the registered Release is pending");
      await click("walk-check-handback");
      await until(() => evaluate(`!${field("walk-recover-release")}.hidden && !${field("walk-recover-release")}.disabled`),
        "original readback without another write");
      assert.deepEqual(await evaluate("window.cancelWrites"), writes);
      await click("walk-recover-release");
      await until(async () => await hasDetail("Cancellation retry 5 · confirmed")
        && !(await saved()).pending, "confirmation of the same numbered retry");
      writes.push({ path: "/api/motion/recover-handback/1", original: [41, 56], after: "4" });
      assert.deepEqual(await evaluate("window.cancelWrites"), writes);
    }
    if (repeated) {
      await until(() => evaluate(`!${field("walk-recover-release")}.hidden && !${field("walk-recover-release")}.disabled`),
        "the next retry after the provider confirms the previous failure");
      await click("walk-recover-release");
      await until(async () => await hasDetail("Cancellation retry 6 · confirmed")
        && !(await saved()).pending, "readback after the second retry reply was lost");
      writes.push({ path: "/api/motion/recover-handback/1", original: [41, 56], after: "5" });
      assert.deepEqual(await evaluate("window.cancelWrites"), writes);
      await until(() => evaluate("typeof window.finishHistory === 'function'"), "the open history request");
      await evaluate(`${field("task-support")}.open = true`);
      await click("check-handback");
      await until(() => evaluate(`${field("handback-receipts")}.textContent.includes("Cancellation retry 6")`),
        "both panels displaying the latest cancellation");
      assert.deepEqual(await evaluate("window.cancelReads"), ["/api/task-handbacks/101/cancel-release/1/5"]);
      await evaluate("window.finishHistory()");
      const display = reply === "busy-history" ? "Some earlier cancellation receipts could not be read."
        : "Cancellation retry 5 · unconfirmed";
      await until(() => hasDetail(display), "the original run's history or incomplete status");
      await until(() => evaluate(`${field("handback-receipts")}.textContent.includes(${JSON.stringify(display)})`),
        "the read-only history or incomplete status");
      assert.equal(await evaluate(`${field("walk-start")}.disabled`), false);
    }
    assert.equal(await evaluate(`${field("walk-recover-release")}.hidden`), true);
    if (confirmed || repeated || pending) {
      assert.equal((await saved()).settled, true);
      assert.equal(await evaluate(`${field("walk-diagnostic")}.textContent`), "");
    }
    await screenshot("cancel-recovery.png");
    if (!repeated || reply === "busy-history") {
      await evaluate(`${field("task-support")}.open = true`);
      await click("check-handback");
      await until(() => evaluate(`${field("handback-receipts")}.textContent.includes("Cancellation retry 5")`),
        "the original number in the read-only receipt view");
    }
    await writeFile(join(evidence, "cancel-recovery.json"), JSON.stringify({
      original: await saved(), writes: await evaluate("window.cancelWrites"), reads: await evaluate("window.cancelReads"),
      detail: await evaluate(`${field("walk-handback")}.innerText`),
    }, null, 2));
  }

  async function verifyWalkTask() {
    const retained = () => evaluate('JSON.parse(sessionStorage.getItem("onboard-walk-original"))');
    const reload = async () => {
      const previous = await evaluate("performance.timeOrigin");
      await send("Page.reload");
      await until(async () => (await evaluate("performance.timeOrigin")) !== previous,
        "the reloaded Task Console");
    };
    const dropResponse = async ({ data }) => {
      const event = JSON.parse(data);
      if (event.method !== "Fetch.requestPaused") return;
      assert.equal(event.params.responseStatusCode, 200);
      await send("Fetch.failRequest", { requestId: event.params.requestId, errorReason: "Failed" });
    };
    socket.addEventListener("message", dropResponse);
    await send("Fetch.enable", { patterns: [{ urlPattern: "*/api/motion/submit", requestStage: "Response" }] });
    await click("walk-start");
    await until(async () => (await retained())?.pending
      && await evaluate(`${field("walk-recover")}?.disabled === false`), "the retained request after response loss");
    const sent = await retained();
    await send("Fetch.disable");
    socket.removeEventListener("message", dropResponse);
    await reload();
    await until(() => evaluate(`${field("walk-recover")}?.disabled === false`), "the pending original after reload");
    assert.equal(await evaluate(`${field("walk-start")}.disabled`), true);
    const submission = await retained();
    assert.deepEqual(submission.original, sent.original);
    assert.equal(submission.action, "submit");
    assert.equal(submission.pending, true);
    await until(() => evaluate(`${field("walk-stop")}?.disabled === false`), "withdrawal from the retained submission");
    await click("walk-stop");
    await text("task-state", "Interrupted");
    const task = await evaluate(`${field("result-id")}.textContent`);
    await text("walk-task-state", `Task ${task} · Interrupted`);
    const withdrawal = await retained();
    assert.deepEqual(withdrawal.original, sent.original);
    assert.deepEqual(withdrawal.request, sent.request);
    assert.equal(withdrawal.action, "cancel");
    assert.equal(withdrawal.pending, false);
    await reload();
    await until(() => evaluate(`${field("walk-recover")}?.disabled === false`), "original request after reload");
    await click("walk-recover");
    await text("task-state", "Interrupted");
    await text("result-id", task);
    assert.deepEqual(await retained(), withdrawal);
    await writeFile(join(evidence, "walk-task.json"), JSON.stringify({ task, submission, withdrawal }));
    await screenshot("walk-task.png");
  }

  const retainedManualRun = () => evaluate('JSON.parse(sessionStorage.getItem("onboard-walk-original"))');
  const manualMotionReadback = () => evaluate("window.manualMotionReplay");

  async function startManualSkill(skill) {
    assert.equal(await evaluate("location.origin"), new URL(startupUrl).origin);
    assert.equal(await evaluate('document.querySelector(".backend").textContent'), "MuJoCo simulation");
    assert.equal(await evaluate(`${field("robot-canvas")}?.dataset.pose`), "world");
    const select = field("walk-action");
    await until(() => evaluate(`Array.from(${select}.options).some(item => item.value === ${JSON.stringify(skill)})
      && !${field("walk-start")}.disabled`), "the installed skill in the normal Skills list");
    await evaluate(`
      ${select}.value = ${JSON.stringify(skill)};
      ${select}.dispatchEvent(new Event("change"));
      ${field("walk-start")}.focus();
    `);
    await click("walk-start");
    return until(async () => {
      const saved = await retainedManualRun();
      return saved?.manual && saved.skill === skill && saved.manualStart?.execution && saved;
    }, "the original manual Start receipt");
  }

  async function verifyManualWalk(skill) {
    const original = await startManualSkill(skill);
    const adoption = (accept, description) => until(async () => {
      const { handback } = await manualMotionReadback();
      const current = handback?.executions.find(item => item.locomotion)?.locomotion;
      return current?.mode === skill && current.last_adoption?.commanded_velocity
        && await evaluate(`!${field("walk-speed")}.hidden && !${field("walk-speed-zero")}.disabled`)
        && accept(current) && current;
    }, description);
    const key = async (value, code, identifier) => {
      for (const type of ["keyDown", "keyUp"]) {
        await send("Input.dispatchKeyEvent", { type, key: value, code, windowsVirtualKeyCode: identifier });
      }
    };
    const initial = await adoption(() => true, "the first adopted Walk command");
    assert.equal(await evaluate(`!${field("walk-speed-zero")}.hidden && !${field("walk-stop")}.hidden
      && ${field("walk-speed-zero")}.nextElementSibling === ${field("walk-stop")}
      && !${field("walk-stop")}.classList.contains("stop-primary")`), true);
    await until(() => evaluate(`document.activeElement === ${field("walk-speed")}`),
      "keyboard focus after Run skill");
    const adopted = initial.last_adoption.commanded_velocity;
    const forward = "forward_m_per_s";
    const yaw = "yaw_rad_per_s";
    const sameRun = (newer, previous) => newer.grant === initial.grant
      && newer.device_generation === initial.device_generation
      && newer.last_adoption.transaction.generation === initial.device_generation
      && newer.last_adoption.number !== previous.last_adoption.number;
    const next = (previous, fieldName, accept, description) => adoption(
      value => sameRun(value, previous) && accept(value.last_adoption.commanded_velocity[fieldName], value), description);
    const positiveForward = initial.walk_control[forward][1];
    const positiveYaw = initial.walk_control[yaw][1];
    assert.ok(positiveForward > 0 && positiveYaw > adopted[yaw]);
    const forwardUp = adopted[forward] < positiveForward;
    const zero = (value, result) => value === 0 && result.phase === "Supporting"
      && Object.values(result.last_adoption.commanded_velocity).every(component => component === 0);
    const confirmedZero = (description) => until(async () => {
      const stage = (await retainedManualRun())?.manualStart;
      return stage?.zero === true && stage.state === "Finished" && stage;
    }, description);
    const holdSpeedPrepare = () => evaluate(`
      window.manualMotionReplay.holdSpeedPrepare = true;
      delete window.manualMotionReplay.releaseSpeedPrepare;
    `);
    const speedPrepareHeld = () => until(
      () => evaluate('typeof window.manualMotionReplay.releaseSpeedPrepare === "function"'),
      "the delayed Walk speed preparation",
    );
    const moveFocusAndReleasePrepare = async () => {
      await evaluate(`${field("walk-stop")}.focus()`);
      assert.equal(await evaluate(`document.activeElement === ${field("walk-stop")}`), true);
      await evaluate("window.manualMotionReplay.releaseSpeedPrepare()");
    };
    await key(forwardUp ? "ArrowUp" : "ArrowDown", forwardUp ? "ArrowUp" : "ArrowDown", forwardUp ? 38 : 40);
    const moved = await next(initial, forward, value => forwardUp ? value > adopted[forward] : value < adopted[forward],
      "forward speed adopted from the keyboard");
    await key("ArrowLeft", "ArrowLeft", 37);
    const turned = await next(moved, yaw, value => value > moved.last_adoption.commanded_velocity[yaw],
      "turn speed adopted from the keyboard");
    await evaluate(`${field("walk-speed-yaw")}.focus()`);
    assert.equal(await evaluate(`document.activeElement === ${field("walk-speed-yaw")}`), true);
    await holdSpeedPrepare();
    await key("x", "KeyX", 88);
    await speedPrepareHeld();
    await moveFocusAndReleasePrepare();
    const stoppedWithX = await next(turned, forward, zero, "X to command zero after focus moved within the same page");
    const xReceipt = await confirmedZero("the original X receipt without another key");
    await evaluate(`${field("walk-speed")}.focus()`);
    await key("ArrowUp", "ArrowUp", 38);
    const resumedAfterX = await next(stoppedWithX, forward, value => value > 0, "walking after X");
    const startsBeforeStop = (await manualMotionReadback()).starts.length;
    await holdSpeedPrepare();
    await key("ArrowLeft", "ArrowLeft", 37);
    await speedPrepareHeld();
    await click("walk-speed-zero");
    assert.equal(await evaluate(`document.activeElement === ${field("walk-speed")}`), true);
    await moveFocusAndReleasePrepare();
    const stoppedWithButton = await next(resumedAfterX, forward, zero, "queued Stop to command zero on the same grant");
    const buttonReceipt = await confirmedZero("the original Stop receipt without another key");
    await text("walk-status", "Zero velocity applied.");
    assert.notDeepEqual(buttonReceipt.original, xReceipt.original);
    assert.equal((await manualMotionReadback()).starts.length, startsBeforeStop + 1);
    await evaluate(`${field("walk-speed")}.focus()`);
    await key("ArrowUp", "ArrowUp", 38);
    const resumedAfterButton = await next(stoppedWithButton, forward, value => value > 0, "walking after Stop");
    assert.deepEqual((await retainedManualRun()).original, original.original);
    await evaluate(`${field("walk-actions")}.scrollIntoView({ block: "start" })`);
    await screenshot("manual-walk.png");
    const closed = await cancelManualSkill(original);
    const hiddenStart = simulateExpiredCancel ? undefined : await verifyNoStartAfterLeaving(original);
    const hiddenVoice = simulateExpiredCancel ? undefined : await verifyNoVoiceSubmitAfterLeaving();
    await writeFile(join(evidence, "manual-walk.json"), JSON.stringify({
      skill, original, initial, moved, turned, stoppedWithX, xReceipt, resumedAfterX,
      stoppedWithButton, buttonReceipt, resumedAfterButton, closed, hiddenStart, hiddenVoice,
    }, null, 2));
  }

  async function verifyNoStartAfterLeaving(original) {
    await evaluate(`Object.assign(window.manualMotionReplay, { holdHandback: true, preparesAfterHandback: 0 });
      undefined;`);
    await click("walk-start");
    await until(() => evaluate(`typeof window.manualMotionReplay.releaseHandback === "function"
      && ${field("walk-start")}.disabled`), "the new run waiting on the old device release");
    await evaluate(`window.dispatchEvent(new PageTransitionEvent("pagehide"));
      window.manualMotionReplay.releaseHandback();`);
    await until(() => evaluate(`!${field("walk-start")}.disabled`), "the cancelled start to release the page");
    const { preparesAfterHandback } = await manualMotionReadback();
    assert.equal(preparesAfterHandback, 0);
    assert.deepEqual((await retainedManualRun()).original, original.original);
    await evaluate("delete window.manualMotionReplay.preparesAfterHandback");
    return { event: "pagehide", preparesAfterHandback };
  }

  async function verifyNoVoiceSubmitAfterLeaving() {
    const turn = "fixture-voice-turn";
    const original = [41, 56];
    await evaluate(`window.manualMotionReplay.voiceLeave = {
        original: ${JSON.stringify(original)}, prepares: [], submits: [], withdrawals: [],
      };
      window.voiceLeaveRun = runVoiceSkill(${JSON.stringify(turn)}, () => !document.hidden);
      undefined;`);
    await until(() => evaluate('typeof window.manualMotionReplay.voiceLeave.releasePrepare === "function"'),
      "the voice Prepare reply to be held");
    await evaluate(`Object.defineProperty(document, "hidden", { value: true, configurable: true });
      document.dispatchEvent(new Event("visibilitychange"));
      delete document.hidden;
      document.dispatchEvent(new Event("visibilitychange"));
      window.manualMotionReplay.voiceLeave.releasePrepare();`);
    await evaluate("window.voiceLeaveRun", true);
    const { voiceLeave: { prepares, submits, withdrawals } } = await manualMotionReadback();
    assert.deepEqual(prepares, [{ turn }, { turn, recovery_only: true }]);
    assert.deepEqual(submits, []);
    assert.deepEqual(withdrawals, [original]);
    assert.equal((await retainedManualRun()).pending, false);
    return { prepares, submits, withdrawals };
  }

  async function cancelManualSkill(original) {
    await click("walk-stop");
    if (simulateExpiredCancel) {
      await until(async () => {
        const { wrongOwner } = await manualMotionReadback();
        return wrongOwner && await evaluate(`${field("walk-handback")}.textContent.startsWith("Device release confirmed.")
          && !${field("walk-recover")}.disabled`);
      }, "ordinary handback after the explicit Cancel response was lost", 15000);
      assert.equal((await retainedManualRun()).pending, true);
      assert.equal(await evaluate(`${field("walk-start")}.disabled`), true);
      await evaluate("window.manualMotionReplay.expireLookup = true");
      await click("walk-recover");
    }
    const closed = await until(async () => {
      const { handback, submits, starts, cancels, expired, wrongOwner } = await manualMotionReadback();
      const cancellation = handback?.executions.find(item => item.execution_id === item.grant_owner)?.cancel;
      const saved = await retainedManualRun();
      return handback?.settled && cancellation?.state === "confirmed" && saved?.action === "cancel" && !saved.pending
        && (!simulateExpiredCancel || expired) && { saved, handback, submits, starts, cancels, expired, wrongOwner };
    }, "the original cancellation and device handback", 15000);
    assert.deepEqual(closed.saved.original, original.original);
    assert.deepEqual(closed.submits, [original.request]);
    assert.ok(closed.cancels.length >= 1);
    for (const id of closed.cancels) assert.deepEqual(id, original.original);
    await until(() => evaluate(`!${field("walk-start")}.disabled`), "Run skill to be available after Cancel");
    return closed;
  }

  async function verifyManualTransition(skill) {
    const original = await startManualSkill(skill);
    const startCheck = 'document.querySelector("#walk-stage-history button")';
    const startResult = 'document.querySelector("#walk-stage-history span")';
    const finished = `Execution ${original.manualStart.execution} · Finished`;
    await evaluate(`${field("walk-actions")}.querySelector("details").open = true`);
    await until(async () => {
      if (await evaluate(`${startResult}?.textContent === ${JSON.stringify(finished)}`)) return true;
      await evaluate(`if (!${startCheck}?.disabled) ${startCheck}?.click()`);
      await delay(200);
    }, "the original Transition Start to finish", 15000);
    const supporting = (view) => view.handback?.executions.find(item => {
      const report = item.locomotion;
      return report?.mode === skill && report.phase === "Supporting" && report.walk_control === null
        && report.last_adoption?.commanded_velocity === null
        && report.last_adoption.transaction.generation === report.device_generation;
    })?.locomotion;
    const firstSupport = await until(async () => supporting(await manualMotionReadback()),
      "device support after the transition");
    const held = await until(async () => {
      const current = supporting(await manualMotionReadback());
      return current
        && BigInt(current.last_adoption.transaction.request) > BigInt(firstSupport.last_adoption.transaction.request)
        && current;
    }, "a subsequent adopted support cycle");
    assert.equal(held.grant, firstSupport.grant);
    assert.equal(held.device_generation, firstSupport.device_generation);
    assert.equal(held.last_adoption.number, firstSupport.last_adoption.number);
    assert.equal(await evaluate(`${field("walk-speed")}.hidden && ${field("walk-speed-zero")}.hidden && ${field("walk-start")}.disabled
      && !${field("walk-stop")}.disabled && ${field("walk-task-state")}.textContent.includes(" · Active")`), true);
    await evaluate(`${field("walk-actions")}.scrollIntoView({ block: "start" })`);
    await screenshot("manual-transition.png");
    const closed = await cancelManualSkill(original);
    assert.deepEqual(closed.starts, [original.manualStart.request]);
    await writeFile(join(evidence, "manual-transition.json"), JSON.stringify({
      skill, original, finished, atSupport: firstSupport, held, closed,
    }, null, 2));
  }

  async function verifyChoice() {
    console.log("Ready");
    const expected = JSON.parse((await input.next()).value);
    const [choice] = expected.choices;
    await lookupTask(String(expected.task_id));
    assert.equal(await evaluate(`${field("pending-choices")}.hidden`), false);
    const displayed = await evaluate(`{
      const card = document.querySelector("#choice-list article");
      ({
        prompt: card.querySelector("h4").textContent,
        facts: Object.fromEntries(Array.from(card.querySelectorAll("dl > div"), (field) =>
          [field.querySelector("dt").textContent, field.querySelector("dd").textContent])),
        options: Array.from(card.querySelectorAll("ul li"), (option) => option.textContent),
      });
    }`);
    assert.equal(displayed.prompt, choice.contract.prompt);
    assert.deepEqual(displayed.options, choice.contract.options.map(String));
    assert.deepEqual(displayed.facts, {
      "Choice ID": String(choice.id),
      "Execution ID": String(choice.execution_id),
      "Execution revision": String(choice.revision),
      Responder: choice.responder,
      Authority: choice.contract.authority,
      "Deadline (provider ms)": String(choice.deadline_ms),
      Observation: `${choice.observation.value} ${choice.observation.value_type.unit}`,
      "Evidence ID": choice.observation.reference.id,
      "Sample time (provider ms)": String(choice.observation.reference.sampled_at_ms),
    });
    console.log("Visible");
    await evaluate(`${field("pending-choices")}.scrollIntoView({ block: "end" })`);
    await screenshot("console-pending-choice.png");
    await checkNarrowLayout();
    assert.equal((await input.next()).value, "Completed");
    await click("find");
    await text("task-state", "Succeeded");
    assert.equal(await evaluate(`${field("pending-choices")}.hidden`), true);
    console.log("Cleared");
  }

  async function verifyTask() {
    const [task, amendment] = parameters;
    await lookupTask(task);
    await text("task-state", "Interrupted");
    await text("revision", "3");
    assert.equal(await evaluate(`${field("pending-choices")}.hidden`), true);

    await changeMode("amendment");
    const { root } = await send("DOM.getDocument");
    const { nodeId } = await send("DOM.querySelector", { nodeId: root.nodeId, selector: "#original-id" });
    await send("DOM.setFileInputFiles", { nodeId, files: [amendment] });
    await click("find");
    await text("result-status", "Amendment receipt");
    await text("revision", "2");
    await text("task-state", "Active");
    assert.equal(await evaluate(`${field("pending-choices")}.hidden`), true);

    await send("Network.enable");
    const conditions = { latency: 0, downloadThroughput: -1, uploadThroughput: -1 };
    await send("Network.emulateNetworkConditions", { ...conditions, offline: true });
    await click("find");
    await text("connection", "Unavailable");
    await text("result-status", "Stale · previous lookup");
    await text("revision", "2");
    await send("Network.emulateNetworkConditions", { ...conditions, offline: false });
    await click("find");
    await text("connection", "Available");
    await text("result-status", "Amendment receipt");

    await changeMode("task");
    await click("find");
    await text("result-status", "Run record");
    await text("revision", "3");
    await screenshot("console-desktop.png");
    await checkNarrowLayout();
    console.log("Chrome verified current task, original amendment, offline state, and readback after reconnect.");
  }

  async function verifyControl() {
    const [number, grant] = parameters;
    const confirmed = scenario === "control";
    const invalid = scenario === "control-invalid";
    const status = confirmed ? "Handback confirmed" : "Handback unconfirmed";
    const openScope = async () => {
      await until(() => evaluate(`!${field("control-scope")}.disabled && ${field("control-scope")}.value`),
        "the configured control scope");
      await evaluate(`if (${field("control-scope")}.value === "joint") ${field("control-support")}.open = true;`);
      await click("control-connect");
      await until(() => evaluate(`!${field("control-send")}.disabled`), "an open control session");
    };
    await evaluate(`${field("control-number")}.value = ${JSON.stringify(number)}`);
    await evaluate(`${field("control-grant")}.value = ${JSON.stringify(grant)}`);
    assert.ok(await evaluate(`${field("control-send")}.disabled`));
    await openScope();
    await click("control-send");
    await text("control-status", invalid
      ? "Release outcome unknown. Look up the original release number."
      : `${status} · release ${number}`);
    const original = await evaluate(`${field("control-outcome")}.textContent`);
    if (invalid) {
      assert.equal(original, "");
      assert.ok(await evaluate(`${field("control-outcome")}.hidden`));
    } else {
      const closed = JSON.parse(original).Closed;
      assert.equal(closed.handed_back, confirmed);
      assert.equal(String(closed.grant), grant);
    }
    await send("Page.reload");
    await until(() => evaluate(`${field("control-number")}?.value === ""`), "the reloaded control panel");
    assert.ok(await evaluate(`${field("control-send")}.disabled`));
    await text("connection", "Unavailable");
    await evaluate(`${field("control-number")}.value = ${JSON.stringify(number)}`);
    await click("control-query");
    await text("control-status", invalid
      ? "Could not read the original release outcome from Robot Control."
      : `${status} · release ${number}`);
    await text("control-outcome", original);
    if (confirmed) {
      const canceled = [
        'window.dispatchEvent(new Event("blur"))',
        `${field("control")}.dispatchEvent(new PointerEvent("pointercancel", { bubbles: true }))`,
        `Object.defineProperty(document, "hidden", { configurable: true, value: true });
         document.dispatchEvent(new Event("visibilitychange"));
         delete document.hidden;`,
      ];
      for (const event of canceled) {
        await openScope();
        await evaluate(event);
        await until(() => evaluate(`!${field("control-scope")}.disabled
          && ${field("release-current")}.hidden && ${field("control-send")}.disabled`), "the closed control session");
      }
    }
    await evaluate(`${field("control")}?.scrollIntoView({ block: "end" })`);
    await screenshot(`${scenario}-release.png`);
    await checkNarrowLayout();
    if (!invalid) await writeFile(join(evidence, `${scenario}-release.json`), original);
    console.log(`Chrome verified ${scenario} for the release and its original-number lookup.`);
  }

  async function verifyObservations() {
    await text("observation-status", "Connected · waiting for feedback");
    console.log("Ready");
    const expected = JSON.parse((await input.next()).value);
    await text("observation-status", "Live");
    await text("observation-binding", expected.binding);
    await text("observation-boot", expected.boot);
    await text("observation-generation", expected.generation);
    await text("observation-time", expected.time);
    assert.match(await evaluate(`${field("observation-joints")}.textContent`), /elbow · 0 rad/);
    const receiptText = `${field("observation-receipt")}.textContent`;
    await until(() => evaluate(`${receiptText} && JSON.parse(${receiptText}).operation.number ===
      ${JSON.stringify(expected.release)}`), "the observed original release number");
    const receipt = await evaluate(receiptText);
    assert.equal(JSON.parse(receipt).operation.number, expected.release);
    assert.equal(JSON.parse(receipt).outcome.Closed.handed_back, true);
    await evaluate(`${field("observations")}.scrollIntoView({ block: "start" })`);
    await screenshot("console-observations.png");
    await checkNarrowLayout();
    await text("observation-status", "Stale · previous sample");
    console.log("Stale");
    await text("observation-status", "Disconnected · coverage unknown");
    assert.equal(await evaluate(`${field("observation-receipt")}.textContent`), "");
    console.log("Disconnected");
    await text("observation-status", "Connected · waiting for feedback");
    await text("observation-generation", "—");
    await text("observation-time", "—");
    console.log("Reconnected");
  }

  async function verifyJog() {
    if (scenario === "jog-lookup") {
      await evaluate(`window.fetch = new Proxy(window.fetch, {
        apply: (target, receiver, args) => window.deferJogPulse &&
          args[0] === "/api/control/session/pulse"
          ? Promise.resolve(new Response(null, { status: 204 }))
          : Reflect.apply(target, receiver, args)
      });`);
    }
    if (scenario === "jog-late-hold") {
      await evaluate(`window.fetch = new Proxy(window.fetch, {
        async apply(target, receiver, args) {
          const reply = await Reflect.apply(target, receiver, args);
          if (args[0].startsWith("/api/control/jog/hold/")) {
            window.heldJogReceipt = await reply.clone().json();
            await new Promise(resolve => { window.releaseJogReply = resolve; });
          }
          return reply;
        }
      });`);
    }
    const [axis, joint] = scenario === "board" ? [17, "right_elbow_pitch_joint"] : [22, "axis-5"];
    const openJoint = async (name) => {
      await until(() => evaluate(`[...${field("jog-joint")}.options].some(option => option.value === ${JSON.stringify(name)})`),
        "the provider joint list before focusing the picker");
      await evaluate(`${field("jog-joint")}.value = ${JSON.stringify(name)};
        ${field("jog-joint")}.dispatchEvent(new Event("change"));`);
      await until(() => evaluate(`!${field("jog-position")}.disabled`), "the selected motor range");
    };
    const target = (radians) => evaluate(`{
      const slider = ${field("jog-position")};
      slider.dispatchEvent(new PointerEvent("pointerdown"));
      slider.value = ${JSON.stringify(radians)};
      slider.dispatchEvent(new Event("input"));
    }`);
    const queryAcquire = async (number) => {
      await evaluate(`${field("jog-operation")}.value = "acquire";
        ${field("jog-number")}.value = ${JSON.stringify(number)};
        ${field("jog-query")}.requestSubmit();`);
      await text("control-status", `Closed · ${number}`);
    };
    const waitForClosure = (number) => until(() => evaluate(`consoleFetch("/api/control/jog/acquire/${number}",
      { headers: { "X-Control-Scope": "joint" } })
      .then(response => response.json()).then(value => value.Closed?.handed_back === true)`, true),
    "the provider's original Closed receipt");
    await evaluate(`{
      const fetcher = window.fetch;
      window.controlWrites = [];
      window.fetch = function(path, options) {
        if (typeof path === "string" && path.startsWith("/api/control/") && options.method === "POST") {
          window.controlWrites.push(path);
        }
        if (typeof path === "string" && path.startsWith("/api/control/jog/position/") && options.method === "POST") {
          window.positionOriginal = path.split("/").at(-1);
        }
        return fetcher.apply(this, arguments);
      };
    }`);
    await openJoint(joint);
    assert.equal(await evaluate(`${field("control-connect")}.closest("details") === ${field("control-support")}
      && ${field("release-current")}.hidden`), true);
    await evaluate(`${field("jog-joint")}.focus()`);
    assert.deepEqual(await evaluate("window.controlWrites"), []);
    assert.deepEqual(await evaluate(`[${field("jog-position")}.min, ${field("jog-position")}.max]`),
      ["-0.5", "0.5"]);
    assert.equal(await evaluate(`${field("control-grant")}.value`), "");
    if (scenario === "jog-lost-first-write") {
      const action = parameters[0] === "position" ? "position" : "acquire";
      await evaluate(`window.fetch = new Proxy(window.fetch, {
        async apply(target, receiver, args) {
          const reply = await Reflect.apply(target, receiver, args);
          if (args[0].startsWith("/api/control/jog/${action}/") && args[1].method === "POST") {
            window.lostMotorReply = await reply.json();
            throw new TypeError("Lost control response");
          }
          return reply;
        },
      });`);
      await target("0.125");
      await text("control-status", "Control operation outcome unknown. Look up the original number.");
      const operation = await evaluate(`${field("jog-number")}.value`);
      const lost = await evaluate("window.lostMotorReply");
      assert.ok(action === "position" ? lost.Submitted : lost.Granted);
      await until(() => evaluate(`${field("control-send")}.disabled && ${field("release-current")}.hidden`),
        "the write session to close after the lost reply");
      if (action === "acquire") {
        await waitForClosure(operation);
        await queryAcquire(operation);
      } else {
        await evaluate(`${field("jog-query")}.requestSubmit()`);
        await text("control-status", `Submitted · ${operation}`);
      }
      await writeFile(join(evidence, "lost-first-write.json"), JSON.stringify({
        action, operation, lost, receipt: JSON.parse(await evaluate(`${field("control-outcome")}.textContent`)),
        writes: await evaluate("window.controlWrites"),
      }));
      return;
    }
    if (scenario === "jog") {
      await evaluate(`${field("control")}.scrollIntoView({ block: "start" })`);
      await screenshot("single-motor-ready.png");
      await evaluate(`window.fetch = new Proxy(window.fetch, {
        async apply(target, receiver, args) {
          const reply = await Reflect.apply(target, receiver, args);
          if (args[0] === "/api/control/session" && args[1].method === "POST") {
            await new Promise(resolve => { window.releaseMotorSession = resolve; });
          }
          return reply;
        },
      });`);
      await target("-0.375");
      await until(() => evaluate("Boolean(window.releaseMotorSession)"), "the first control session response");
      await click("release-current");
      await evaluate("window.releaseMotorSession(); window.releaseMotorSession = undefined");
      await until(() => evaluate(`${field("release-current")}.hidden`), "the canceled session to close");
      assert.deepEqual(await evaluate("window.controlWrites"), ["/api/control/session"]);
      await target("-0.375");
      await until(() => evaluate("Boolean(window.releaseMotorSession)"), "the next control session response");
      assert.equal(await evaluate(`${field("jog-position")}.disabled`), false);
      await target("0.125");
      assert.deepEqual(await evaluate("window.controlWrites"), ["/api/control/session", "/api/control/session"]);
      await evaluate("window.releaseMotorSession()");
      await until(() => evaluate("Boolean(window.positionOriginal)"), "the first slider position");
      await evaluate(`{
        const form = ${field("target-form")};
        const local = form.querySelector('[value="simulation"]');
        local.checked = true;
        local.dispatchEvent(new Event("change", { bubbles: true }));
        ${field("target-port")}.value = "1";
        form.requestSubmit();
      }`);
      await text("target-message", "Use Release control to finish the motor session before switching.");
      assert.equal(await evaluate("location.origin"), new URL(startupUrl).origin);
    } else {
      await target("0.125");
    }
    if (scenario === "jog-late-hold") {
      await until(() => evaluate("Boolean(window.releaseJogReply)"), "the provider Hold response");
      assert.equal(await evaluate("window.heldJogReceipt.Submitted.axes[0].adoption"), "Adopted");
      const grant = await evaluate(`${field("control-grant")}.value`);
      const hold = await evaluate(`${field("jog-number")}.value`);
      const acquire = (BigInt(hold) - 1n).toString();
      await waitForClosure(acquire);
      await queryAcquire(acquire);
      await evaluate("window.releaseJogReply()");
      await until(() => evaluate(`!${field("release-current")}.disabled && ${field("control-grant")}.value === ""`),
        "the late Hold settling with no position submission");
      assert.equal(await evaluate("Boolean(window.positionOriginal)"), false);
      assert.equal(await evaluate(`${field("jog-number")}.value`), acquire);
      await writeFile(join(evidence, "late-hold.json"), JSON.stringify({ grant, acquire, hold }));
      return;
    }
    await until(() => evaluate(`window.positionOriginal &&
      ${field("control-status")}.textContent === "Submitted · " + window.positionOriginal`),
    "the slider position submission");
    const operation = await evaluate("window.positionOriginal");
    const hold = (BigInt(operation) - 1n).toString();
    const grant = await evaluate(`${field("control-grant")}.value`);
    const original = await evaluate(`${field("control-outcome")}.textContent`);
    const adoption = JSON.parse(original).Submitted.axes[0];
    assert.deepEqual([adoption.axis, adoption.joint, adoption.adoption], [axis, joint, "Adopted"]);
    if (scenario === "jog-lookup") {
      const acquire = (BigInt(hold) - 1n).toString();
      await evaluate("window.deferJogPulse = true");
      await waitForClosure(acquire);
      await queryAcquire(acquire);
      assert.equal(await evaluate(`${field("control-grant")}.value`), "");
      await click("release-current");
      await until(() => evaluate(`!${field("jog-position")}.disabled && ${field("release-current")}.hidden`),
        "the explicit release before a new grant");
      await evaluate(`window.deferJogPulse = false; ${field("jog-joint")}.blur()`);
      await openJoint("axis-6");
      await target("0.125");
      await until(() => evaluate(`${field("control-grant")}.value !== "" &&
        ${field("control-status")}.textContent.startsWith("Submitted")`), "the new joint grant");
      const successor = await evaluate(`${field("control-grant")}.value`);
      assert.notEqual(successor, grant);
      await queryAcquire(acquire);
      assert.equal(await evaluate(`${field("control-grant")}.value`), successor);
    }
    if (scenario === "jog-expiry") {
      await until(() => evaluate(`${field("control-grant")}.value === "" && !${field("release-current")}.hidden
        && !${field("release-current")}.disabled`), "the Release control action after grant expiry");
      await click("release-current");
      await until(() => evaluate(`${field("release-current")}.hidden && !${field("control-scope")}.disabled`),
        "the expired session to close on release");
    }
    await evaluate('window.dispatchEvent(new Event("blur"))');
    await until(() => evaluate(`${field("control-send")}.disabled`), "the provider session close");
    await send("Page.reload");
    await text("connection", scenario === "board" ? "Available" : "Unavailable");
    await evaluate(`${field("jog-operation")}.value = "position";
      ${field("jog-number")}.value = ${JSON.stringify(operation)};
      ${field("jog-query")}.requestSubmit();`);
    await text("control-status", `Submitted · ${operation}`);
    await text("control-outcome", original);
    await writeFile(join(evidence, "jog.json"), JSON.stringify({
      grant, hold, operation, acquire: (BigInt(hold) - 1n).toString(), receipt: JSON.parse(original),
    }));
    console.log("Chrome verified the selected joint, position, session close and original-number lookup.");
  }

  async function verifyJogEndpoints() {
    const limits = JSON.parse(parameters[0]);
    const refresh = parameters[1] === "refresh";
    const slider = field("jog-position");
    const picker = field("jog-joint");
    await evaluate(`{
      const fetchConsole = window.fetch;
      window.positionRequests = [];
      ${slider}.addEventListener("input", event => {
        window.lastRangeInput = { value: event.currentTarget.valueAsNumber, trusted: event.isTrusted };
      }, { capture: true });
      window.fetch = async function(path, options) {
        const position = typeof path === "string" && path.startsWith("/api/control/jog/position/")
          && options.method === "POST";
        const request = position ? { number: path.split("/").at(-1), joint: ${picker}.value,
          body: JSON.parse(options.body), raw: window.lastRangeInput, displayed: ${field("jog-target")}.textContent } : undefined;
        const reply = await fetchConsole.apply(this, arguments);
        if (request) window.positionRequests.push({ ...request, reply: await reply.clone().json() });
        return reply;
      };
    }`);
    const select = async (joint) => {
      await until(() => evaluate(`!${picker}.disabled
        && Array.from(${picker}.options).some(option => option.value === ${JSON.stringify(joint)})`),
      "the confirmed motor list");
      await evaluate(`${picker}.value = ${JSON.stringify(joint)};
        ${picker}.dispatchEvent(new Event("change"));`);
      await until(() => evaluate(`!${slider}.disabled && ${picker}.value === ${JSON.stringify(joint)}`),
        "the selected motor to settle");
    };
    const drag = async (side) => {
      const { x, right, y, start } = await evaluate(`{
        const slider = ${slider};
        slider.scrollIntoView({ block: "center" });
        const bounds = slider.getBoundingClientRect();
        const ratio = (slider.valueAsNumber - Number(slider.min)) / (Number(slider.max) - Number(slider.min));
        ({ x: bounds.left, right: bounds.right, y: bounds.top + bounds.height / 2,
           start: bounds.left + 8 + (bounds.width - 16) * ratio });
      }`);
      const end = side === "max" ? right - 1 : x + 1;
      await send("Input.dispatchMouseEvent", { type: "mousePressed", x: start, y, button: "left", buttons: 1, clickCount: 1 });
      await send("Input.dispatchMouseEvent", { type: "mouseMoved", x: end, y, button: "left", buttons: 1 });
      await send("Input.dispatchMouseEvent", { type: "mouseReleased", x: end, y, button: "left", clickCount: 1 });
    };
    const readback = [];
    const check = async (joint, expected, input) => {
      const before = await evaluate("window.positionRequests.length");
      await input();
      const receipt = await until(async () => (await evaluate("window.positionRequests")).slice(before)
        .find(row => row.joint === joint && Math.abs(row.body - expected) < 1e-8), "the position receipt");
      readback.push(receipt);
      await writeFile(join(evidence, "jog-endpoints.json"), JSON.stringify(readback, null, 2));
      assert.equal(receipt.body, expected);
      assert.equal(receipt.displayed, expected.toFixed(3));
      assert.ok(["Adopted", "AlreadySatisfied"].includes(receipt.reply.Submitted?.axes[0]?.adoption));
      return receipt;
    };
    for (const [index, { joint, min_rad: min, max_rad: max }] of limits.entries()) {
      await select(joint);
      if (index === 0 && refresh) {
        assert.notEqual(await evaluate(`Number(${slider}.max)`), max);
        await drag("max");
        await text("control-status", "Motor range changed. Check the range and adjust again.");
        assert.deepEqual(await evaluate("window.positionRequests"), []);
      }
      assert.deepEqual(await evaluate(`[Number(${slider}.min), Number(${slider}.max)]`), [min, max]);
      for (const [side, expected] of [["max", max], ["min", min]]) {
        assert.equal((await check(joint, expected, () => drag(side))).raw.trusted, true);
      }
      await check(joint, 0.125, () => evaluate(`{
        ${slider}.value = "0.125";
        ${slider}.dispatchEvent(new Event("input"));
      }`));
    }
    await click("release-current");
    await until(() => evaluate(`${field("release-current")}.hidden`), "the original slider session to close");
  }

  async function verifyObservationClock() {
    const expected = JSON.parse((await input.next()).value);
    await text("observation-status", "Connected · sample age unavailable");
    await text("observation-binding", expected.binding);
    await text("observation-boot", expected.boot);
    await text("observation-time", expected.time);
    await evaluate(field("observations") + ".scrollIntoView({ block: 'start' })");
    await screenshot("console-observation-clock.png");
    console.log("Chrome preserved the source timestamp with unknown sample age.");
  }

  async function checkAssistantCameraLayout(toggle) {
    const layout = () => evaluate(`{
      const voice = document.querySelector("#assistant .assistant-voice").getBoundingClientRect();
      const camera = ${field("main-camera")}.getBoundingClientRect();
      const voiceSwitch = ${field("voice-open")}.getBoundingClientRect();
      const cameraSwitch = ${field(toggle)}.getBoundingClientRect();
      ({
        sideBySide: camera.left >= voice.right && camera.top === voice.top,
        stacked: camera.top >= voice.bottom,
        equalSwitches: voiceSwitch.width === cameraSwitch.width && voiceSwitch.height === cameraSwitch.height,
      });
    }`);
    await send("Emulation.setDeviceMetricsOverride", {
      width: 1240, height: 900, deviceScaleFactor: 1, mobile: false,
    });
    assert.deepEqual(await layout(), { sideBySide: true, stacked: false, equalSwitches: true });
    await evaluate(`${field("assistant")}.scrollIntoView({ block: "center" })`);
    await screenshot("assistant-camera-desktop.png");
    await checkNarrowLayout();
    assert.deepEqual(await layout(), { sideBySide: false, stacked: true, equalSwitches: true });
    await evaluate(`${field("assistant")}.scrollIntoView({ block: "center" })`);
    await screenshot("assistant-camera-narrow.png");
  }

  async function verifyPreview() {
    const simulation = parameters.includes("simulation");
    const visible = (id) => evaluate(`!${field(id)}.hidden`);
    const cameraFrame = async () => {
      await text("camera-status", "Live");
      await text("camera-source-status", "Live");
      assert.ok(await visible("camera-canvas"));
      const sampled = await evaluate(`sampleRobotCamera(undefined, AbortSignal.timeout(1500))
        .then(frame => ({ type: frame?.jpeg.type, size: frame?.jpeg.size }))`, true);
      assert.equal(sampled.type, "image/jpeg");
      assert.ok(sampled.size > 0);
    };
    assert.equal(await evaluate('document.querySelector("#assistant #camera-canvas") !== null'), true);
    assert.equal(await evaluate('document.querySelector("#sensor-camera button, #sensor-camera canvas, #sensor-camera video, #sensor-camera details")'), null);
    assert.ok(await evaluate(`${field("sensor-camera")}.querySelector(".source-detail").textContent`));
    assert.equal(await evaluate(`${field("camera-local")} === null`), true);
    await text("camera-preview-title", simulation ? "Simulation camera" : "Robot camera");
    assert.ok(await cameraPressed("camera-toggle", false));
    assert.ok(!await visible("camera-status"));
    if (!simulation) {
      await until(() => evaluate(`${field("robot-status")}.textContent.startsWith("Reference pose · ")`),
        "a reference pose before feedback");
      await evaluate(field("robot-canvas") + ".scrollIntoView({ block: 'start' })");
      await screenshot("robot-reference.png");
    }
    await click("camera-toggle");
    await cameraFrame();
    assert.ok(await cameraPressed("camera-toggle", true));
    await evaluate(field("camera-canvas") + ".scrollIntoView({ block: 'center' })");
    await screenshot("camera.png");
    if (simulation) await checkAssistantCameraLayout("camera-toggle");
    console.log("Preview ready");
    if (!simulation) {
      assert.equal((await input.next()).value, "Feedback sent");
      await until(() => evaluate(`${field("robot-status")}.textContent.startsWith("1 joint · relative to base")`),
        "a live joint measurement");
      await evaluate(field("robot-canvas") + ".scrollIntoView({ block: 'start' })");
      await screenshot("robot-feedback.png");
      console.log("Feedback shown");
    }
    assert.equal((await input.next()).value, "Provider stopped");
    await text("camera-status", "No current frame");
    await text("camera-source-status", "No current frame");
    assert.ok(!await visible("camera-canvas"));
    assert.equal(await evaluate("sampleRobotCamera(undefined, AbortSignal.timeout(1500))"), undefined);
    console.log("Frame cleared");
    assert.equal((await input.next()).value, "Provider started");
    await cameraFrame();
    await click("camera-toggle");
    assert.ok(!await visible("camera-canvas"));
    assert.ok(await cameraPressed("camera-toggle", false));
    assert.ok(!await visible("camera-status"));
    await text("camera-source-status", "Stopped");
    assert.deepEqual(await evaluate("window.previewCameraRequests"), []);
    assert.deepEqual(await evaluate("window.previewAssistantRequests"), []);
    await checkNarrowLayout();
    console.log("Preview stopped");
  }

  async function verifyLocalCamera() {
    const video = field("camera-local");
    const toggle = "laptop-camera-toggle";
    const status = "laptop-camera-status";
    const unconfigured = () => evaluate(`Array.from(document.querySelectorAll(".sensor-table tbody tr"))
      .find(row => row.cells[0].textContent === "Main camera").cells[1].textContent === "Not configured"`);
    const ended = (index) => evaluate(`window.cameraStreams[${index}]?.getTracks()
      .every(track => track.readyState === "ended")`);
    await text("laptop-camera-preview-title", "Laptop camera");
    assert.ok(await cameraPressed(toggle, false));
    assert.equal(await evaluate(`${field(status)}.hidden`), true);
    assert.deepEqual(await evaluate("window.cameraRequests"), []);
    assert.equal(await evaluate('document.querySelector("#assistant #camera-canvas") === null'), true);
    assert.equal(await unconfigured(), true);
    assert.equal(await evaluate(`${video}.hidden && ${video}.srcObject === null`), true);
    await click(toggle);
    await text(status, "Live");
    assert.ok(await cameraPressed(toggle, true));
    assert.equal(await unconfigured(), true);
    assert.deepEqual(await evaluate("window.cameraRequests"), [{ video: true, audio: false }]);
    assert.equal(await evaluate(`${video}.videoWidth > 0 && ${video}.srcObject.getAudioTracks().length === 0`), true);

    await checkAssistantCameraLayout(toggle);

    await click(toggle);
    assert.ok(await cameraPressed(toggle, false));
    assert.equal(await evaluate(`${field(status)}.hidden`), true);
    assert.equal(await ended(0), true);
    await evaluate("window.deferCamera = true");
    await click(toggle);
    await until(() => evaluate('typeof window.deliverCamera === "function"'), "the delayed permission result");
    assert.ok(await cameraPressed(toggle, true));
    await click(toggle);
    await evaluate("window.deliverCamera(); window.deferCamera = false");
    await until(() => ended(1), "the late video track to stop");
    assert.ok(await cameraPressed(toggle, false));
    assert.equal(await evaluate(`${field(status)}.hidden`), true);
    assert.equal(await evaluate(`${video}.hidden && ${video}.srcObject === null`), true);
    await click(toggle);
    await text(status, "Live");
    await evaluate('window.dispatchEvent(new PageTransitionEvent("pagehide"))');
    assert.equal(await ended(2), true);

    if (parameters.includes("startup-timeout")) {
      await evaluate("window.deferCamera = true; window.deliverCamera = undefined");
      await click(toggle);
      await text(status, "Allow camera access in your browser…");
      await until(() => evaluate('typeof window.deliverCamera === "function"'), "the held camera permission result");
      await text(status, "Camera permission timed out. Check your browser settings and try again.", 17_000);
      assert.ok(await cameraPressed(toggle, false));
      await evaluate("window.deliverCamera(); window.deferCamera = false");
      await until(() => ended(3), "the timed-out permission result to stop");
      await evaluate("window.deferCameraPlayback = true");
      await click(toggle);
      await text(status, "Starting camera video…");
      await text(status, "Camera video did not start. Try starting the preview again.");
      assert.ok(await cameraPressed(toggle, false));
      assert.equal(await ended(4), true);
      await evaluate("window.deliverCameraPlayback(); window.deferCameraPlayback = false");
      await click(toggle);
      await text(status, "Live");
      await click(toggle);
      assert.ok(await cameraPressed(toggle, false));
      assert.equal(await ended(5), true);
    }
    console.log("Chrome verified local video only, the Assistant layout and preview cleanup.");
  }

  async function verifyRecorder() {
    await evaluate(`${field("recording-id")}.value = "18446744073709551615"`);
    await click("recording-start");
    await text("recording-state", "Recording");
    console.log("Recording started");
    assert.equal((await input.next()).value, "Samples retained");
    await click("recording-stop");
    await text("recording-state", "Saving recording");
    await until(async () => {
      await click("recording-inspect");
      await delay(40);
      return evaluate(`${field("recording-state")}.textContent === "Recording saved"`);
    }, "the sealed recording");
    const summary = JSON.parse(await evaluate(`${field("recording-summary")}.textContent`));
    assert.equal(summary.channels["1"].source_coverage.end_reason, "recorder_stopped");
    assert.equal(summary.channels["1"].source_coverage.tail_coverage, "unknown");
    await writeFile(join(evidence, "recording-summary.json"), JSON.stringify(summary));
    console.log("Recording saved");
  }

  async function verifyTeachingArchive() {
    for (const [id, release] of [["18446744073709551615", "2"], ["18446744073709551614", "4"]]) {
      await evaluate(`${field("recording-id")}.value = ${JSON.stringify(id)};
        ${field("recording-release-number")}.value = ${JSON.stringify(release)};`);
      await click("recording-start");
      await text("recording-state", "Recording");
      await click("recording-teaching-save");
      await text("recording-state", "Original release does not confirm handback");
      assert.equal(await evaluate(`${field("recording-release-receipt")}.textContent`), '"NotFound"');
      console.log(`Recording ${id} awaits its original release`);
      const expected = (await input.next()).value;
      await until(async () => {
        await click("recording-teaching-save");
        await delay(60);
        return evaluate(`${field("recording-state")}.textContent === "Recording saved"`);
      }, "the teaching archive after original handback");
      const receipt = JSON.parse(await evaluate(`${field("recording-release-receipt")}.textContent`));
      assert.equal(receipt.Closed.handed_back, true);
      await click("recording-playback-check");
      await text("recording-state", expected);
      assert.deepEqual(JSON.parse(await evaluate(`${field("recording-release-receipt")}.textContent`)), receipt);
      if (id === "18446744073709551615") {
        await evaluate(`window.fetch = new Proxy(window.fetch, {
          async apply(target, receiver, args) {
            const reply = await Reflect.apply(target, receiver, args);
            if (typeof args[0] === "string" && args[0].endsWith("/teaching/2")) {
              await new Promise(resolve => { window.releaseRecordingReply = resolve; });
            }
            return reply;
          }
        });`);
        await click("recording-playback-check");
        await until(() => evaluate("Boolean(window.releaseRecordingReply)"), "the held Recorder response");
        await evaluate(`${field("recording-release-number")}.value = "6";
          ${field("recording-release-number")}.dispatchEvent(new Event("input"));`);
        await text("recording-state", "");
        assert.ok(await evaluate(`${field("recording-release-receipt")}.hidden`));
        await evaluate("window.releaseRecordingReply()");
        await until(() => evaluate(`!${field("recording-playback-check")}.disabled`),
          "the obsolete Recorder response to complete");
        await text("recording-state", "");
        assert.ok(await evaluate(`${field("recording-release-receipt")}.hidden`));
      }
      console.log(`Recording ${id}: ${expected}`);
    }
  }

  async function verifyGimbal() {
    await until(() => evaluate(`Array.from(${field("control-scope")}.options).some(option => option.value === "gimbal")`),
      "the configured Gimbal scope");
    await evaluate(`${field("control-scope")}.value = "gimbal"`);
    await click("control-connect");
    await until(() => evaluate(`!${field("gimbal-control")}.hidden`), "authorized Gimbal mode");
    assert.ok(await evaluate(`${field("joint-control")}.hidden`));
    assert.deepEqual(await evaluate(`[${field("gimbal-yaw")}.min, ${field("gimbal-yaw")}.max,
      ${field("gimbal-pitch")}.min, ${field("gimbal-pitch")}.max]`), ["-30", "20", "-10", "12"]);
    await click("gimbal-acquire");
    await until(() => evaluate(`!${field("gimbal-home")}.disabled`), "the Gimbal grant");
    const originalGrant = await evaluate(`${field("control-grant")}.value`);
    const acquire = await evaluate(`${field("jog-number")}.value`);
    const submissions = {};
    for (const action of ["calibrate", "home", "relative", "stop"]) {
      if (action === "relative") {
        await evaluate(`${field("gimbal-yaw")}.value = "5"; ${field("gimbal-pitch")}.value = "-2";`);
      }
      await click(`gimbal-${action}`);
      const number = (BigInt(acquire) + BigInt(Object.keys(submissions).length) + 1n).toString();
      await text("control-status", `GimbalSubmitted · ${number}`);
      const receipt = await evaluate(`${field("control-outcome")}.textContent`);
      assert.equal(JSON.parse(receipt).GimbalSubmitted.adoption, "Adopted");
      submissions[action] = { number, receipt };
      if (action === "relative") {
        await text("observation-gimbal-pose", "Yaw 5° · Pitch -2° (calibration alignment) · Yaw rate 1.25°/s");
      }
    }
    await evaluate(`${field("control-number")}.value = "41"`);
    await click("control-send");
    await text("control-status", "Handback confirmed · release 41");
    const release = await evaluate(`${field("control-outcome")}.textContent`);
    const grant = JSON.parse(release, (key, value, context) =>
      key === "grant" && typeof value === "number" ? context.source : value).Closed.grant;
    assert.equal(String(grant), originalGrant);
    await until(() => evaluate(`${field("gimbal-control")}.hidden`), "the Gimbal session handback");
    await evaluate(`${field("jog-operation")}.value = "gimbal/home";
      ${field("jog-number")}.value = ${JSON.stringify(submissions.relative.number)};
      ${field("jog-query")}.requestSubmit();`);
    await text("control-status", `GimbalSubmitted · ${submissions.relative.number}`);
    assert.equal(await evaluate(`${field("control-outcome")}.textContent`), submissions.relative.receipt);
    await writeFile(join(evidence, "gimbal.json"), JSON.stringify({ originalGrant, acquire, submissions, release }));
    console.log("Chrome used the authorized Gimbal scope, verified the independent pose stream and read the original receipt.");
    if (await evaluate(`Array.from(${field("control-scope")}.options).some(option => option.value === "joint")`)) {
      await evaluate(`${field("control-scope")}.value = "joint"`);
      await verifyJog();
    }
  }

  async function verifyTeachingWorkflow() {
    const id = "18446744073709551615";
    await evaluate(`${field("recording-id")}.value = ${JSON.stringify(id)}`);
    await click("recording-start");
    await text("recording-state", "Recording");
    await until(() => evaluate(`!${field("control-scope")}.disabled`), "the configured scopes");
    await evaluate(`${field("control-scope")}.value = "teaching"`);
    await click("control-connect");
    await text("teaching-heading", "Teaching capture");
    await click("teaching-acquire");
    const teachingGrant = await until(() => evaluate(`${field("control-grant")}.value`), "the teaching grant");
    console.log(`Teaching grant ${teachingGrant}`);
    assert.equal((await input.next()).value, "Teaching samples observed");
    await evaluate(`${field("control-number")}.value = "401"`);
    await click("control-send");
    await text("control-status", "Handback confirmed · release 401");
    await until(() => evaluate(`!${field("control-scope")}.disabled`), "confirmed teaching handback");
    assert.equal(await evaluate(`${field("recording-release-number")}.value`), "401");
    await until(async () => {
      await click("recording-teaching-save");
      await delay(60);
      return evaluate(`${field("recording-state")}.textContent === "Recording saved"`);
    }, "the teaching archive to seal");
    const expectedSamples = scenario === "board" ? Number((await input.next()).value) : 2;
    assert.ok(Number.isSafeInteger(expectedSamples) && expectedSamples >= 2);
    await click("recording-playback-check");
    await text("recording-state", `Playback input verified · ${expectedSamples} waypoints`);
    await evaluate(`${field("control-scope")}.value = "playback"`);
    await click("control-connect");
    await text("teaching-heading", "Playback");
    await click("teaching-acquire");
    const playbackGrant = await until(() => evaluate(`${field("control-grant")}.value`), "the Playback grant");
    assert.notEqual(playbackGrant, teachingGrant);
    await click("playback-enable");
    await until(() => evaluate(`!${field("recording-playback")}.hidden`), "the acknowledged Playback hold");
    await click("recording-playback");
    const submit = await evaluate(`${field("jog-number")}.value`);
    await text("recording-state", `Playback Scheduled · ${submit}`);
    const scheduled = JSON.parse(await evaluate(`${field("recording-summary")}.textContent`));
    assert.equal(scheduled.Scheduled.grant.toString(), playbackGrant);
    await evaluate(`${field("jog-query")}.requestSubmit()`);
    await text("control-status", `Scheduled · ${submit}`);
    assert.deepEqual(JSON.parse(await evaluate(`${field("control-outcome")}.textContent`)), scheduled);
    await writeFile(join(evidence, "teaching-workflow.json"), JSON.stringify({ id, teachingGrant, playbackGrant, submit, scheduled }));
    console.log(`Playback scheduled ${submit}`);
    assert.equal((await input.next()).value, "Playback settled");
    await until(() => evaluate(`${field("recording-playback")}.hidden`), "the provider to clear the ended Playback grant");
  }

  await send("Page.enable");
  if (checksCancelRecovery) {
    const origin = new URL(startupUrl).origin;
    const response = await fetch(startupUrl);
    const instance = (await response.text()).match(/<meta name="console-instance" content="([0-9a-f]{32})">/)[1];
    await send("Page.addScriptToEvaluateOnNewDocument", { source: `
      if (location.origin === ${JSON.stringify(origin)}) {
        const fetchConsole = window.fetch.bind(window);
        const original = [41, 56];
        const run = { task_id: 101, revision: 1, goal: "Walk", state: "Interrupted", choices: [], executions: [1, 2] };
        const testReply = ${JSON.stringify(parameters[0])};
        const confirmed = testReply === "confirmed" || testReply === "lost-reply";
        const first = { number: "4", state: "unconfirmed", evidence: "First cancellation did not confirm handback." };
        const pending = testReply === "pending";
        const repeated = testReply === "repeated" || testReply === "busy-history";
        const retry = { number: "5", state: confirmed ? "confirmed" : pending || testReply === "mismatched" ? "pending" : "unconfirmed" };
        const finalRetry = { number: "6", state: "confirmed" };
        sessionStorage.setItem("onboard-walk-original", JSON.stringify({
          original, instance: ${JSON.stringify(instance)}, action: "submit", manual: true, pending: false, settled: true,
        }));
        window.cancelWrites = [];
        window.cancelReads = [];
        let cancelled = false;
        const retries = [];
        let holdHistory = repeated;
        const reply = body => new Response(JSON.stringify(body), { headers: { "Content-Type": "application/json" } });
        window.fetch = async (input, options) => {
          const path = new URL(input, location.href).pathname;
          if (path === "/api/preflight") return reply({ principal: "fixture", generation: 1 });
          if (path === "/api/original/submission") return reply(run);
          if (path === "/api/task-handbacks/101") {
            const resuming = pending && retries.at(-1)?.state === "pending";
            const previous = resuming ? first : retries.at(-1) ?? first;
            const ready = cancelled && (!retries.length || resuming || (repeated && retries.length === 1));
            return reply({ task_id: 101, settled: true, executions: [
              { execution_id: 2, grant_owner: 2, status: "Handback unconfirmed",
                handback_recovery_status: "ready", recover_execution: "2" },
              { execution_id: 1, grant_owner: 1, status: "Handback unconfirmed", release_recorded: true,
                recovery: { number: "3", handed_back: true }, cancel: cancelled ? first : null,
                cancel_retry: retries.at(-1) ?? null, handback_recovery_status: ready ? "ready" : "unavailable",
                after_cancel_release: ready ? previous.number : null, recover_execution: ready ? "1" : null },
            ] });
          }
          if (path.startsWith("/api/task-handbacks/101/cancel-release/1/")) {
            cancelReads.push(path);
            if (holdHistory) {
              holdHistory = false;
              await new Promise(resolve => { window.finishHistory = resolve; });
              if (testReply === "busy-history") return new Response(JSON.stringify({ detail: "Another read is in progress." }), { status: 429 });
            }
            const receipt = retries.find(attempt => attempt.number === path.split("/").at(-1));
            return receipt ? reply(receipt) : new Response(null, { status: 404 });
          }
          if (path === "/api/motion/cancel" || path.startsWith("/api/motion/recover-handback/")) {
            const after = new Headers(options.headers).get("X-After-Cancel-Release");
            cancelWrites.push({ path, original: Array.from(options.body), after });
            if (path === "/api/motion/cancel") {
              cancelled = true;
              return reply({ ...run, cancel: first });
            }
            if (!path.endsWith("/1")) return new Response(null, { status: 409 });
            if (after === "4" && !retries.length) {
              retries.push(retry);
              if (pending) throw new TypeError("Reply lost while the numbered attempt was pending.");
            } else if (after === "4" && pending && retries[0]?.state === "pending") {
              retries[0] = { ...retry, state: "confirmed" };
            } else if (after === "5" && repeated && retries.length === 1) retries.push(finalRetry);
            else return new Response(null, { status: 409 });
            if (testReply === "lost-reply" || retries.length === 2) throw new TypeError("The reply was lost after dispatch.");
            return reply({});
          }
          return fetchConsole(input, options);
        };
      }
    ` });
  }
  if (checksHandbackRecovery) {
    const launch = new URL(startupUrl);
    assert.equal(launch.protocol, "http:");
    assert.equal(launch.hostname, "127.0.0.1");
    await send("Page.addScriptToEvaluateOnNewDocument", { source: `
      if (location.origin === ${JSON.stringify(launch.origin)}) {
        const fetchConsole = window.fetch.bind(window);
        const original = [41, 56];
        const execution = "18446744073709551615";
        const run = { task_id: 101, revision: 1, goal: "Walk", state: "Interrupted", choices: [], executions: [Number(execution)] };
        sessionStorage.setItem("onboard-walk-original", JSON.stringify({ original, action: "withdraw", pending: false }));
        window.handbackReplay = { status: null, original, posts: [] };
        const reply = body => new Response(JSON.stringify(body), { headers: { "Content-Type": "application/json" } });
        window.fetch = async (input, options) => {
          const path = new URL(input, location.href).pathname;
          if (path === "/api/preflight") return reply({ principal: "fixture", generation: 1 });
          if (path === "/api/original/submission") return reply(run);
          if (path === "/api/task-handbacks/101") {
            const settled = handbackReplay.posts.length > 0;
            return reply({ task_id: run.task_id, settled, executions: [{
              execution_id: run.executions[0], status: "Handback unconfirmed", release_recorded: true,
              handback_recovery_status: settled ? undefined : handbackReplay.status ?? undefined,
              recover_execution: !settled && handbackReplay.status === "ready" ? execution : null,
              recovery: settled ? { number: "2", handed_back: true } : null,
            }] });
          }
          if (path.startsWith("/api/motion/recover-handback/")) {
            handbackReplay.posts.push({ execution: path.split("/").at(-1), original: Array.from(options.body) });
            return reply({});
          }
          return fetchConsole(input, options);
        };
      }
    ` });
  }
  if (scenario === "preview") {
    await send("Page.addScriptToEvaluateOnNewDocument", { source: `
      window.previewCameraRequests = [];
      window.previewAssistantRequests = [];
      if (navigator.mediaDevices) {
        navigator.mediaDevices.getUserMedia = (constraints) => {
          window.previewCameraRequests.push(constraints);
          throw new DOMException("Unexpected capture request during preview", "NotAllowedError");
        };
      }
      const fetchConsole = window.fetch;
      window.fetch = function (path, options) {
        if (typeof path === "string" && path.startsWith("/api/realtime") && options?.method === "POST") {
          window.previewAssistantRequests.push(path);
        }
        return fetchConsole.apply(this, arguments);
      };
    ` });
  }
  if (scenario === "local-camera") {
    await send("Page.addScriptToEvaluateOnNewDocument", { source: `
      const getCamera = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
      window.cameraRequests = [];
      window.cameraStreams = [];
      navigator.mediaDevices.getUserMedia = async (constraints) => {
        window.cameraRequests.push(constraints);
        const stream = await getCamera(constraints);
        window.cameraStreams.push(stream);
        if (window.deferCamera) await new Promise(resolve => { window.deliverCamera = resolve; });
        return stream;
      };
      const playCamera = HTMLMediaElement.prototype.play;
      HTMLMediaElement.prototype.play = function () {
        if (this.id === "camera-local" && window.deferCameraPlayback) {
          return new Promise(resolve => { window.deliverCameraPlayback = resolve; });
        }
        return playCamera.call(this);
      };
    ` });
  }
  if (checksManualMotion) {
    await send("Page.addScriptToEvaluateOnNewDocument", { source: `
      const fetchConsole = window.fetch.bind(window);
      window.manualMotionReplay = { submits: [], starts: [], cancels: [] };
      const expiredCancel = ${simulateExpiredCancel};
      const jsonResponse = (body, status = 200) => new Response(JSON.stringify(body), {
        status, headers: { "Content-Type": "application/json" },
      });
      window.fetch = async (input, options) => {
        const path = new URL(input, location.href).pathname;
        const voice = manualMotionReplay.voiceLeave;
        if (voice && path === "/api/motion/prepare") {
          const request = JSON.parse(options.body);
          voice.prepares.push(request);
          if (!request.recovery_only) await new Promise(resolve => { voice.releasePrepare = resolve; });
          return jsonResponse({ original: voice.original, request: [61, 63], skill: "fixture-walk", manual: true,
            session: "fixture-voice-session", heartbeat_ms: 60000 });
        }
        if (voice && path === "/api/motion/submit") {
          voice.submits.push(Array.from(options.body));
          return jsonResponse({ detail: "The fixture blocked an unexpected voice Submit after leaving." }, 409);
        }
        if (voice && path === "/api/motion/withdraw") {
          voice.withdrawals.push(Array.from(options.body));
          return jsonResponse({ disposition: "PreventedAdmission" });
        }
        if (path === "/api/motion/prepare" && manualMotionReplay.preparesAfterHandback !== undefined) {
          manualMotionReplay.preparesAfterHandback++;
          return jsonResponse({ detail: "The fixture blocked an unexpected Prepare after leaving." }, 409);
        }
        if (path === "/api/motion/submit") manualMotionReplay.submits.push(Array.from(options.body));
        if (path === "/api/motion/start/submit") manualMotionReplay.starts.push(Array.from(options.body));
        if (path === "/api/motion/cancel") manualMotionReplay.cancels.push(Array.from(options.body));
        const response = await fetchConsole(input, options);
        if (manualMotionReplay.holdSpeedPrepare && path === "/api/motion/start/prepare"
            && options.headers.get("Content-Type") === "application/json") {
          manualMotionReplay.holdSpeedPrepare = false;
          await new Promise(resolve => { manualMotionReplay.releaseSpeedPrepare = resolve; });
        }
        if (expiredCancel && response.ok && path === "/api/motion/cancel"
            && (await response.clone().json()).cancel?.state === "confirmed") {
          manualMotionReplay.cancelReplyLost = true;
          throw new TypeError("The fixture dropped the acknowledged Cancel response.");
        }
        if (expiredCancel && path === "/api/original/submission" && manualMotionReplay.expireLookup) {
          manualMotionReplay.expireLookup = false;
          manualMotionReplay.expired = true;
          return jsonResponse({ disposition: "Expired", detail: "The fixture expired the original Submit lookup." }, 422);
        }
        if (!response.ok || !path.startsWith("/api/task-handbacks/")) return response;
        if (manualMotionReplay.holdHandback) {
          manualMotionReplay.holdHandback = false;
          await new Promise(resolve => { manualMotionReplay.releaseHandback = resolve; });
        }
        const captured = response.clone().json();
        if (expiredCancel && manualMotionReplay.cancelReplyLost && !manualMotionReplay.expired) {
          const handback = await captured;
          const owner = handback.executions.find(item => item.cancel?.state === "confirmed");
          if (owner) {
            owner.grant_owner = null;
            manualMotionReplay.wrongOwner = true;
            manualMotionReplay.handback = handback;
            return jsonResponse(handback);
          }
        }
        void captured.then(value => { manualMotionReplay.handback = value; }).catch(() => {});
        return response;
      };
    ` });
  }
  if (checksControl || checksJog || checksGimbal || checksManualMotion || scenario === "teaching-workflow") {
    await send("Emulation.setFocusEmulationEnabled", { enabled: true });
  }
  await send("Emulation.setDeviceMetricsOverride", {
    width: 1360, height: 960, deviceScaleFactor: 1, mobile: false,
  });
  await send("Page.navigate", { url: startupUrl });
  if (scenario !== "local-camera") {
    await text("connection", checksControl || checksJog || checksGimbal || scenario.startsWith("observation")
      || scenario === "preview" || checksRecorder || checksTeachingScope ? (scenario === "board" ? "Available" : "Unavailable") : "Available");
  }
  assert.equal(await evaluate("location.hash"), "");
  if (scenario === "choice") await verifyChoice();
  else if (scenario === "walk-task") await verifyWalkTask();
  else if (checksManualWalk) await verifyManualWalk(parameters[0]);
  else if (checksManualTransition) await verifyManualTransition(parameters[0]);
  else if (checksHandbackRecovery) await verifyHandbackRecovery();
  else if (checksCancelRecovery) await verifyCancelRecovery();
  else if (scenario === "observations") await verifyObservations();
  else if (scenario === "observation-clock") await verifyObservationClock();
  else if (scenario === "preview") await verifyPreview();
  else if (scenario === "local-camera") await verifyLocalCamera();
  else if (scenario === "recorder") await verifyRecorder();
  else if (scenario === "teaching-archive") await verifyTeachingArchive();
  else if (scenario === "teaching-workflow") await verifyTeachingWorkflow();
  else if (checksTeachingScope) {
    const scopes = parameters[0] ? parameters[0].split(",") : [];
    await until(async () => {
      const configured = await evaluate(`Array.from(${field("control-scope")}?.options ?? [], option => option.value)`);
      return JSON.stringify(configured.sort()) === JSON.stringify(scopes.slice().sort());
    }, "the configured control scopes");
    assert.equal(await evaluate(`${field("recording-teaching")}.hidden`), !scopes.includes("teaching"));
    assert.ok(await evaluate(`!${field("recorder-form")}.hidden`));
  }
  else if (scenario === "board") {
    await until(() => evaluate(`Array.from(document.querySelectorAll("[data-tactile-points] li")).some(
      (row) => row.textContent.startsWith("fixture-palm · Index 3 · Key 4 ·"))`),
    "the configured contact point and its provider key code");
    await until(() => evaluate(`${field("robot-status")}.textContent.startsWith("Reference pose") ||
      ${field("robot-status")}.textContent.includes("relative to base")`), "the board 3D preview");
    await evaluate(field("robot-canvas") + ".scrollIntoView({ block: 'start' })");
    await screenshot("board-robot-preview.png");
    assert.equal(await evaluate('document.querySelector("#assistant #camera-canvas") !== null'), true);
    assert.equal(await evaluate(`${field("camera-local")} === null`), true);
    assert.ok(await cameraPressed("camera-toggle", false));
    await click("camera-toggle");
    await text("camera-status", "Live");
    await text("camera-source-status", "Live");
    assert.ok(await cameraPressed("camera-toggle", true));
    await evaluate(`${field("assistant")}.scrollIntoView({ block: "center" })`);
    await screenshot("board-assistant-camera.png");
    await click("camera-toggle");
    assert.ok(await cameraPressed("camera-toggle", false));
    await text("camera-source-status", "Stopped");
    await verifyGimbal();
    await verifyTeachingWorkflow();
  }
  else if (checksControl) await verifyControl();
  else if (scenario === "jog-endpoints") await verifyJogEndpoints();
  else if (checksJog) await verifyJog();
  else if (checksGimbal) await verifyGimbal();
  else await verifyTask();
} finally {
  await input.return();
  process.stdin.destroy();
  if (processHandle.exitCode === null && processHandle.signalCode === null) {
    const stopped = once(processHandle, "exit");
    if (socket?.readyState === WebSocket.OPEN) {
      socket.send(JSON.stringify({ id: 0, method: "Browser.close" }));
      await Promise.race([stopped, delay(1000, undefined, { ref: false })]);
    }
    if (processHandle.exitCode === null && processHandle.signalCode === null) {
      processHandle.kill();
      await stopped;
    }
  }
  socket?.close();
  await rm(profile, { recursive: true, force: true, maxRetries: 5 });
}
