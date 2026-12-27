# PiBot Skydive

**An open-source computer-use engine for AI agents, written in Rust.** It lets an agent click, type,
scroll and see on a real desktop while the person keeps working. It hands control back the moment
the person touches the mouse or keyboard, injects tagged input at native speed with safety checks
before every event, works in background windows without taking the desktop, and streams only the
windows the person granted. Rust core for macOS, Windows and Linux (X11), usable from Rust, Node.js
and, as a small program that speaks JSON, any other language. Built for Pi Bot; nothing in it
depends on Pi Bot.

[English](README.md) · [中文](README.zh-CN.md)

![Pi Bot reads and answers mail in the Mail app, asks before sending, and stops on request](docs/assets/pi-bot-demo.gif)

*[Pi Bot](https://github.com/pibotspace/PiBot), a desktop app that uses this engine. Real recording
with invented mails; waiting and some approval steps are cut.*

- **Instant handback.** Only events carrying the engine's own tag count as the Bot's; anything
  else is the person, and the running batch stops. Measured from a real key press to the stop:
  0.25–0.33 ms on macOS.
- **Safe injection.** Before each event, in Rust: is the app granted, is it the app under the
  point, is a password field focused. A refusal sends nothing.
- **Background first.** Steps go through accessibility into a window behind the person's app, in
  30–160 ms, without moving their pointer or changing the front app: on macOS clicks, menus,
  sliders, scrolls and typing; on Windows and Linux what the app exposes (for example typing in
  Notepad and GNOME Text Editor, or presses, sliders and scrolls in Firefox). What can't be done that way borrows the foreground for the one step
  (about 0.3–0.5 s) and gives the app and pointer back.
- **Granted windows only.** Live capture with ScreenCaptureKit (macOS), Windows.Graphics.Capture
  (Windows) or XComposite (Linux), filtered to the granted apps, with frame diffing.

## Try it in a minute

Node.js on a Mac with Apple silicon. Other builds are on the
[releases page](https://github.com/pibotspace/pibot-skydive/releases). This only listens; it clicks
and types nothing.

```bash
curl -L -o skydive.node https://github.com/pibotspace/pibot-skydive/releases/latest/download/skydive-darwin-arm64.node
```

```js
// try.cjs
const { InputGuardEngine, permissions } = require("./skydive.node");

console.log(permissions());
const engine = new InputGuardEngine([]);
engine.start();
console.log("Listening. Move your mouse or press a key.");
engine.waitForTrip(20000).then((reason) => {
  console.log("Stopped by:", reason);
  engine.stop();
});
```

Run `node try.cjs` and touch the mouse: it prints `Stopped by: user_input`. macOS needs Input Monitoring
for your terminal (System Settings › Privacy & Security). To let an agent act, go on with
[Use it in your project](#use-it-in-your-project).

## Status (2026-12-21)

| | macOS 15+ | Windows 10 2004+ | Linux (X11) |
|---|---|---|---|
| Input guard: listen, tagged injection, fuse | ✓ CGEventTap + CGEvent | ✓ low-level hooks + SendInput | ✓ XInput2 + XTEST |
| Safety checks before each event | ✓ | ✓ | ✓ (AT-SPI) |
| Background operation and foreground borrowing | ✓ | ✓ UI Automation | ✓ AT-SPI |
| Live capture | ✓ ScreenCaptureKit | ✓ per window | ✓ per window |

Real-app checks (`scripts/app-matrix.mjs`): Safari, Chromium and TextEdit on macOS; Edge and
Notepad on Windows 11 (24/24); Firefox and GNOME Text Editor on Ubuntu (25/25), each with another
window covering the target. The same script ran against the `skydive` program on macOS, with Safari
in the background and TextEdit in front. Wayland is not supported.

Known limit on macOS: when Finder is in front without a window, borrowing the foreground cannot give
the front back to it. The report says so (`borrow.restored` is false).

## Use it in your project

| Your host is written in | Entry point |
|---|---|
| Rust | the `skydive-core` crate, no Node involved |
| JavaScript or TypeScript (Node.js, Electron) | the `skydive.node` module |
| Python, Go, Swift, C#, Java, anything else | the `skydive` program, one JSON message per line, no Node.js |

Only the Node.js module needs Node.js. Builds of it for macOS, Windows x64 and Linux x64 are
on the [releases page](https://github.com/pibotspace/pibot-skydive/releases). There are no packages
on crates.io or npm yet, and the API can still change before 1.0: pin a commit. Building from source
needs Rust 1.85 or newer.

### Rust

```toml
[dependencies]
skydive-core = { git = "https://github.com/pibotspace/pibot-skydive", rev = "<commit>" }
```

[`guarded_batch.rs`](crates/skydive-core/examples/guarded_batch.rs) is a complete program: grants,
listener, batches and their reports. Run it with
`cargo run -p skydive-core --example guarded_batch`. `engine::Engine` is all most hosts need; its
parts (fuse, injectors, safety probes) are in `input_guard`.

### Node.js and Electron

```bash
cargo build --release -p skydive-napi
cp target/release/libskydive_napi.dylib skydive.node    # macOS
cp target/release/libskydive_napi.so skydive.node       # Linux
copy target\release\skydive_napi.dll skydive.node       # Windows
```

Load `skydive.node` with `require`; the calls are listed under [JavaScript API](#javascript-api). In
Electron, load it in a UtilityProcess rather than in the main process.

### Any other language

```bash
cargo build --release -p skydive-cli    # target/release/skydive, on Windows skydive.exe
```

Start the program as a child process, write one request per line to its stdin and read one answer
per line from its stdout. Its arguments are the pids of your own overlay windows, if you have any.

```
→ {"id":1,"method":"start"}
← {"id":1,"result":null}
→ {"id":2,"method":"setGrantedPids","params":[[4242]]}
← {"id":2,"result":null}
→ {"id":3,"method":"runBatch","params":[[{"type":"click","x":100,"y":200}]]}
← {"id":3,"result":{"executed":1,"total":1,"outcome":"completed"}}
```

It has every call of the [JavaScript API](#javascript-api), with the same names, parameters and
answers. Three things differ, because a line of JSON can't hold them:

- Actions, reports and the element a background batch is meant for are JSON, not text.
- A capture has a number instead of an object. `startCapture(options, frames)` returns it as
  `session`, and it comes first in `captureInfo`, `updateCapture`, `snapshot`, `snapshotImage` and
  `stopCapture`. With `frames` true, every frame is a line of its own without an `id`:
  `{"event":"frame","session":1,"kind":"delta","width":…,"height":…,"regions":[…]}`.
- Pixels and pictures (`data`) are Base64.

Batches and other calls that wait run side by side, so `trip` stops a batch that is still running;
match answers by `id`. The program ends when stdin closes, so it doesn't outlive its host.
[`client.py`](examples/client.py) is a client in plain Python that ports easily:

```bash
python3 examples/client.py target/release/skydive
```

### What the host has to do

- **Grant apps.** The engine starts with no grants and refuses everything. Pass only the processes
  the person allowed. The engine asks nobody: approvals are the host's job.
- **Stop when told.** After `tripped`, don't call `reset()` on your own to carry on: the person has
  taken over. Re-arm when they hand control back.
- **Read the report.** `completed` means the events were delivered, not that the app did what you
  wanted. Look at the window before you tell the person it is done.
- **Name your overlays.** Pass the pids of your own cursor or highlight windows, or they count as
  windows covering the target.
- **Keep it in its own process,** so that a native crash can't take your app down.
- **Mind the macOS permissions.** Input Monitoring, Accessibility and Screen Recording normally
  belong to the app that starts the process: your app when it is packaged, the terminal while you
  develop. See [Permissions](docs/architecture.md#permissions).
- **Use the right coordinates.** Global logical points on macOS, physical virtual-desktop pixels on
  Windows and X11.

## JavaScript API

```js
const { InputGuardEngine, backgroundWindows, permissions } = require("./skydive.node");

permissions();                          // { inputMonitoring, postEvents }; queries, never prompts
const engine = new InputGuardEngine(overlayPids); // windows of these pids are ignored in hit tests
engine.start();                         // starts listening; throws without Input Monitoring
engine.setGrantedPids([pid]);           // everything else is refused

// Foreground batch: tagged events, checked one by one.
await engine.runBatch(JSON.stringify([
  { type: "click", x: 100, y: 200 },
  { type: "type", text: "hello" },
  { type: "key", key: "Enter" },
]));                                    // JSON: { executed, total, outcome: "completed" | "tripped" | "failed", ... }

// Background batch into one window: nothing reaches the front app or the pointer.
const [win] = backgroundWindows(pid);   // [{ id, title, frame, content }]
await engine.runBackgroundBatch(pid, win.id, actionsJson);

// Last resort: bring the window forward for this batch, then give the front and pointer back.
await engine.runBorrowedBatch(pid, win.id, actionsJson);

await engine.waitForTrip(30000);        // "user_input" | "voice" | "host_stop", or null on timeout
// Around input that another program, such as a driver, sends for you (Windows, Linux): it is not
// taken for the person's. A real mouse or keyboard still counts.
engine.beginOwnInput(5000);             // over after 5 s even without the next call
engine.endOwnInput();

engine.trip("voice");                   // voice barge-in uses the same fuse
engine.reset();                         // the host re-arms after a stop
engine.stop();
```

Capture:

```js
const { CaptureSession, screenCapturePermission } = require("./skydive.node");

const session = CaptureSession.start({ pids: [pid], fps: 10 }, (frame) => {
  // frame.kind: "key" | "delta" | "paused"; frame.regions: [{ x, y, width, height, data }] (BGRA)
});
await session.snapshot(500);            // a frame newer than this call
// The same, cropped to a region (global points), scaled down and JPEG-encoded off the JS thread:
const img = await session.snapshotImage({ region: windowFrame, maxEdge: 1568, maxBytes: 800 * 1024 });
// img: { width, height, mimeType: "image/jpeg", data: Buffer, region, coverage, uniform, quality }
session.update([pid, otherPid]);        // new grants without restarting
session.stop();

const display = displayAt(x, y);        // the display under a point, for start({ displayId })
```

Other calls of the module:

```js
await setSoundOutput({ volume: 40 });   // { before, after }, each { name, volume, muted }
await soundOutput();                    // the default output as it is now
// macOS: the password fields of a window, so that a host can keep them out of what it stores
await secureFrames(pid, { id: win.id }, 5000, 200);     // at most 5000 nodes and 200 ms
```

On Windows and Linux, `WindowCapture` streams one granted window the same way; there
`snapshotImage({ region })` takes window pixels.

JPEG encoding uses [`jpeg-encoder`](https://crates.io/crates/jpeg-encoder), which is based in part
on the work of the Independent JPEG Group.

Actions, reports and permission fallbacks: [docs/architecture.md](docs/architecture.md).

## An example host: Pi Bot

Pi Bot loads the module (`native/input-guard.node` in the app bundle; `PIBOT_INPUT_GUARD_MODULE`
in development builds) in an Electron UtilityProcess, so permissions stay with Pi Bot.app and a
native crash can't take the app down. Accessibility trees and element actions stay with
Pi Bot's accessibility driver; this engine adds what has to be real-time. Without the module, Pi Bot keeps
working on its existing paths.

```
Pi Bot (Electron main / brain)
  ├── accessibility driver ──▶ accessibility trees, element actions, menus
  └── skydive (UtilityProcess + napi-rs)
        ├── input_guard    ──▶ input listening, tagged injection, fuse, background batches
        └── capture        ──▶ live per-window streams, frame diffs
```

## Build and check

```bash
bash scripts/check.sh            # fmt, zero-warning build, clippy, tests, Node smoke test
bash scripts/check-windows.sh    # cross-builds with cargo-xwin, runs in a Parallels Windows VM
bash scripts/check-linux.sh      # cross-builds with cargo-zigbuild, runs in a Parallels Linux VM
node scripts/app-matrix.mjs <path/to/skydive.node> safari chromium textedit   # real apps (macOS)
bash scripts/check-apps-vm.sh windows|linux                                 # real apps in a VM
node bench/suite/run.mjs --dry-run                                          # desktop task suite, no GUI
```

The VM checks and `app-matrix.mjs` take over the desktop they run on: keep hands off, and use a
throwaway VM. `check-linux.sh`, `check-apps-vm.sh` and the Notepad targets refuse to run unless
`SKYDIVE_THROWAWAY_VM` is set to that machine's host name.

The macOS end-to-end tests need Input Monitoring for the terminal, and on macOS 27.3 also
"System & App Protection Override" to post events.

## Layout

```
crates/skydive-core/   Rust core: input_guard (fuse, arbiter, injectors, background, safety
                       probes), capture (streams, diffs, latest frame), levels (volume),
                       protocol, and engine, which puts them behind one handle
crates/skydive-napi/   Node-API binding (skydive.node)
crates/skydive-cli/    The skydive program: JSON lines, for hosts in other languages
examples/              Python client
scripts/               checks, real-app matrix, VM helpers, demo
bench/suite/           desktop task suite for computer-use agents
docs/                  architecture and task suite (English and Chinese)
```

## Docs

- [Architecture](docs/architecture.md) · [架构](docs/architecture.zh-CN.md)
- [Desktop task suite](docs/benchmark.md) · [桌面任务集](docs/benchmark.zh-CN.md)

## License

[Apache License 2.0](LICENSE). Each build on the releases page comes with the notices of the
third-party code in it.
