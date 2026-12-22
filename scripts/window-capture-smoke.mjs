// Windows / Linux smoke test of WindowCapture plus the input guard, end to end:
// node scripts/window-capture-smoke.mjs <skydive.node> <window id> <owner pid> [<x> <y>]
// x y: a point in the window's text area, clicked before typing so it has keyboard focus.
// The window must be a text editor in front (the runner opens one): the test types into it
// through the guarded engine and expects the capture to see the change.
import { createRequire } from "node:module";
import assert from "node:assert/strict";

const require = createRequire(import.meta.url);
const mod = require(process.argv[2]);
const window = Number(process.argv[3]);
const pid = Number(process.argv[4]);
const focusAt = process.argv[6] !== undefined ? { x: Number(process.argv[5]), y: Number(process.argv[6]) } : null;
const step = (name) => console.log(`  ✓ ${name}`);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

assert.ok(window > 0 && pid > 0, "usage: <module> <window id> <owner pid>");
assert.equal(mod.screenCapturePermission(), true);
step("screenCapturePermission()");

assert.throws(() => mod.WindowCapture.start({ window, fps: 0 }), /fps/);
assert.throws(() => mod.WindowCapture.start({ window: 1 }), /window not found/);
step("invalid options and unknown windows are rejected");

const frames = [];
const capture = mod.WindowCapture.start({ window, fps: 10 }, (f) => frames.push(f));
let img;
for (let i = 0; i < 10 && !img; i++) {
  try {
    img = await capture.snapshot(2000);
  } catch (e) {
    if (!/timeout/.test(e.message)) throw e;
  }
}
assert.ok(img, "a first snapshot within 20 s");
assert.equal(img.data.length, img.width * img.height * 4);
// onFrame runs on the JS thread a moment after the snapshot resolved.
for (let i = 0; i < 20 && !frames.some((f) => f.kind === "key"); i++) await new Promise((r) => setTimeout(r, 100));
assert.ok(frames.some((f) => f.kind === "key"), "a key frame reached onFrame");
step(`first snapshot ${img.width}x${img.height}`);

for (let i = 0; i < 3; i++) {
  const t0 = Date.now();
  await capture.snapshot(2000);
  assert.ok(Date.now() - t0 < 600, "still window: served by the heartbeat");
}
step("snapshots of a still window come within a few frames");

const engine = new mod.InputGuardEngine([]);
engine.start();
engine.setGrantedPids([pid]);
const before = frames.length;
const actions = [
  ...(focusAt ? [{ type: "click", x: focusAt.x, y: focusAt.y }, { type: "wait", ms: 300 }] : []),
  { type: "key", key: "a", modifiers: { control: true } },
  { type: "type", text: "skydive window capture ✓\n" },
];
const report = JSON.parse(await engine.runBatch(JSON.stringify(actions)));
assert.equal(report.outcome, "completed", JSON.stringify(report));
await sleep(800);
assert.equal(engine.state(), "armed", "our own typing never trips the fuse");
assert.ok(
  frames.slice(before).some((f) => f.kind === "delta" || f.kind === "key"),
  "typing into the window shows up as changed regions",
);
step(`guarded typing reached the window (${frames.length - before} frames after it)`);

engine.setGrantedPids([]);
const refused = JSON.parse(await engine.runBatch(JSON.stringify([{ type: "type", text: "no" }])));
assert.equal(refused.outcome, "failed");
assert.match(refused.error, /policy denied/);
step(`revoked grant refuses typing (${refused.error})`);
engine.stop();

capture.stop();
const frozen = frames.length;
await sleep(500);
assert.equal(frames.length, frozen, "no callback after stop()");
await assert.rejects(capture.snapshot(100), /stopped/);
assert.doesNotThrow(() => capture.stop());
step("stop(): no callbacks, snapshots rejected, safe twice");

setTimeout(() => {
  console.error("process kept alive after stop()");
  process.exit(1);
}, 3000).unref();
console.log("window capture smoke test passed");
