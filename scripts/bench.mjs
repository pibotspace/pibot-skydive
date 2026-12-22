// Rough numbers for the native module on this machine, against one granted window that has a
// text area in front: injection latency, typing speed, how fast a running batch stops, and what
// capture costs. Types into that window and clears it again; keep hands off for ~30 s.
//
// node scripts/bench.mjs <skydive.node> <owner pid> <x> <y> [<window id>]
// x y: a point in the window's text area (global logical points on macOS, physical pixels on
// Windows). Window id: required on Windows and Linux (window capture), unused on macOS (the
// capture follows the pid).
import { createRequire } from "node:module";

const [modPath, pidArg, xArg, yArg, windowArg] = process.argv.slice(2);
const mod = createRequire(import.meta.url)(modPath);
const pid = Number(pidArg);
const at = { x: Number(xArg), y: Number(yArg) };
const mac = process.platform === "darwin";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const median = (xs) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];
const p95 = (xs) => [...xs].sort((a, b) => a - b)[Math.min(xs.length - 1, Math.floor(xs.length * 0.95))];
const ms = (n) => `${n.toFixed(1)} ms`;
const selectAll = { type: "key", key: "a", modifiers: mac ? { meta: true } : { control: true } };
const clear = [selectAll, { type: "key", key: "Backspace", modifiers: {} }];

const engine = new mod.InputGuardEngine([]);
engine.start();
engine.setGrantedPids([pid]);

async function batch(actions) {
  engine.reset();
  const t = performance.now();
  const report = JSON.parse(await engine.runBatch(JSON.stringify(actions)));
  const took = performance.now() - t;
  if (report.outcome !== "completed") throw new Error(`batch ${report.outcome}: ${report.reason ?? report.error}`);
  return took;
}

console.log(`skydive ${mod.version()} on ${process.platform}-${process.arch}, node ${process.version}`);
await sleep(600);
await batch([{ type: "click", x: at.x, y: at.y }, ...clear]);

// One click per batch: what a single agent step pays (JS -> engine -> checks -> OS -> report).
const clicks = [];
for (let i = 0; i < 20; i++) clicks.push(await batch([{ type: "click", x: at.x, y: at.y }]));
console.log(`click, one per batch: median ${ms(median(clicks))}, p95 ${ms(p95(clicks))}`);
const moves = [];
for (let i = 0; i < 20; i++) moves.push(await batch([{ type: "move", x: at.x + (i % 2) * 20, y: at.y }]));
console.log(`move, one per batch: median ${ms(median(moves))}, p95 ${ms(p95(moves))}`);

const ascii = "the quick brown fox jumps over the lazy dog ".repeat(12).slice(0, 500);
let took = await batch([{ type: "type", text: ascii }]);
console.log(`type 500 ASCII chars: ${ms(took)} (${Math.round(500 / (took / 1000))} chars/s)`);
await batch(clear);
const cjk = "键鼠防护屏幕采流帧差窗口授权密码保护".repeat(12).slice(0, 200);
took = await batch([{ type: "type", text: cjk }]);
console.log(`type 200 CJK chars: ${ms(took)} (${Math.round(200 / (took / 1000))} chars/s)`);
await batch(clear);

// A trip during typing: how long until the batch has really stopped.
const stops = [];
for (let i = 0; i < 5; i++) {
  engine.reset();
  // Long enough (about 1.5 s) to still be typing when the trip comes.
  const running = engine.runBatch(JSON.stringify([{ type: "type", text: ascii.repeat(6) }]));
  await sleep(100);
  const t = performance.now();
  engine.trip("user_input");
  const report = JSON.parse(await running);
  stops.push(performance.now() - t);
  if (report.outcome !== "tripped") throw new Error(`expected a trip, got ${report.outcome}`);
  await batch(clear);
}
console.log(`trip during typing -> batch stopped: median ${ms(median(stops))}, max ${ms(Math.max(...stops))}`);

// Capture at 10 fps: frames delivered and this process's CPU, idle and while typing.
async function captureFor(seconds, typing) {
  const frames = [];
  const capture = mac
    ? mod.CaptureSession.start({ pids: [pid], fps: 10 }, (f) => frames.push(f))
    : mod.WindowCapture.start({ window: Number(windowArg), fps: 10 }, (f) => frames.push(f));
  await sleep(1000);
  frames.length = 0;
  const cpu = process.cpuUsage();
  const t = performance.now();
  if (typing) {
    const end = t + seconds * 1000;
    while (performance.now() < end) {
      await batch([{ type: "type", text: "skydive " }]);
      await sleep(100);
    }
  } else {
    await sleep(seconds * 1000);
  }
  const wall = (performance.now() - t) / 1000;
  const used = process.cpuUsage(cpu);
  capture.stop();
  const kinds = {};
  for (const f of frames) kinds[f.kind] = (kinds[f.kind] ?? 0) + 1;
  const cpuPct = ((used.user + used.system) / 1e6 / wall) * 100;
  console.log(
    `capture 10 fps, ${typing ? "typing" : "idle"}: ${(frames.length / wall).toFixed(1)} frames/s ${JSON.stringify(kinds)}, process CPU ${cpuPct.toFixed(1)}%`,
  );
}
await captureFor(5, false);
await captureFor(5, true);
await batch(clear);
engine.stop();
