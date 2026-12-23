// skydive 交互演示（macOS）：亲手体验实时采流、真人接管熔断和授权策略。
// 用法：bash scripts/demo.sh（会先编译模块）；或 node scripts/demo.mjs <skydive.node>
// 需要：运行它的终端有“输入监控”“辅助功能”“录屏与系统录音”权限。
import { createRequire } from "node:module";
import { execFileSync } from "node:child_process";
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { createInterface } from "node:readline/promises";
import { deflateSync, crc32 } from "node:zlib";
import path from "node:path";

const require = createRequire(import.meta.url);
const mod = require(process.argv[2]);
const outDir = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../target/demo");
mkdirSync(outDir, { recursive: true });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const rl = createInterface({ input: process.stdin, output: process.stdout });
const pause = (msg) => rl.question(`\n${msg}（按回车继续）`);
const frontPid = () =>
  Number(
    execFileSync(
      "osascript",
      ["-l", "JavaScript", "-e", "ObjC.import('AppKit'); $.NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier"],
      { encoding: "utf8" },
    ).trim(),
  );
// 切前台用 `open -a`（LaunchServices）。macOS 14 起是“协作式激活”：不在前台的进程（比如
// osascript）调 activate 会被系统忽略，只有 LaunchServices 打开应用能可靠地把它切到前台。
const appPaths = new Map();
function appPath(pid) {
  if (!appPaths.has(pid)) {
    const out = execFileSync(
      "osascript",
      ["-l", "JavaScript", "-e", `ObjC.import('AppKit'); $.NSRunningApplication.runningApplicationWithProcessIdentifier(${pid}).bundleURL.path.js`],
      { encoding: "utf8" },
    ).trim();
    appPaths.set(pid, out);
  }
  return appPaths.get(pid);
}
async function activate(pid) {
  execFileSync("open", ["-a", appPath(pid)]);
  for (let i = 0; i < 30; i++) {
    if (frontPid() === pid) return true;
    await sleep(100);
  }
  return false;
}
const bold = (s) => `\x1b[1m${s}\x1b[0m`;

// BGRA → PNG（不依赖第三方库）。
function savePng(file, { width, height, data }) {
  const raw = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) {
    const row = y * (width * 4 + 1);
    for (let x = 0; x < width; x++) {
      const s = (y * width + x) * 4;
      const d = row + 1 + x * 4;
      raw[d] = data[s + 2];
      raw[d + 1] = data[s + 1];
      raw[d + 2] = data[s];
      raw[d + 3] = 255;
    }
  }
  const chunk = (type, body) => {
    const len = Buffer.alloc(4);
    len.writeUInt32BE(body.length);
    const tb = Buffer.concat([Buffer.from(type), body]);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(crc32(tb));
    return Buffer.concat([len, tb, crc]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8;
  ihdr[9] = 6;
  writeFileSync(
    file,
    Buffer.concat([
      Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
      chunk("IHDR", ihdr),
      chunk("IDAT", deflateSync(raw)),
      chunk("IEND", Buffer.alloc(0)),
    ]),
  );
}

const perms = mod.permissions();
if (!perms.inputMonitoring || !perms.postEvents || !mod.screenCapturePermission()) {
  console.log("这个终端缺权限：", { ...perms, screenCapture: mod.screenCapturePermission() });
  console.log("到 系统设置 › 隐私与安全性 里给它打开“输入监控”“辅助功能”“录屏与系统录音”，重开终端后再试。");
  process.exit(1);
}
const terminalPid = frontPid();

console.log(bold("\nskydive 交互演示") + `（模块 ${mod.version()}）`);
console.log("会打开一个 TextEdit 文档当作“被操作的应用”。只有它被授权：只采它的画面、只允许操作它。");
await pause("准备好了吗？");

const doc = path.join(outDir, "skydive-demo.txt");
writeFileSync(doc, "");
execFileSync("open", ["-a", "TextEdit", doc]);
await sleep(1500);
const textEdit = Number(execFileSync("pgrep", ["-xn", "TextEdit"], { encoding: "utf8" }).trim());
// 只往演示自己打开的文档里打字：TextEdit 里可能还开着别的文档。把它的窗口带到最前，再核对一遍。
async function showDoc() {
  execFileSync("open", ["-a", "TextEdit", doc]);
  for (let i = 0; i < 30; i++) {
    await sleep(100);
    if (frontPid() !== textEdit) continue;
    try {
      const front = execFileSync("osascript", ["-e", 'tell application "TextEdit" to get path of front document'], { encoding: "utf8" }).trim();
      if (realpathSync(front) === realpathSync(doc)) return true;
    } catch {}
  }
  return false;
}

// ---------------------------------------------------------------- 1. 实时采流
console.log(bold("\n① 实时采流"));
const frames = [];
const capture = mod.CaptureSession.start({ pids: [textEdit], fps: 10 }, (f) => frames.push(f));
console.log(`采集中：只采 TextEdit（pid ${textEdit}），在显示器 ${capture.displayId} 上。`);
console.log("接下来 15 秒，请切到 TextEdit 随便打字、选中文字、拖动窗口，看下面的数字怎么变。");
console.log("（窗口不动时帧率会掉到 0：没有变化就不传像素，只靠心跳证明画面是最新的）");
await pause("开始");
await activate(textEdit);
const t0 = Date.now();
let seen = frames.length; // 只统计按回车之后的帧
while (Date.now() - t0 < 15000) {
  await sleep(1000);
  const batch = frames.slice(seen);
  seen = frames.length;
  let changed = 0;
  let total = 0;
  let regions = 0;
  for (const f of batch) {
    if (f.kind === "paused") continue;
    total = f.width * f.height;
    for (const r of f.regions) changed += r.width * r.height;
    regions += f.regions.length;
  }
  const pct = total ? ((changed / Math.max(1, batch.length) / total) * 100).toFixed(2) : "0.00";
  const keys = batch.filter((f) => f.kind === "key").length;
  const paused = batch.some((f) => f.kind === "paused");
  process.stdout.write(
    `  第 ${String(Math.round((Date.now() - t0) / 1000)).padStart(2)} 秒：${batch.length} 帧/秒，` +
      `${regions} 个变化区域，平均每帧变了画面的 ${pct}%` +
      (keys ? `，含 ${keys} 个完整帧` : "") +
      (paused ? "，窗口被遮住或最小化（暂停）" : "") +
      "\n",
  );
}

const t1 = performance.now();
const img = await capture.snapshot(2000);
const waited = (performance.now() - t1).toFixed(0);
const png = path.join(outDir, "snapshot.png");
savePng(png, img);
console.log(`\n快照：${img.width}x${img.height}，等了 ${waited}ms（保证比请求更新的那一帧）。已存到 ${png}`);
console.log("打开看看：只有 TextEdit 的窗口，其他应用（包括这个终端）都是黑的。");
execFileSync("open", [png]);
capture.stop();

// ---------------------------------------------------------------- 2. 真人接管熔断
console.log(bold("\n② 真人接管熔断"));
console.log("接下来 skydive 会在 TextEdit 里慢慢自动打一段字。");
console.log("打字过程中，你随时动一下鼠标或按任意键，它会立刻停住，并告诉你停在第几步。");
await pause("准备好就开始，开始后手先离开键鼠");

const engine = new mod.InputGuardEngine([]);
engine.start();
engine.setGrantedPids([textEdit]);
await showDoc();
await sleep(800);

const text = "skydive 正在替你打字。动一下鼠标试试，它会马上停下来。This is typed by skydive. ";
const actions = [];
for (let round = 0; round < 3; round++) {
  for (const ch of text) {
    actions.push({ type: "type", text: ch });
    actions.push({ type: "wait", ms: 70 });
  }
}
// 刚按的回车键松开时也会被当成真人输入：等键鼠安静 0.6 秒再复位熔断。
async function armWhenQuiet() {
  for (;;) {
    engine.reset();
    await sleep(600);
    if (engine.state() === "armed") return;
  }
}
for (let attempt = 1; attempt <= 3; attempt++) {
  if (!(await showDoc())) {
    console.log("  演示文档 skydive-demo.txt 没能到最前面：请手动点一下它的窗口，手再离开键鼠。");
    await sleep(3000);
  }
  await armWhenQuiet();
  if (!(await showDoc())) {
    console.log("  最前面的不是演示文档，这次不打字。");
    continue;
  }
  const started = performance.now();
  const report = JSON.parse(await engine.runBatch(JSON.stringify(actions)));
  const secs = ((performance.now() - started) / 1000).toFixed(1);
  await activate(terminalPid);
  if (report.outcome === "tripped") {
    const typed = Math.floor(report.executed / 2);
    const why = { user_input: "检测到真人键鼠输入", voice: "语音打断", host_stop: "宿主停止", guard_lost: "键鼠防护失效" }[report.reason] ?? report.reason;
    console.log(`  ✋ 停住了：${why}。打了 ${typed} 个字（共 ${actions.length / 2} 个），用时 ${secs}s。剩下的没有再发出去。`);
  } else if (report.outcome === "completed") {
    console.log(`  打完了（${secs}s）：你没有碰键鼠。`);
  } else {
    console.log(`  没有执行：${report.error}`);
  }
  if (attempt < 3) {
    const again = await rl.question("  再来一次？(y/回车跳过) ");
    if (again.trim().toLowerCase() !== "y") break;
  }
}

// ---------------------------------------------------------------- 3. 授权策略
console.log(bold("\n③ 授权策略：没授权的应用碰不到"));
console.log("现在前台是这个终端，它没有被授权。让 skydive 在这里打字：");
await activate(terminalPid);
await armWhenQuiet();
const denied = JSON.parse(await engine.runBatch(JSON.stringify([{ type: "type", text: "hello" }])));
if (denied.outcome === "failed" && /policy denied/.test(denied.error)) {
  console.log(`  ✓ 被拒绝：${denied.error}`);
  console.log("  （动作在发出前就被拒绝，终端里不会出现任何字符）");
} else {
  console.log(`  ✗ 没有被拒绝（${JSON.stringify(denied)}）：这是 bug，请把这段输出发给开发者。`);
}
engine.stop();

console.log(bold("\n演示结束。") + `TextEdit 文档和快照在 ${outDir}，可以随手删掉。`);
rl.close();
