// 采流冒烟测试：真实采集运行本测试的终端 App 的窗口（需要该终端有“录屏与系统录音”权限，没有则跳过）。
// 用法：node scripts/capture-smoke.mjs <path-to-skydive.node>
import { createRequire } from "node:module";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";

const require = createRequire(import.meta.url);
const mod = require(process.argv[2]);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const step = (name) => console.log(`  ✓ ${name}`);

assert.equal(typeof mod.CaptureSession, "function");
step("CaptureSession exported");

if (!mod.screenCapturePermission()) {
  console.log("  - SKIP: grant Screen Recording to this terminal");
  process.exit(0);
}
step("screenCapturePermission() granted");

// 采最前面的 App：它一定有可见窗口（手动跑时是终端；无人值守时是当时在前台的 App）。
function hostPid() {
  const out = execFileSync(
    "osascript",
    ["-l", "JavaScript", "-e", "ObjC.import('AppKit'); $.NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier"],
    { encoding: "utf8" },
  );
  const pid = Number(out.trim());
  if (!Number.isInteger(pid) || pid <= 0) throw new Error(`no frontmost app: ${out}`);
  return pid;
}

// A test runner can supply its own window process instead of reading the foreground app.
const host = process.argv[3] === undefined ? hostPid() : Number(process.argv[3]);
assert.ok(Number.isSafeInteger(host) && host > 0, "expected a test window PID");
step(`host app pid: ${host}`);

assert.throws(() => mod.CaptureSession.start({ pids: [1], fps: 0 }, () => {}), /fps/);
assert.throws(() => mod.CaptureSession.start({ pids: [1], threshold: 256 }, () => {}), /threshold/);
step("invalid fps / threshold rejected");

const frames = [];
const session = mod.CaptureSession.start({ pids: [host], fps: 10 }, (f) => frames.push(f));
assert.ok(Number.isInteger(session.displayId) && session.displayId > 0, "displayId");
step(`capture started on display ${session.displayId}`);

// 等一个“有非黑像素”的 key 帧：首帧可能全黑（窗口尚未合成），要循环等，不能只看第一帧。
function hasNonBlack(frame) {
  for (const region of frame.regions) {
    const d = region.data;
    for (let i = 0; i + 2 < d.length; i += 4) {
      if (d[i] !== 0 || d[i + 1] !== 0 || d[i + 2] !== 0) return true;
    }
  }
  return false;
}

const deadline = Date.now() + 5000;
let key = null;
while (key === null) {
  key = frames.find((f) => f.kind === "key" && hasNonBlack(f)) ?? null;
  if (key !== null) break;
  if (Date.now() >= deadline) {
    const counts = {};
    for (const f of frames) counts[f.kind] = (counts[f.kind] || 0) + 1;
    throw new Error(
      `no non-black key frame within 5000ms (received ${frames.length} frames, kinds: ${JSON.stringify(counts)})`
    );
  }
  await sleep(50);
}
assert.equal(key.regions.length, 1);
assert.equal(key.regions[0].x, 0);
assert.equal(key.regions[0].y, 0);
assert.equal(key.regions[0].width, key.width);
assert.equal(key.regions[0].height, key.height);
assert.equal(key.regions[0].data.length, key.width * key.height * 4);
step(`first key frame ${key.width}x${key.height}`);

// 再收集 1500ms，校验每个 delta 帧的几何与数据长度。
const mark = frames.length;
await sleep(1500);
const deltas = frames.slice(mark).filter((f) => f.kind === "delta");
for (const f of deltas) {
  assert.equal(f.width, key.width, "delta frame width must equal the key frame's");
  assert.equal(f.height, key.height, "delta frame height must equal the key frame's");
  for (const r of f.regions) {
    assert.ok(r.x + r.width <= f.width, "delta region x + width within frame");
    assert.ok(r.y + r.height <= f.height, "delta region y + height within frame");
    assert.equal(r.data.length, r.width * r.height * 4);
  }
}
console.log(`  ✓ deltas: ${deltas.length}`);

assert.deepEqual(session.missingPids, []);
assert.deepEqual(session.update([], []), []);
assert.deepEqual(session.update([host, 999999]), [999999], "update() reports unknown pids");
assert.deepEqual(session.update([host]), []);
step("update() accepts new pid lists and reports the ones it could not include");

// 快照：晚于调用时刻的最新画面；画面不变时也会很快返回（空闲帧也算一次交付）。
for (let i = 0; i < 3; i++) {
  const t0 = Date.now();
  const img = await session.snapshot(2000);
  const waited = Date.now() - t0;
  assert.equal(img.width, key.width);
  assert.equal(img.height, key.height);
  assert.equal(img.data.length, img.width * img.height * 4);
  assert.ok(waited < 600, `snapshot waited ${waited} ms`);
}
step("snapshot() returns a newer full image within a few frames");

// snapshotImage: crop by global points, downscale, JPEG within the budget.
const bounds = session.displayBounds;
assert.ok(bounds.width > 0 && bounds.height > 0, "displayBounds");
assert.equal(mod.displayAt(bounds.x + 1, bounds.y + 1), session.displayId, "displayAt() finds the display");
const whole = await session.snapshotImage({ maxEdge: 800, maxBytes: 200 * 1024 });
assert.equal(whole.mimeType, "image/jpeg");
assert.ok(Math.max(whole.width, whole.height) <= 800, "maxEdge honoured");
assert.ok(whole.data.length <= 200 * 1024, `JPEG ${whole.data.length} bytes over budget`);
assert.equal(whole.data[0], 0xff);
assert.equal(whole.data[1], 0xd8);
assert.ok(whole.coverage > 0 && whole.coverage <= 1, `coverage ${whole.coverage}`);
assert.ok(Math.abs(whole.region.width - bounds.width) < 1, "whole display region");
const part = { x: bounds.x + 10, y: bounds.y + 10, width: 200, height: 100 };
const crop = await session.snapshotImage({ region: part, format: "bgra" });
assert.equal(crop.mimeType, "image/x-bgra");
assert.equal(crop.data.length, crop.width * crop.height * 4);
assert.ok(crop.region.x <= part.x && crop.region.x + crop.region.width >= part.x + part.width, "crop covers the region");
assert.ok(crop.region.width < part.width + 2, "crop stays near the region");
await assert.rejects(session.snapshotImage({ region: { x: -1e6, y: -1e6, width: 10, height: 10 } }), /outside/);
assert.throws(() => session.snapshotImage({ format: "png" }), /format/);
step(`snapshotImage(): ${whole.width}x${whole.height} JPEG ${whole.data.length} B, q${whole.quality}, region crop`);

// 不带回调的会话只服务快照，也不吊住进程。
const quiet = mod.CaptureSession.start({ pids: [host, 999999], fps: 10 });
assert.deepEqual(quiet.missingPids, [999999]);
let img;
for (let i = 0; i < 10; i++) {
  img = await quiet.snapshot(2000);
  if (img.data.some((b, j) => j % 4 !== 3 && b !== 0)) break;
}
assert.ok(img.width > 0 && img.data.length === img.width * img.height * 4);
const pending = quiet.snapshot(5000);
quiet.stop();
await assert.rejects(pending, /stopped/, "a waiting snapshot is released by stop()");
await assert.rejects(async () => quiet.snapshot(100), /stopped/);
step("callback-free session: missingPids, snapshot, stop releases waiters");

session.stop();
assert.equal(session.running, false);
const frozen = frames.length;
await sleep(500);
assert.equal(frames.length, frozen, "no callbacks may arrive after stop()");
assert.doesNotThrow(() => session.stop(), "stop() must be safe to call twice");
assert.throws(() => session.update([host]), /capture stopped/);
step("stop() ends the session; update() after stop is rejected");

// Reopen in the same host, not just in a fresh process. Exercise both direct
// capture and the desktop's first-frame discard. Never persist test pixels.
for (let i = 0; i < 24; i++) {
  const started = performance.now();
  const reopened = mod.CaptureSession.start({ pids: [host], fps: 10 });
  try {
    assert.deepEqual(reopened.missingPids, []);
    if (i % 2) await reopened.snapshot(600);
    const image = await reopened.snapshotImage({ timeoutMs: 600, maxEdge: 800 });
    assert.ok(image.data.length > 0 && image.coverage > 0);
    assert.ok(performance.now() - started < 2500, "reopen exceeded the desktop deadline");
  } finally {
    reopened.stop();
  }
  assert.equal(reopened.running, false);
  assert.doesNotThrow(() => reopened.stop());
  await assert.rejects(reopened.snapshot(100), /stopped/);
}
step("24 restarts returned fresh images and stopped cleanly");

// 进程必须能自己退出：若 stop() 后仍有东西吊着事件循环，3 秒后报错退出。
setTimeout(() => {
  console.error("process kept alive after stop()");
  process.exit(1);
}, 3000).unref();
console.log("capture smoke test passed");
