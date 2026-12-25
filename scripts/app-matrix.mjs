// Real apps, driven through the native module and checked against what the app really did.
//
//   node scripts/app-matrix.mjs <skydive.node> <target> [<target> ...]
//
// Targets: a browser opens a local test page (served on 127.0.0.1 by this script) that
// reports its fields, clicks, scroll position and the screen position of its elements back to
// us; an editor opens a scratch file that is typed into, saved and read back.
//   macOS:   bg-safari, bg-chromium: the background path (runBackgroundBatch) on a page in a
//            window that stays behind the app in front, on any Space; nothing may come forward
//   Windows: bg-edge, bg-notepad; Linux: bg-firefox, bg-texteditor: the same behind a cover
//            window this script opens in front (editors: type in the background, save with a
//            borrowed Ctrl+S, read the file back)
//   macOS:   safari, textedit, vscode, chromium (SKYDIVE_CHROMIUM: a Chromium or Electron
//            command line that opens the URL appended to it, e.g. an Electron app and its main.cjs)
//   Windows: edge, notepad, vscode
//   Linux:   firefox, chromium, gedit, texteditor (GNOME Text Editor)
// It takes over the desktop: keep hands off keyboard and mouse while it runs (real input trips
// the guard, by design). Browsers run under a profile of the test's own and Safari in a window of
// its own; at the end only what this script started is closed. The Notepad targets run only on a
// throwaway machine, with SKYDIVE_THROWAWAY_VM set to its host name: Notepad keeps every file in
// one shared session with the person's own tabs.
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdtempSync, openSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { homedir, hostname, tmpdir } from "node:os";
import { basename, join } from "node:path";

const [modPath, ...targets] = process.argv.slice(2);
const mod = createRequire(import.meta.url)(modPath);
const os = process.platform;
const mac = os === "darwin";
const win = os === "win32";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sh = (cmd, args) => execFileSync(cmd, args, { encoding: "utf8", windowsHide: true }).trim();
const scratch = mkdtempSync(join(tmpdir(), "skydive-apps-"));
const primary = mac ? { meta: true } : { control: true };
const TEXT = "skydive 测试 😀 abc";

// ---- the app in front --------------------------------------------------------------------
function frontPid() {
  if (mac) return Number(/(\d+)/.exec(sh("lsappinfo", ["info", "-only", "pid", sh("lsappinfo", ["front"])]))?.[1]);
  if (win)
    return Number(
      sh("powershell", [
        "-NoProfile",
        "-Command",
        'Add-Type -Name F -Namespace S -MemberDefinition \'[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow(); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr h, out uint p);\'; $p = 0; [void][S.F]::GetWindowThreadProcessId([S.F]::GetForegroundWindow(), [ref]$p); $p',
      ]),
    );
  // No active window at all (between windows, or while an app starts) reads as no front app.
  try {
    return Number(sh("xdotool", ["getactivewindow", "getwindowpid"]));
  } catch {
    return 0;
  }
}

// The executable of each target: only a front app that really is the target gets the grant
// (a wrong match once granted the terminal this runs in).
const EXECUTABLES = {
  safari: /\/Safari$/,
  textedit: /\/TextEdit$/,
  vscode: /(\/Code$|^Code$)/,
  edge: /^msedge$/i,
  notepad: /^notepad$/i,
  firefox: /firefox/,
  chromium: /chrom|Electron/i,
  gedit: /gedit/,
  texteditor: /gnome-text-edit/,
};

async function waitFront(target) {
  const want = EXECUTABLES[target];
  let last = "";
  for (let i = 0; i < 100; i++) {
    const pid = frontPid();
    if (pid && pid !== process.pid) {
      last = processName(pid);
      if (want.test(last) && runsOwnProfile(target, pid)) return pid;
    }
    await sleep(200);
  }
  throw new Error(`${target} never came to the front (front: ${last})`);
}

function processName(pid) {
  if (mac) return sh("ps", ["-o", "comm=", "-p", String(pid)]);
  if (win) return sh("powershell", ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).ProcessName`]);
  return sh("ps", ["-o", "comm=", "-p", String(pid)]);
}

// ---- the engine ---------------------------------------------------------------------------
const engine = new mod.InputGuardEngine([]);
engine.start();

async function run(pid, actions) {
  engine.setGrantedPids([pid]);
  // Our own last batch must not count; real input during the run must.
  engine.reset();
  await sleep(300);
  let report = JSON.parse(await engine.runBatch(JSON.stringify(actions)));
  // Real input before anything ran (someone at the machine): not a finding, try once more.
  if (report.outcome === "tripped" && report.executed === 0) {
    console.log(`    (tripped by real input before the batch started; retrying)`);
    await sleep(2000);
    engine.reset();
    await sleep(300);
    report = JSON.parse(await engine.runBatch(JSON.stringify(actions)));
  }
  if (report.outcome === "tripped") trips.push(report.reason);
  return report;
}
let trips = [];

// ---- results ------------------------------------------------------------------------------
const results = [];
function check(target, what, ok, detail = "") {
  results.push({ target, what, ok, detail });
  console.log(`  ${ok ? "✓" : "✗"} ${what}${detail ? `: ${detail}` : ""}`);
}

// ---- browsers: the test page --------------------------------------------------------------
const PAGE = `<!doctype html><meta charset="utf-8"><title>skydive app matrix</title>
<style>
  body { margin: 0; font: 20px sans-serif; }
  .row { height: 120px; display: flex; align-items: center; gap: 16px; padding: 0 24px; }
  input { font: 22px sans-serif; width: 520px; height: 56px; }
  button { font: 22px sans-serif; width: 220px; height: 80px; }
  #s { height: 260px; overflow-y: scroll; border: 1px solid #888; margin: 0 24px; }
  #s div { height: 40px; }
</style>
<div class="row"><input id="t" autocomplete="off"><span id="blank" style="width:200px;height:56px"></span></div>
<div class="row"><input id="p" type="password" autocomplete="off"><button id="b">0</button></div>
<div id="s"></div>
<script>
  const s = document.getElementById("s");
  for (let i = 0; i < 200; i++) s.appendChild(document.createElement("div")).textContent = "line " + i;
  let clicks = 0, down = null, bdown = 0, bup = 0;
  document.getElementById("b").addEventListener("mousedown", () => bdown++);
  document.getElementById("b").addEventListener("mouseup", () => bup++);
  document.addEventListener("mousedown", (e) => { down = { x: e.screenX, y: e.screenY, cx: e.clientX, cy: e.clientY, on: e.target.id || e.target.tagName }; report(); }, true);
  document.getElementById("b").onclick = () => { clicks++; document.getElementById("b").textContent = clicks; report(); };
  // Screen position of an element's centre: window position plus the browser's own frame
  // (assumed to be at the top), in CSS pixels; the driver scales by devicePixelRatio.
  const at = (id) => {
    const r = document.getElementById(id).getBoundingClientRect();
    const left = screenX + (outerWidth - innerWidth) / 2, top = screenY + (outerHeight - innerHeight);
    return { x: left + r.left + r.width / 2, y: top + r.top + r.height / 2, cx: r.left + r.width / 2, cy: r.top + r.height / 2 };
  };
  let timer;
  function report() {
    fetch("/state" + location.search, { method: "POST", body: JSON.stringify({
      t: document.getElementById("t").value, p: document.getElementById("p").value.length,
      c: clicks, bdown, bup, y: s.scrollTop, f: document.activeElement && document.activeElement.id,
      dpr: devicePixelRatio, down, at: { t: at("t"), p: at("p"), b: at("b"), s: at("s"), blank: at("blank") },
    }) }).then((r) => { if (r.status === 410) clearInterval(timer); }).catch(() => {});
  }
  for (const e of ["input", "focusin", "click"]) document.addEventListener(e, report, true);
  s.addEventListener("scroll", report);
  timer = setInterval(report, 300);
  report();
</script>`;

// Mouse page: drags (slider, a box moved with pointer events, text selection), double, right
// and middle clicks, hover, vertical and horizontal wheel scrolling. It reports what the page
// really saw, so every check is about the app's own events, not about what was sent.
const POINTER_PAGE = `<!doctype html><meta charset="utf-8"><title>skydive pointer matrix</title>
<style>
  body { margin: 0; font: 20px sans-serif; }
  .row { display: flex; align-items: center; gap: 24px; padding: 0 24px; }
  #r { width: 400px; }
  #zone { position: relative; width: 600px; height: 120px; border: 1px dashed #888; margin: 8px 24px; }
  #box { position: absolute; left: 0; top: 30px; width: 60px; height: 60px; background: #4a8; touch-action: none; }
  #txt { margin: 8px 24px; width: 640px; font: 22px sans-serif; }
  #ctx, #hover { width: 200px; height: 64px; border: 1px solid #888; display: flex; align-items: center; justify-content: center; user-select: none; }
  #card { width: 120px; height: 60px; background: #48c; color: #fff; display: flex; align-items: center; justify-content: center; }
  #drop { width: 260px; height: 70px; border: 2px dashed #888; display: flex; align-items: center; justify-content: center; }
  #v, #h { width: 300px; height: 170px; border: 1px solid #888; }
  #v { overflow-y: scroll; } #h { overflow-x: scroll; white-space: nowrap; }
  #v div { height: 40px; } #h span { display: inline-block; width: 120px; }
</style>
<div class="row" style="height:80px"><input id="r" type="range" min="0" max="100" value="0"><span id="blank" style="display:inline-block;width:200px;height:56px"></span></div>
<div id="zone"><div id="box"></div></div>
<div class="row" style="height:90px"><div id="card" draggable="true">card</div><div id="drop">drop here</div></div>
<p id="txt">alpha beta <span id="w">skydive</span> gamma delta epsilon zeta theta</p>
<div class="row" style="height:84px"><div id="ctx">menu</div><div id="hover">hover</div></div>
<div class="row" style="height:190px"><div id="v"></div><div id="h"></div></div>
<script>
  const $ = (id) => document.getElementById(id);
  for (let i = 0; i < 100; i++) $("v").appendChild(document.createElement("div")).textContent = "row " + i;
  for (let i = 0; i < 60; i++) $("h").appendChild(document.createElement("span")).textContent = "col " + i;
  let down = null, ctx = 0, mid = 0, hovered = false, moves = 0, dragging = null, drops = 0, overs = 0;
  $("card").addEventListener("dragstart", (e) => { e.dataTransfer.setData("text/plain", "card"); overs = 0; });
  $("drop").addEventListener("dragover", (e) => { e.preventDefault(); overs++; });
  $("drop").addEventListener("drop", (e) => { e.preventDefault(); if (e.dataTransfer.getData("text/plain") === "card") drops++; report(); });
  document.addEventListener("mousedown", (e) => {
    down = { cx: e.clientX, cy: e.clientY, on: e.target.id || e.target.tagName, button: e.button };
    if (e.button === 1) { mid++; e.preventDefault(); }
    report();
  }, true);
  $("ctx").addEventListener("contextmenu", (e) => { e.preventDefault(); ctx++; report(); });
  $("hover").addEventListener("mouseenter", () => { hovered = true; report(); });
  const box = $("box");
  box.addEventListener("pointerdown", (e) => { dragging = { x: e.clientX, left: box.offsetLeft }; box.setPointerCapture(e.pointerId); moves = 0; });
  box.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    moves++;
    box.style.left = Math.max(0, Math.min(540, dragging.left + e.clientX - dragging.x)) + "px";
  });
  box.addEventListener("pointerup", () => { dragging = null; report(); });
  const at = (id) => {
    const r = $(id).getBoundingClientRect();
    return { cx: r.left + r.width / 2, cy: r.top + r.height / 2, left: r.left, right: r.right, w: r.width, h: r.height,
             x: screenX + r.left + r.width / 2, y: screenY + (outerHeight - innerHeight) + r.top + r.height / 2 };
  };
  let timer;
  function report() {
    fetch("/state" + location.search, { method: "POST", body: JSON.stringify({
      r: Number($("r").value), boxLeft: box.offsetLeft, drops, overs, moves, sel: String(getSelection()), ctx, mid, hovered,
      vy: $("v").scrollTop, hx: $("h").scrollLeft, dpr: devicePixelRatio, down,
      at: { blank: at("blank"), card: at("card"), drop: at("drop"), r: at("r"), box: at("box"), txt: at("txt"), w: at("w"), ctx: at("ctx"), hover: at("hover"), v: at("v"), h: at("h") },
    }) }).then((r) => { if (r.status === 410) clearInterval(timer); }).catch(() => {});
  }
  for (const e of ["input", "mouseup", "dblclick", "selectionchange"]) document.addEventListener(e, report, true);
  $("v").addEventListener("scroll", report);
  $("h").addEventListener("scroll", report);
  timer = setInterval(report, 300);
  report();
</script>`;

// Background page: what the background path can do (press, menu, slider, scroll, text) and
// what it must refuse (a password field). Reports like the others, plus its input events.
const BACKGROUND_PAGE = `<!doctype html><meta charset="utf-8"><title>skydive background matrix</title>
<style>
  body { margin: 0; font: 20px sans-serif; }
  .row { display: flex; gap: 20px; padding: 10px 20px; align-items: center; }
  input[type=text], input[type=password] { width: 360px; height: 40px; font: 20px sans-serif; }
  button, #ctx { width: 160px; height: 56px; } #ctx { border: 1px solid #888; user-select: none; }
  #v, #h { width: 300px; height: 150px; border: 1px solid #888; }
  #v { overflow-y: scroll; } #h { overflow-x: scroll; white-space: nowrap; }
  #v div { height: 40px; } #h span { display: inline-block; width: 120px; }
</style>
<div class="row"><input id="t" type="text" autocomplete="off"><input id="p" type="password" autocomplete="off"></div>
<div class="row"><button id="b">0</button><div id="ctx">menu</div><input id="r" type="range" min="0" max="100" value="0" style="width:400px"></div>
<div class="row"><div id="v"></div><div id="h"></div></div>
<script>
  const $ = (id) => document.getElementById(id);
  for (let i = 0; i < 100; i++) $("v").appendChild(document.createElement("div")).textContent = "row " + i;
  for (let i = 0; i < 60; i++) $("h").appendChild(document.createElement("span")).textContent = "col " + i;
  let clicks = 0, ctx = 0, inputs = 0;
  $("b").onclick = () => { $("b").textContent = ++clicks; report(); };
  $("ctx").oncontextmenu = (e) => { e.preventDefault(); $("ctx").textContent = "menu " + ++ctx; report(); };
  $("t").addEventListener("input", () => { inputs++; report(); });
  const at = (id) => { const r = $(id).getBoundingClientRect(); return { cx: r.left + r.width / 2, cy: r.top + r.height / 2, left: r.left, right: r.right }; };
  let timer;
  function report() {
    fetch("/state" + location.search, { method: "POST", body: JSON.stringify({
      t: $("t").value, p: $("p").value.length, c: clicks, ctx, inputs, r: Number($("r").value), dpr: devicePixelRatio,
      vy: $("v").scrollTop, hx: $("h").scrollLeft, f: document.activeElement && document.activeElement.id,
      at: { t: at("t"), p: at("p"), b: at("b"), ctx: at("ctx"), r: at("r"), v: at("v"), h: at("h") },
    }) }).then((r) => { if (r.status === 410) clearInterval(timer); }).catch(() => {});
  }
  for (const e of ["focusin", "change"]) document.addEventListener(e, report, true);
  $("v").addEventListener("scroll", report); $("h").addEventListener("scroll", report);
  timer = setInterval(report, 250);
  report();
</script>`;

let state = null;
let page = 0;
const server = createServer((req, res) => {
  if (req.method === "POST" && req.url.startsWith("/state")) {
    // A page left open by an earlier target or run: tell it to stop reporting.
    if (req.url !== `/state?run=${page}`) {
      res.statusCode = 410;
      return res.end();
    }
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      try {
        state = JSON.parse(body);
      } catch {}
      res.end();
    });
    return;
  }
  res.setHeader("content-type", "text/html; charset=utf-8");
  res.end(req.url.startsWith("/pointer") ? POINTER_PAGE : req.url.startsWith("/background") ? BACKGROUND_PAGE : PAGE);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const base = `http://127.0.0.1:${server.address().port}/`;
let url = base;

async function waitState(pred, ms = 3000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (state && pred(state)) return true;
    await sleep(100);
  }
  return false;
}

// Browsers animate wheel scrolling (Edge for about half a second): wait until a value has stopped
// changing before taking it as where a scroll ended.
async function settled(key, ms = 4000) {
  const end = Date.now() + ms;
  let last = state?.[key], since = Date.now();
  while (Date.now() < end) {
    await sleep(100);
    if (state?.[key] !== last) { last = state?.[key]; since = Date.now(); }
    else if (Date.now() - since >= 600) break;
  }
  return last;
}

// Points are logical on macOS (CSS px = points at 100 % zoom) and physical on Windows. The page
// only guesses where its viewport is on screen (browsers differ in where their bars are), so a
// calibration click on a blank spot measures it: posted point minus the click's client position.
let origin = null;
const scale = () => (win ? state.dpr : 1);
const point = (p) =>
  origin
    ? { x: Math.round(origin.x + p.cx * scale()), y: Math.round(origin.y + p.cy * scale()) }
    : { x: Math.round(p.x * scale()), y: Math.round(p.y * scale()) };

async function calibrate(pid) {
  origin = null;
  const aim = point(state.at.blank);
  state.down = null;
  const r = await run(pid, [{ type: "click", ...aim }]);
  if (!(await waitState((s) => s.down)))
    throw new Error(`the calibration click never reached the page: ${JSON.stringify(r)} aimed ${JSON.stringify(aim)} blank ${JSON.stringify(state.at.blank)}`);
  origin = { x: aim.x - state.down.cx * scale(), y: aim.y - state.down.cy * scale() };
}

// The browser's own output, shown when a page never loads.
const browserLogPath = join(scratch, "browser.log");
const browserLog = () => openSync(browserLogPath, "a");
const browserTail = () => {
  try {
    return readFileSync(browserLogPath, "utf8").split("\n").filter(Boolean).slice(-8).join(" | ");
  } catch {
    return "";
  }
};
// ---- what this script started, and closing it ---------------------------------------------
const profiles = {}; // browser -> { dir, made }: made here, so removed here
const groups = []; // Linux: process groups (each started app leads its own)
const notepads = new Set(); // Windows: pids
const safariWindows = new Set(); // window ids

/**
 * A profile folder of the test's own: SKYDIVE_<BROWSER>_PROFILE (the VM scripts give a fresh one per
 * run, so no restored session or first-run page takes the window meant for the test page), or a new
 * one, inside the snap's own home where the browser is a snap, which can use no other place.
 */
function ownProfile(name) {
  if (!profiles[name]) {
    const given = process.env[`SKYDIVE_${name.toUpperCase()}_PROFILE`];
    const snap = join(homedir(), "snap", name, "common");
    profiles[name] = given
      ? { dir: given, made: false }
      : { dir: mkdtempSync(join(!win && existsSync(snap) ? snap : tmpdir(), "skydive-matrix-")), made: true };
  }
  return profiles[name].dir;
}

/** Whether `pid` is the browser this script started, not the person's own in front. */
function runsOwnProfile(target, pid) {
  const own = profiles[target]?.dir;
  if (!own) return true;
  const line = win
    ? sh("powershell", ["-NoProfile", "-Command", `(Get-CimInstance Win32_Process -Filter "ProcessId=${pid}").CommandLine`])
    : readFileSync(`/proc/${pid}/cmdline`, "utf8");
  return line.includes(own);
}

function start(cmd, args) {
  const child = spawn(cmd, args, { detached: true, stdio: ["ignore", browserLog(), browserLog()] });
  if (!win && child.pid) groups.push(child.pid);
  child.unref();
}

/** Opens the page in a new Safari window and remembers its id. */
function openSafari() {
  const id = Number(
    sh("osascript", ["-e", `tell application "Safari"
  make new document with properties {URL:"${url}"}
  repeat 100 times
    repeat with oneWindow in (get id of every window)
      set wid to contents of oneWindow
      try
        if URL of current tab of window id wid is "${url}" then return wid
      end try
    end repeat
    delay 0.1
  end repeat
end tell
return 0`]),
  );
  if (!id) throw new Error("Safari showed no window with the test page");
  safariWindows.add(id);
}

/** Closes the Safari windows opened here; one that got other tabs since loses only ours. */
function closeSafari() {
  for (const id of safariWindows)
    try {
      sh("osascript", ["-e", `tell application "Safari"
  repeat with i from (count of tabs of window id ${id}) to 1 by -1
    if (URL of tab i of window id ${id}) starts with "${base}" then
      if (count of tabs of window id ${id}) > 1 then
        close tab i of window id ${id}
      else
        close window id ${id}
      end if
    end if
  end repeat
end tell`]);
    } catch {}
  safariWindows.clear();
}

let closed = false;
function closeStarted() {
  if (closed) return;
  closed = true;
  macChromium?.kill();
  if (mac) closeSafari();
  for (const pid of groups)
    try {
      process.kill(-pid);
    } catch {}
  for (const pid of notepads)
    try {
      process.kill(pid);
    } catch {}
  if (win && profiles.edge)
    try {
      sh("powershell", ["-NoProfile", "-Command", `Get-CimInstance Win32_Process -Filter "Name='msedge.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine.Contains('${profiles.edge.dir.replaceAll("'", "''")}') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`]);
    } catch {}
  for (const { dir, made } of Object.values(profiles))
    if (made)
      try {
        // A browser can hold its profile for a moment after it ends.
        rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
      } catch {}
}
process.on("exit", closeStarted);
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(1));

let macChromium = null;
function openBrowser(target) {
  if (target === "safari") {
    openSafari();
    // To the front: only LaunchServices can do that for a process that is not in front itself.
    return execFileSync("open", ["-a", "Safari"]);
  }
  if (target === "edge") {
    const exe = [process.env["ProgramFiles(x86)"], process.env.ProgramFiles]
      .filter(Boolean)
      .map((d) => join(d, "Microsoft\\Edge\\Application\\msedge.exe"))
      .find((p) => existsSync(p));
    if (!exe) throw new Error("Microsoft Edge not found");
    return start(exe, [`--user-data-dir=${ownProfile("edge")}`, "--no-first-run", "--no-default-browser-check", "--new-window", url]);
  }
  if (target === "firefox") return start("firefox", ["-profile", ownProfile("firefox"), "--new-window", url]);
  if (target === "chromium" && mac) {
    const [cmd, ...args] = (process.env.SKYDIVE_CHROMIUM ?? "").split(" ").filter(Boolean);
    if (!cmd) throw new Error("set SKYDIVE_CHROMIUM to a Chromium command line on macOS");
    // Each start is its own process whose window opens where the last one did: close the last.
    macChromium?.kill();
    macChromium = spawn(cmd, [...args, url], { stdio: "ignore" });
    return;
  }
  if (target === "chromium") {
    // --no-sandbox only when the test runs as root, which Chromium requires; --test-type drops
    // the warning bar that flag adds, which would push the page down.
    const root = process.getuid?.() === 0 ? ["--no-sandbox", "--test-type"] : [];
    return start("chromium", [`--user-data-dir=${ownProfile("chromium")}`, ...root, "--force-renderer-accessibility", "--no-first-run", "--no-default-browser-check", "--new-window", url]);
  }
  throw new Error(`unknown browser ${target}`);
}

async function browser(target) {
  console.log(`\n== ${target}`);
  state = null;
  trips = [];
  page = Date.now();
  url = `${base}?run=${page}`;
  openBrowser(target);
  if (!(await waitState(() => true, 90000))) return check(target, "test page loaded", false, browserTail());
  const pid = await waitFront(target);
  check(target, "test page loaded", true, `front pid ${pid} (${processName(pid)})`);
  await calibrate(pid);

  let r = await run(pid, [{ type: "click", ...point(state.at.t) }, { type: "wait", ms: 200 }, { type: "type", text: TEXT }]);
  let ok = await waitState((s) => s.t === TEXT);
  check(target, "click a text field and type (CJK, emoji)", r.outcome === "completed" && ok, ok ? "" : `${r.outcome} ${r.error ?? r.reason ?? ""} field=${JSON.stringify(state.t)} focus=${state.f} aimed=${JSON.stringify(point(state.at.t))} down=${JSON.stringify(state.down)}`);

  r = await run(pid, [{ type: "key", key: "a", modifiers: primary }, { type: "type", text: "replaced" }]);
  ok = await waitState((s) => s.t === "replaced");
  check(target, "select-all shortcut, then type over it", r.outcome === "completed" && ok, ok ? "" : `${r.outcome} field=${JSON.stringify(state.t)} focus=${state.f} aimed=${JSON.stringify(point(state.at.t))} down=${JSON.stringify(state.down)}`);

  const before = state.c;
  for (let i = 0; i < 3; i++) r = await run(pid, [{ type: "click", ...point(state.at.b) }]);
  ok = await waitState((s) => s.c === before + 3);
  check(target, "three clicks on a button", r.outcome === "completed" && ok, ok ? "" : `clicks ${state.c - before}, button mousedown ${state.bdown} mouseup ${state.bup}, ${r.outcome}${r.reason ? " " + r.reason : ""}`);

  r = await run(pid, [{ type: "scroll", ...point(state.at.s), dx: 0, dy: 5 }]);
  ok = await waitState((s) => s.y > 0);
  const down = await settled("y");
  r = await run(pid, [{ type: "scroll", ...point(state.at.s), dx: 0, dy: -2 }]);
  const up = await waitState((s) => s.y < down);
  await settled("y");
  check(target, "scroll down, then up", ok && up, `scrollTop ${down} -> ${state.y}`);

  r = await run(pid, [{ type: "click", ...point(state.at.p) }, { type: "wait", ms: 300 }]);
  await waitState((s) => s.f === "p");
  r = await run(pid, [{ type: "type", text: "secret" }]);
  await sleep(500);
  check(
    target,
    "typing into a password field is refused",
    r.outcome === "failed" && /secure input/.test(r.error ?? "") && state.p === 0,
    `${r.outcome} ${r.error ?? ""}, password length ${state.p}, focus ${state.f}`,
  );
  check(target, "our own input never tripped the guard", trips.length === 0, trips.join(", "));
}

// ---- browsers: the mouse page -------------------------------------------------------------
async function pointer(target) {
  console.log(`\n== ${target} (mouse)`);
  state = null;
  trips = [];
  page = Date.now();
  url = `${base}pointer?run=${page}`;
  openBrowser(target);
  if (!(await waitState(() => true, 90000))) return check(target, "mouse page loaded", false, browserTail());
  const pid = await waitFront(target);
  await calibrate(pid);
  const css = (x, y) => point({ cx: x, cy: y });

  // Slider: grab the thumb at the left end and drag it past the right end.
  const r = state.at.r;
  let rep = await run(pid, [{ type: "drag", from: css(r.left + 8, r.cy), to: css(r.right + 20, r.cy) }]);
  let ok = await waitState((s) => s.r >= 90);
  check(target, "drag a slider to its end", rep.outcome === "completed" && ok, `value ${state.r}`);

  // A box moved by pointer events: the drag must arrive as a press, several moves and a release.
  const b = state.at.box;
  const before = state.boxLeft;
  rep = await run(pid, [{ type: "drag", from: css(b.cx, b.cy), to: css(b.cx + 200, b.cy) }]);
  ok = await waitState((s) => Math.abs(s.boxLeft - before - 200) <= 12);
  check(target, "drag a box 200 px (pointer events)", rep.outcome === "completed" && ok, `moved ${state.boxLeft - before} px in ${state.moves} moves`);
  // Browsers hand pages one pointermove per frame, and a drag takes about 50 ms: three or four
  // frames. Three moves or more means it travelled rather than jumped; whether a drag is good
  // enough for a real drop is the HTML5 drag-and-drop check below.
  check(target, "the drag travels (intermediate moves)", state.moves >= 3, `${state.moves} pointermove events`);

  // HTML5 drag and drop (a card dropped on a zone): the browser starts its own drag session and
  // needs dragover events on the way, which a drag too fast or too short to see may never give.
  const drops = state.drops;
  rep = await run(pid, [{ type: "drag", from: css(state.at.card.cx, state.at.card.cy), to: css(state.at.drop.cx, state.at.drop.cy) }]);
  ok = await waitState((s) => s.drops === drops + 1);
  check(target, "HTML5 drag and drop onto a zone", rep.outcome === "completed" && ok, `drops ${state.drops - drops}, dragover ${state.overs}`);

  // Text selection by dragging across a paragraph.
  const t = state.at.txt;
  rep = await run(pid, [{ type: "drag", from: css(t.left + 2, t.cy), to: css(t.right - 2, t.cy) }]);
  ok = await waitState((s) => s.sel.trim().length >= 30);
  check(target, "drag-select text", rep.outcome === "completed" && ok, JSON.stringify(state.sel));

  // Double click selects a word.
  rep = await run(pid, [{ type: "click", ...css(state.at.w.cx, state.at.w.cy), count: 2 }]);
  ok = await waitState((s) => s.sel.trim() === "skydive");
  check(target, "double click selects a word", rep.outcome === "completed" && ok, JSON.stringify(state.sel));

  // Right click opens the page's context menu handler (the page prevents the native menu).
  const ctx = state.ctx;
  rep = await run(pid, [{ type: "click", ...css(state.at.ctx.cx, state.at.ctx.cy), button: "right" }]);
  ok = await waitState((s) => s.ctx === ctx + 1);
  check(target, "right click", rep.outcome === "completed" && ok, `contextmenu ${state.ctx - ctx}`);

  const mid = state.mid;
  rep = await run(pid, [{ type: "click", ...css(state.at.ctx.cx, state.at.ctx.cy), button: "middle" }]);
  ok = await waitState((s) => s.mid === mid + 1);
  check(target, "middle click", rep.outcome === "completed" && ok, `middle presses ${state.mid - mid}`);

  // Hover: a plain move reaches the page as mouseenter.
  rep = await run(pid, [{ type: "move", ...css(state.at.hover.cx, state.at.hover.cy) }]);
  ok = await waitState((s) => s.hovered);
  check(target, "move hovers an element", rep.outcome === "completed" && ok);

  // Wheel, both axes, both directions.
  const v = state.at.v;
  rep = await run(pid, [{ type: "scroll", ...css(v.cx, v.cy), dy: 5 }]);
  ok = await waitState((s) => s.vy > 0);
  const vDown = await settled("vy");
  await run(pid, [{ type: "scroll", ...css(v.cx, v.cy), dy: -2 }]);
  const vUp = await waitState((s) => s.vy < vDown);
  await settled("vy");
  check(target, "wheel: vertical down, then up", ok && vUp, `scrollTop ${vDown} -> ${state.vy}`);

  const h = state.at.h;
  rep = await run(pid, [{ type: "scroll", ...css(h.cx, h.cy), dx: 5 }]);
  ok = await waitState((s) => s.hx > 0);
  const hRight = await settled("hx");
  await run(pid, [{ type: "scroll", ...css(h.cx, h.cy), dx: -2 }]);
  const hLeft = await waitState((s) => s.hx < hRight);
  await settled("hx");
  check(target, "wheel: horizontal right, then left", ok && hLeft, `scrollLeft ${hRight} -> ${state.hx}`);

  // A long scroll in one action (fast flicks through a list).
  rep = await run(pid, [{ type: "scroll", ...css(v.cx, v.cy), dy: 40 }]);
  ok = await waitState((s) => s.vy > vDown + 200);
  await settled("vy");
  check(target, "wheel: long scroll in one action", rep.outcome === "completed" && ok, `scrollTop ${state.vy} (${rep.outcome}${rep.reason ? " " + rep.reason : ""}${rep.error ? " " + rep.error : ""})`);

  check(target, "our own mouse input never tripped the guard", trips.length === 0, trips.join(", "));
}

// ---- editors: type, save, read the file back ----------------------------------------------
function openEditor(target, file) {
  if (target === "textedit") return execFileSync("open", ["-a", "TextEdit", file]);
  if (target === "vscode" && mac) return execFileSync("open", ["-na", "Visual Studio Code", "--args", "-n", file]);
  if (target === "vscode") return spawn("cmd", ["/c", "code", "-n", file], { detached: true, windowsHide: true }).unref();
  if (target === "notepad") {
    if (process.env.SKYDIVE_THROWAWAY_VM?.toLowerCase() !== hostname().toLowerCase())
      throw new Error(`Notepad shares one session with the person's own tabs: set SKYDIVE_THROWAWAY_VM=${hostname()} if this is a throwaway test machine`);
    // The Notepad that comes to the front must be one started here, to be closed at the end.
    if (!notepads.size && sh("powershell", ["-NoProfile", "-Command", "@(Get-Process notepad -ErrorAction SilentlyContinue).Count"]) !== "0")
      throw new Error("Notepad is already open: close it first");
    return spawn("notepad.exe", [file], { detached: true }).unref();
  }
  if (target === "gedit") return start("gedit", ["--standalone", file]);
  if (target === "texteditor") return start("gnome-text-editor", ["--standalone", file]);
  throw new Error(`unknown editor ${target}`);
}

/**
 * The editor in front, showing our file: an editor may open restored windows of its own, and what is
 * typed must not go into any other document.
 */
async function editorInFront(target, file) {
  const pid = await waitFront(target);
  if (target === "notepad") notepads.add(pid);
  const name = basename(file, ".txt");
  for (let i = 0; i < 25; i++) {
    if (target === "textedit") {
      const path = sh("osascript", ["-e", 'tell application "TextEdit" to get path of front document']);
      if (path && existsSync(path) && realpathSync(path) === realpathSync(file)) return pid;
    } else {
      // Front to back on Windows and Linux; macOS gives no order, so there any window will do.
      const titles = mod.backgroundWindows(pid).map((w) => w.title);
      if ((mac ? titles : titles.slice(0, 1)).some((t) => t.includes(name))) return pid;
    }
    await sleep(200);
  }
  throw new Error(`the window of ${target} in front does not show the test's file`);
}

async function editor(target) {
  console.log(`\n== ${target}`);
  const file = join(scratch, `skydive-${target}-${process.pid}.txt`);
  writeFileSync(file, "");
  openEditor(target, file);
  await sleep(1500);
  const pid = await editorInFront(target, file);
  await sleep(2500);
  check(target, "editor in front", true, `pid ${pid} (${processName(pid)})`);
  const text = `${TEXT}\nline2 中文第二行`;
  const r = await run(pid, [
    { type: "type", text: "draft" },
    { type: "key", key: "a", modifiers: primary },
    { type: "type", text },
    { type: "key", key: "s", modifiers: primary },
    { type: "wait", ms: 1500 },
  ]);
  const saved = readFileSync(file, "utf8").replace(/\r\n/g, "\n").replace(/\n$/, "");
  check(target, "type over a selection and save", r.outcome === "completed" && saved === text, `${r.outcome} ${r.error ?? r.reason ?? ""} file=${JSON.stringify(saved)}`);
}

// ---- background: one window of an app that stays behind --------------------------------
// A plain window put in front of the target on Windows and Linux, as the person's own app.
let cover = null;
process.on("exit", () => cover?.kill());
async function putCoverInFront() {
  cover?.kill();
  if (win) {
    // A new process may not take the foreground; the cover attaches to the foreground thread's
    // input for its SetForegroundWindow (what the borrow does too).
    const ps = join(scratch, "cover.ps1");
    writeFileSync(ps, FOREGROUND_PS + `
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$f = New-Object Windows.Forms.Form
$f.Text = 'skydive cover'
# Over most of the screen, not all of it: Chromium hides a page whose window is covered whole
# (its occlusion tracking), and a person's windows rarely cover another one whole.
$a = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
$f.StartPosition = 'Manual'
$f.Bounds = New-Object System.Drawing.Rectangle($a.X, $a.Y, [int]($a.Width * 0.7), $a.Height)
$f.Add_Shown({ Bring-Forward $f.Handle })
[void]$f.ShowDialog()
`);
    cover = spawn("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", ps], { stdio: "ignore" });
  } else {
    const py = "import gi; gi.require_version('Gtk', '3.0'); from gi.repository import Gtk; w = Gtk.Window(title='skydive cover'); w.connect('destroy', Gtk.main_quit); s = w.get_screen(); w.move(0, 0); w.resize(int(s.get_width() * 0.7), s.get_height() - 80); w.show_all(); w.present(); Gtk.main()";
    cover = spawn("python3", ["-c", py], { stdio: "ignore" });
  }
  for (let i = 0; i < 50; i++) {
    await sleep(200);
    if (frontPid() === cover.pid) return cover.pid;
  }
  throw new Error(`the cover window never came to the front (front: ${processName(frontPid())})`);
}

const FOREGROUND_PS = `
Add-Type -Name U -Namespace S -MemberDefinition @'
[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(System.IntPtr h, System.IntPtr p);
[DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
[DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool f);
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr h);
[DllImport("user32.dll")] public static extern bool BringWindowToTop(System.IntPtr h);
'@
function Bring-Forward([System.IntPtr]$h) {
  $fg = [S.U]::GetWindowThreadProcessId([S.U]::GetForegroundWindow(), [IntPtr]::Zero)
  $me = [S.U]::GetCurrentThreadId()
  [void][S.U]::AttachThreadInput($me, $fg, $true)
  [void][S.U]::SetForegroundWindow($h)
  [void][S.U]::BringWindowToTop($h)
  [void][S.U]::AttachThreadInput($me, $fg, $false)
}
`;

// Brings the target's window to the front from outside, as the person would.
function activateFromOutside(pid, windowId) {
  if (win) {
    const ps = join(scratch, "activate.ps1");
    writeFileSync(ps, FOREGROUND_PS + `\nBring-Forward ([System.IntPtr]${windowId})\n`);
    sh("powershell", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", ps]);
  } else sh("xdotool", ["windowactivate", String(windowId)]);
}

async function background(target) {
  console.log(`\n== bg-${target}`);
  if (["notepad", "texteditor"].includes(target)) return backgroundEditor(target);
  if (!mac && !["edge", "firefox", "chromium"].includes(target)) return check(`bg-${target}`, "ran", false, `no background target ${target} here`);
  state = null;
  trips = [];
  page = Date.now();
  url = `${base}background?run=${page}`;
  let before = frontPid();
  let pid;
  if (!mac) {
    openBrowser(target);
    if (!(await waitState(() => true, 90000))) return check(`bg-${target}`, "page loaded", false, browserTail());
    pid = await waitFront(target);
    // Read the window while it is still visible, as Pi Bot does before it works on a window:
    // Chromium builds its page's tree on the first query, and not at all while it is covered.
    const t0 = Date.now();
    let seen = false;
    for (let i = 0; i < 20 && !seen; i++) {
      seen = mod.backgroundWindows(pid).some((w) => w.title.includes("background matrix") && w.content);
      if (!seen) await sleep(250);
    }
    check(`bg-${target}`, "page tree read while the window is visible", seen, `${Date.now() - t0} ms`);
    before = await putCoverInFront();
  } else if (target === "safari") {
    // pgrep fails when Safari is not running; openSafari starts it then.
    let safari = 0;
    try {
      safari = Number(sh("pgrep", ["-x", "Safari"]).split("\n")[0]);
    } catch {}
    // With Safari in front its new window would be in front too: nothing would be in the background.
    if (safari && safari === before) return check(`bg-${target}`, "ran", false, "Safari is the app in front: put another app in front first");
    // A new window; "make new document" does not activate Safari.
    openSafari();
    pid = Number(sh("pgrep", ["-x", "Safari"]).split("\n")[0]);
  } else {
    openBrowser(target);
    pid = macChromium.pid;
  }
  if (!(await waitState(() => true, 30000))) return check(`bg-${target}`, "page loaded", false);
  // A browser that took the front on launch goes back behind the app that was there.
  if (mac && frontPid() !== before) {
    execFileSync("osascript", ["-e", `tell application "System Events" to set frontmost of (first process whose unix id is ${before}) to true`]);
    await sleep(1000);
  }
  let win;
  for (let i = 0; i < 40 && !win; i++) {
    win = mod.backgroundWindows(pid).find((w) => w.title.includes("background matrix") && w.content);
    if (!win) await sleep(250);
  }
  if (!win) return check(`bg-${target}`, "window found", false, JSON.stringify(mod.backgroundWindows(pid)));
  const name = `bg-${target}`;
  check(name, mac ? "window found on any Space" : "window found behind the cover", true, `window ${win.id}, front pid ${before}`);
  const o = win.content;
  // Page CSS pixels to screen: points on macOS, physical pixels on Windows, pixels on X11.
  const k = os === "win32" ? state.dpr ?? 1 : 1;
  const P = (p) => ({ x: Math.round(o.x + p.cx * k), y: Math.round(o.y + p.cy * k) });
  engine.setGrantedPids([pid]);
  engine.reset();
  const bg = async (actions) => {
    const t0 = Date.now();
    const report = JSON.parse(await engine.runBackgroundBatch(pid, win.id, JSON.stringify(actions)));
    return { ...report, ms: Date.now() - t0 };
  };
  const stays = () => frontPid() === before;
  const step = async (what, actions, pred, expect = "completed") => {
    const r = await bg(actions);
    const ok = r.outcome === expect && (expect !== "completed" || (await waitState(pred)));
    const { at: _, ...seen } = state;
    check(name, what, ok && stays(), `${r.outcome}${r.error ? " " + r.error : ""}, ${r.ms} ms${stays() ? "" : ", THE FRONT APP CHANGED"}${ok ? "" : ", page " + JSON.stringify(seen)}`);
  };
  const a = state.at;
  await step("click a button (press)", [{ type: "click", ...P(a.b) }], (s) => s.c === 1);
  if (!mac) {
    // A context menu takes the foreground on Windows, and AT-SPI has no way to open a page's
    // menu: refused, then borrowed.
    await step("a right click (menu) needs the foreground", [{ type: "click", ...P(a.ctx), button: "right" }], () => true, "failed");
    engine.reset();
    const r = JSON.parse(await engine.runBorrowedBatch(pid, win.id, JSON.stringify([{ type: "click", ...P(a.ctx), button: "right" }])));
    const got = await waitState((s) => s.ctx === 1);
    const b = r.borrow ?? {};
    check(name, "a borrowed right click opens the page's menu, and the front comes back", r.outcome === "completed" && got && b.restored && stays(),
      `${r.outcome}${r.error ? " " + r.error : ""}; forward ${b.activateMs} ms (${b.how}), step ${b.stepMs} ms, back ${b.restoreMs} ms${stays() ? "" : ", THE FRONT APP DID NOT COME BACK"}`);
  } else await step("right click (show menu)", [{ type: "click", ...P(a.ctx), button: "right" }], (s) => s.ctx === 1);
  if (os === "win32") {
    // A browser's UI Automation actions bring it to the front on Windows (see core
    // windows_background.rs): beyond a press, every step is refused before anything is sent.
    const refused = (what, actions) => step(`${what} needs the foreground`, actions, () => true, "failed");
    await refused("a slider drag", [{ type: "drag", from: P({ cx: a.r.left + 4, cy: a.r.cy }), to: P({ cx: a.r.left + (a.r.right - a.r.left) * 0.6, cy: a.r.cy }) }]);
    await refused("a scroll", [{ type: "scroll", ...P(a.v), dy: 5 }]);
    await refused("a text field click", [{ type: "click", ...P(a.t) }]);
    await refused("typing", [{ type: "type", text: TEXT }]);
    await refused("Backspace", [{ type: "key", key: "Backspace" }]);
    check(name, "nothing moved or was typed", state.r === 0 && state.vy === 0 && state.t === "" && state.f === "", `slider ${state.r}, scrollTop ${state.vy}, text "${state.t}", focus "${state.f}"`);
  } else await step("drag a slider to 60 %", [{ type: "drag", from: P({ cx: a.r.left + 4, cy: a.r.cy }), to: P({ cx: a.r.left + (a.r.right - a.r.left) * 0.6, cy: a.r.cy }) }], (s) => Math.abs(s.r - 60) <= 2);
  if (os === "win32") {
    // nothing more in the background
  } else if (target === "safari") {
    // Safari does not expose this list's scroll box (see core background.rs): the step must be
    // refused, with the list untouched, so the host can borrow the foreground for it.
    await step("an unexposed list's scroll is refused", [{ type: "scroll", ...P(a.v), dy: 5 }], () => true, "failed");
    check(name, "the list did not move", state.vy === 0, `scrollTop ${state.vy}`);
  } else {
    await step("scroll a list down 5 lines", [{ type: "scroll", ...P(a.v), dy: 5 }], (s) => s.vy >= 150 && s.vy <= 320);
    const down = await settled("vy");
    await step("scroll it up 2 lines", [{ type: "scroll", ...P(a.v), dy: -2 }], (s) => s.vy < down && s.vy >= down - 160);
  }
  if (os !== "win32") {
    await step("scroll a strip right 5 lines", [{ type: "scroll", ...P(a.h), dx: 5 }], (s) => s.hx >= 150 && s.hx <= 480);
    await step("click a text field (focus)", [{ type: "click", ...P(a.t) }], (s) => s.f === "t");
    if (target === "firefox" || (target === "chromium" && os === "linux")) {
      // A background Firefox page answers AT-SPI's text edits with success and keeps its text
      // (see core linux_background.rs), and Chromium on Linux exposes no editable text for a
      // page's field: refused, with nothing typed, for a borrow.
      await step("typing needs the foreground", [{ type: "type", text: TEXT }], () => true, "failed");
      check(name, "nothing was typed", state.t === "", `text "${state.t}"`);
    } else {
      await step("type (CJK, emoji), read back", [{ type: "type", text: TEXT }], (s) => s.t === TEXT && s.inputs >= 1);
      await step("Backspace removes the last letter", [{ type: "key", key: "Backspace" }], (s) => s.t === TEXT.slice(0, -1));
    }
  }
  await step("a shortcut needs the foreground", [{ type: "key", key: "a", modifiers: primary }], () => true, "failed");
  await step("a double click needs the foreground", [{ type: "click", ...P(a.t), count: 2 }], () => true, "failed");
  // The last resort: borrow the foreground for a shortcut, then give it and the pointer back.
  engine.reset();
  const borrowed = JSON.parse(await engine.runBorrowedBatch(pid, win.id, JSON.stringify([{ type: "click", ...P(a.t) }, { type: "key", key: "a", modifiers: primary }, { type: "type", text: "borrowed" }])));
  const got = await waitState((s) => s.t === "borrowed");
  const b = borrowed.borrow ?? {};
  check(name, "a borrowed click, shortcut and typing land, and the front comes back", borrowed.outcome === "completed" && got && b.restored && stays(),
    `${borrowed.outcome}${borrowed.error ? " " + borrowed.error : ""}; forward ${b.activateMs} ms${b.how ? ` (${b.how})` : ""}, step ${b.stepMs} ms, back ${b.restoreMs} ms${b.otherSpace ? ", another Space" : ""}${stays() ? "" : ", THE FRONT APP DID NOT COME BACK"}`);
  const typed = state.t;
  await step("a password field is refused", [{ type: "click", ...P(a.p) }, { type: "type", text: "secret" }], () => true, "failed");
  check(name, "nothing reached the password field", state.p === 0 && state.t === typed, `password length ${state.p}`);
  if (!mac) await takeover(name, pid, win.id, [{ type: "click", ...P(a.b) }], () => state.c);
  if (target === "safari") closeSafari();
  cover?.kill();
  cover = null;
}

// The background fuse: a batch waiting to act stops when the person brings the target to the
// front, and the action after the wait never happens.
async function takeover(name, pid, windowId, act, count) {
  engine.reset();
  const was = count();
  const pending = engine.runBackgroundBatch(pid, windowId, JSON.stringify([{ type: "wait", ms: 2500 }, ...act]));
  await sleep(600);
  const t0 = Date.now();
  activateFromOutside(pid, windowId);
  const r = JSON.parse(await pending);
  const ms = Date.now() - t0;
  await sleep(500);
  check(name, "the target coming to the front stops a background batch", r.outcome === "tripped" && r.reason === "user_input" && count() === was,
    `${r.outcome}${r.reason ? " " + r.reason : ""}${r.error ? " " + r.error : ""}, ${ms} ms after the switch, effect ${count() - was}`);
  engine.reset();
}

// Editors behind a cover: focus the text in the background, type, Backspace, then save with a
// borrowed Ctrl+S and read the file back.
async function backgroundEditor(target) {
  const name = `bg-${target}`;
  const file = join(scratch, `skydive-${name}-${process.pid}.txt`);
  writeFileSync(file, "");
  openEditor(target, file);
  await sleep(1500);
  const pid = await editorInFront(target, file);
  await sleep(2000);
  const before = await putCoverInFront();
  let w;
  for (let i = 0; i < 40 && !w; i++) {
    w = mod.backgroundWindows(pid).find((x) => x.frame && x.frame.width > 200);
    if (!w) await sleep(250);
  }
  if (!w) return check(name, "window found", false, JSON.stringify(mod.backgroundWindows(pid)));
  check(name, "window found behind the cover", true, `window ${w.id} "${w.title}", content ${JSON.stringify(w.content)}, front pid ${before}`);
  const area = w.content ?? w.frame;
  const mid = { x: Math.round(area.x + area.width / 2), y: Math.round(area.y + Math.min(area.height / 2, 200)) };
  engine.setGrantedPids([pid]);
  engine.reset();
  const stays = () => frontPid() === before;
  const step = async (what, actions, expect = "completed") => {
    const t0 = Date.now();
    const r = JSON.parse(await engine.runBackgroundBatch(pid, w.id, JSON.stringify(actions)));
    const ms = Date.now() - t0;
    check(name, what, r.outcome === expect && stays(), `${r.outcome}${r.error ? " " + r.error : ""}, ${ms} ms${stays() ? "" : ", THE FRONT APP CHANGED"}`);
    return r;
  };
  const text = "skydive 测试 😀 abcd";
  await step("click into the text (focus)", [{ type: "click", ...mid }]);
  await step("type (CJK, emoji)", [{ type: "type", text }]);
  await step("Backspace removes the last letter", [{ type: "key", key: "Backspace" }]);
  await step("a shortcut needs the foreground", [{ type: "key", key: "s", modifiers: primary }], "failed");
  engine.reset();
  const t0 = Date.now();
  const saved = JSON.parse(await engine.runBorrowedBatch(pid, w.id, JSON.stringify([{ type: "key", key: "s", modifiers: primary }, { type: "wait", ms: 1200 }])));
  const b = saved.borrow ?? {};
  await sleep(500);
  const content = readFileSync(file, "utf8").replace(/\r\n/g, "\n").replace(/\n$/, "");
  check(name, "a borrowed Ctrl+S saves what was typed, and the front comes back", saved.outcome === "completed" && content === text.slice(0, -1) && b.restored && stays(),
    `${saved.outcome}${saved.error ? " " + saved.error : ""}; file ${JSON.stringify(content)}; forward ${b.activateMs} ms (${b.how}), step ${b.stepMs} ms, back ${b.restoreMs} ms, ${Date.now() - t0} ms in all${stays() ? "" : ", THE FRONT APP DID NOT COME BACK"}`);
  // The typed "!" would only show once saved: here the reported outcome is the check.
  await takeover(name, pid, w.id, [{ type: "type", text: "!" }], () => 0);
  cover?.kill();
  cover = null;
}

// ---- run ----------------------------------------------------------------------------------
for (const t of targets) {
  try {
    if (t.startsWith("bg-")) await background(t.slice(3));
    else if (["safari", "edge", "firefox", "chromium"].includes(t)) {
      await browser(t);
      await pointer(t);
    }
    else await editor(t);
  } catch (e) {
    check(t, "ran", false, e.message);
  }
}
engine.stop();
server.close();
const failed = results.filter((r) => !r.ok);
console.log(`\n${results.length - failed.length}/${results.length} checks passed${failed.length ? "; failed: " + failed.map((f) => `${f.target}: ${f.what}`).join("; ") : ""}`);
console.log(`scratch files in ${scratch}`);
process.exit(failed.length ? 1 : 0);
