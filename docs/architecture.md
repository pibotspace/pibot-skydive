# Architecture

[English](architecture.md) · [中文](architecture.zh-CN.md)

PiBot Skydive is the real-time part of Pi Bot's computer use: it notices the person's input
within milliseconds, injects the Bot's own input at native speed, checks every event before it is
sent, acts on windows in the background, and streams only the windows the person granted.

## Where it sits

```
Pi Bot (Electron)
  ├── accessibility layer  ──▶ trees, element actions, menus
  └── skydive.node in a UtilityProcess
        ├── input_guard   listener, arbiter, fuse, injectors, safety probes, background batches
        ├── capture       per-platform streams, frame diff, latest frame
        └── protocol      JSON actions in, JSON reports out
```

- The host loads the module in an Electron UtilityProcess. The system then counts the module's
  permissions as the host app's, and a native crash cannot take the app down.
- Grants, approvals, audit and the UI stay in the host. The engine receives a snapshot of the
  granted processes and refuses everything else.
- Without the module, the host keeps working on its existing paths. Missing the module and
  missing the Input Monitoring permission lead to the same fallback.

The workspace has three crates. `skydive-core` is pure Rust and does not depend on napi; its
`engine::Engine` puts listener, fuses, grants and batches behind one handle. Two thin layers sit on
it: `skydive-napi`, the Node module, and `skydive-cli`, the `skydive` program, which speaks JSON
lines on stdin and stdout for hosts in other languages. Both offer the same calls.

## Design goals

- **Hand back at once.** Only events carrying the engine's tag are the Bot's; anything else is the
  person, and the running batch stops.
- **Check before sending.** Every event is checked in Rust against the grants, the window under
  the point and the focused field. A refused action sends nothing.
- **Batch and pace.** One decision becomes a list of small actions that run back to back without
  waiting for the model.
- **One stop for everything.** Physical input, voice barge-in and the host's stop button trip the
  same fuse.
- **Background first.** What accessibility can do happens in a background window without taking
  the front app or the pointer; what it can't borrows the foreground for one step.
- **Measured, not assumed.** Performance claims come from measurements on real machines.

## Handing control back

### Tagged events

Every event the engine injects carries a fixed tag, `0x534B_5944` ("SKYD"). The tag fits in
31 bits because Windows keeps only the low 32 bits of `dwExtraInfo` on mouse events.

- **macOS:** the tag goes into `kCGEventSourceUserData`. A listen-only `CGEventTap` runs on its
  own thread with its own `CFRunLoop`. If the system disables the tap (timeout or user input),
  the fuse trips with `guard_lost`.
- **Windows:** the tag goes into `dwExtraInfo` of each `SendInput` event. `WH_MOUSE_LL` and
  `WH_KEYBOARD_LL` run on a dedicated thread with a message loop. Windows silently removes a hook
  whose callback times out, so a watchdog compares the tagged events sent with those the hooks
  saw. If the hooks fall behind for 500 ms, the fuse trips with `guard_lost` and both hooks are
  reinstalled.
- **Linux (X11):** XTEST events have no tag field. Each XTEST event is registered before it is
  sent. A raw XInput2 event from the XTEST device counts as ours only if it claims a registration
  (which expires after 500 ms) or arrives within 100 ms of our last injection. Physical devices,
  and other programs' XTEST input while we are not injecting, count as the person. Known gap:
  another program's XTEST input during our own injection is taken as ours.

### The rule

Untagged input is the person, including input injected by other software (remote desktop,
on-screen keyboards, automation tools), since a person is usually behind it. The system's own
"injected" flags are recorded for diagnostics only.

Key presses, mouse buttons and wheel events trip the fuse immediately. Mouse movement trips it
after more than 4 logical points of accumulated movement within 300 ms, so a nudged desk does not
stop the Bot.

### The fuse

- Trip reasons: `user_input`, `voice`, `host_stop`, `guard_lost`.
- The runner checks the fuse before and after every action. An action interrupted by a trip
  counts as executed, because it may have partly happened; the host must not retry it as if it
  had not been delivered.
- Typing stops within a few milliseconds of a trip.
- After a trip, nothing is injected until the host calls `reset()`.
- No listener, no injection: the engine refuses to inject while it cannot see the person's input.

## Safety checks before every event

1. **The app under the point is granted.** The window under the target point is hit-tested
   (overlay processes are skipped) and its process compared with the granted snapshot.
   On macOS, a system window may span the whole display and still let clicks through, as
   Notification Center's does while a banner shows. If only such windows lie over a granted app,
   the engine asks the system which element is at the point. The point is free only if that
   element belongs to the granted app; the banner itself, or no answer within 250 ms, refuses it.
2. **The keyboard goes only to a granted front app,** read live on every check. On macOS,
   `NSWorkspace.frontmostApplication` is a cached value that Node processes never refresh, so the
   engine reads `GetFrontProcess` and cross-checks it with the app's `AXFrontmost`.
3. **No typing into password fields.**
   - macOS: `IsSecureEventInputEnabled()`, then the focused element's `AXSecureTextField`.
   - Windows: UI Automation `IsPassword` on the focused element.
   - Linux: AT-SPI, a focused element or one of its four nearest parents with role
     `PASSWORD_TEXT`; a password prompt window in front also counts.
   - Fail closed: if the engine cannot see the focus (no accessibility bus, an app that does not
     publish accessibility, an error or a timeout), it treats the field as a password field.
4. **The host's stop wins.** The stop signal and the fuse share one flag.
5. **Every refusal is reported** with the index and reason, for the host's audit log.

## Input that another program sends for the host

A host may also use a driver with an input connection of its own. Its events carry no tag of ours,
so they would count as the person's. Between `beginOwnInput(limitMs)` and `endOwnInput()`, and for
100 ms after it, the listener leaves out events that the system marks as made by a program (Windows:
the injected flag; Linux: the XTEST devices). Real devices count at every moment. Without the second
call the step ends after `limitMs`, at most 10 s. Limit: a person working through a remote desktop
tool is not noticed in that time either. On macOS the two calls do nothing yet.

## Background operation

`runBackgroundBatch(pid, windowId, actions)` runs a batch on one window of an app the person is
not using, without changing the front app or moving the pointer.

| | Mechanism | Notes |
|---|---|---|
| macOS | Accessibility on the window's own elements: press, show menu, increment / decrement, scroll to visible, focus, value writes | Synthetic mouse events never reach a background window. Shortcuts and menu commands need the foreground; apps that expose no elements (such as VS Code's editor) have no background path |
| Windows | UI Automation patterns (Invoke, Toggle, Select, Expand, RangeValue, Scroll, Value); `EM_REPLACESEL` for RichEdit editors | Chromium-based apps come to the front on UIA actions, so in them only presses run in the background; context menus always need the foreground |
| Linux | AT-SPI actions, Value, `Component.ScrollTo`, EditableText with read-back | Firefox web pages accept no accessibility text edits; the read-back detects it, and the text then goes as key events to that window alone. Firefox does not tell where the caret is there, so it only gets a moment to arrive; the first two characters then have to show up in their place one by one before the rest is sent |

- A step that can't be done in the background reports `needs foreground` before any input is
  sent. The host can then call `runBorrowedBatch`.
- `runBatchInWindow` (Windows) types on where another program has begun a text. It never brings the
  window forward, and stops when another window, not one it owns, comes to the front. After each
  character the app has to answer a question before the next one goes out; when it takes too
  long, the rest goes out without asking and the report says so in `note`. The host resets
  the fuse before the first character, not in between.
- `runBorrowedBatch` brings the window forward, runs the batch with the normal foreground checks,
  then gives the front app and the pointer back, unless the person took over during the step.
  If they take over, the engine stops asking for the foreground immediately. Borrowing is not
  supported under Wayland.
- On Windows a borrowed step presses only while the borrowed window is really in front, the pointer
  is over it (or over a menu of it) and nobody holds a mouse button; otherwise it fails and nothing
  was sent. After a press the app gets up to 1 s to work through its input, since a click still in
  the queue when the foreground goes back can be lost. If the app loses the front meanwhile or does
  not answer in time, the step fails as `not confirmed`, with the click counted as run: the host
  looks before it clicks again, since the first may have arrived. A step that is reported as done
  was sent to a window that stayed in front and worked through its input; it says nothing about
  what the app did with it. If another window comes under the pointer after the first press of a
  double click, the second is not sent.
- Before the engine asks Windows for the foreground it moves the pointer to where it already is.
  Windows gives the front only to the program that sent the last input, and a window that was
  refused once can lose its first click after a cold start. No move is made while a mouse button is
  held; the step then fails and nothing was sent.
- On macOS a sheet (a save panel, say) has a window id the app does not list. A borrowed step may
  name it when one of the app's listed windows leads to it; that window comes forward, and only its
  own sheets may lie over it. Keys always reach the topmost sheet: `borrow.sheet` names it when the
  step named something else. A sheet no listed window leads to is refused.
- A background batch has its own fuse: the person's input elsewhere does not stop it. It stops
  when the target window comes to the front or the person clicks into it.
- Password fields are refused in the background too, and every action rechecks the grant.

## Typing

- **macOS with an input method active** (Pinyin, Rime, Kotoeri…): an input method takes
  character key events into its composition, so the engine pastes instead. It saves the whole
  clipboard, puts the text on it marked transient (clipboard managers skip it), sends ⌘V, waits
  until the line stands before the caret, and restores the clipboard unless the person copied
  something meanwhile. If the line is not seen to arrive, the batch ends there with
  `not confirmed: …`: the text may or may not be in the field, so the host looks before it goes
  on. Editors that draw their text themselves can always answer that way. Where macOS would ask
  the person before the clipboard is read, nothing is pasted and the batch fails before the
  text. Newlines are still sent as Return.
- **Windows:** Chinese input methods reorder or swallow injected keys, so the engine turns the
  target window's IME off for the batch and back on afterwards. Characters are sent one
  `SendInput` call each, because modern Notepad drops or reorders faster input.
- **Linux:** characters missing from the keyboard layout are mapped onto spare keycodes in
  batches of up to 32, and the map is restored afterwards, once the app has answered a window
  manager's ping (it looks characters up when it reads a key, which a busy app does late). Only
  keycodes that are empty at that moment are used, and a keycode that someone else has set since is left alone. Borrowed keycodes
  are listed in a property on the root window, so that the next start empties those of a process
  that was killed while typing. Modifiers are always released, even on errors.

## Capture

| | Source | Filter |
|---|---|---|
| macOS | ScreenCaptureKit | `SCContentFilter` with the granted apps; overlay windows excluded by id. Other apps' pixels never reach the buffer |
| Windows | Windows.Graphics.Capture | One stream per granted window; covered windows still capture their own content |
| Linux (X11) | XComposite + XDamage | One stream per granted window, read only after damage |

- **Frame diff:** system dirty rects when available, otherwise a tile diff. The output is a
  `key` frame, a `delta` with changed regions (BGRA), or `paused` when the window is minimized,
  hidden or closed.
- **Snapshots:** `snapshot(timeoutMs)` returns a frame newer than the call. The system keeps
  delivering frames on a still screen, and those frames serve as a heartbeat.
- **Images:** `snapshotImage({ region, maxEdge, maxBytes })` waits like `snapshot`, then crops,
  scales down by area averaging and encodes a JPEG on a worker thread, so only the encoded bytes
  cross into JavaScript. Quality steps down (80, 65, 50, 40) and then the size (×0.75, not below
  320 px) until the image fits the byte budget. Pixels outside the granted windows come out grey.
  `coverage` is the share of the region a granted window showed, and `uniform` flags a single
  colour; together they tell the host when to capture another way, for example because the
  window is on another Space. On macOS the region is in global logical points and `displayAt`
  picks the display to capture; on Windows and Linux it is in window pixels.
- **New processes:** a process that wasn't visible when the stream started is reported in
  `missingPids`; the host calls `update()` once it has a window.
- **Frame rate:** Windows delivers a frame on every composition, so frames go through a one-slot
  buffer and are processed at most at the requested rate.

## Threads

The event tap, the Windows hooks and the capture callbacks run on threads the engine owns.
Events reach JavaScript through napi thread-safe functions. Blocking calls (`runBatch`,
`waitForTrip`) run on the libuv thread pool, so the host's event loop never blocks. The `skydive`
program runs them on threads of their own, so it can take a `trip` while a batch is running, and
writes from one more thread, so a host that reads slowly doesn't hold up the next request.

## Permissions

| Permission | Used for | Without it |
|---|---|---|
| Input Monitoring (macOS) | The listener | `start()` throws `permission denied: input monitoring`; the host uses its old takeover detection and doesn't inject through the engine |
| Accessibility (macOS 27: "System & App Protection Override") | Posting events, accessibility reads | `permissions().postEvents` is false; foreground injection is unavailable |
| Screen Recording (macOS) | Capture | Capture is unavailable |

`permissions()` only queries and never prompts. Windows needs no extra permission, but a
non-elevated process can neither hear nor inject into windows of elevated apps (UIPI), and the
engine refuses those targets.

## Actions and reports

A batch is a JSON array. Fields are snake_case and unknown fields are errors.

| `type` | Fields | Defaults |
|---|---|---|
| `move` | `x`, `y` | |
| `click` | `x`, `y`, `button`, `count` | `button: "left"`, `count: 1` (1–3) |
| `drag` | `from: {x, y}`, `to: {x, y}`, `button` | `button: "left"` |
| `scroll` | `x`, `y`, `dx`, `dy` | `0` |
| `key` | `key`, `modifiers: {shift, control, alt, meta}` | all false |
| `type` | `text` | |
| `wait` | `ms` | at most 60000 |

`button` is `left`, `right` or `middle`. Coordinates are global logical points on macOS and
physical virtual-desktop pixels on Windows.

Reports:

```json
{ "executed": 3, "total": 3, "outcome": "completed" }
{ "executed": 1, "total": 3, "outcome": "tripped", "reason": "user_input" }
{ "executed": 1, "total": 3, "outcome": "failed", "index": 1, "error": "..." }
```

## Measured performance

Module called from Node against one granted window. macOS on Apple Silicon (x64 under Rosetta);
Windows in an ARM64 VM (x64 emulated); Linux in an ARM64 VM on Xvfb.

| | macOS arm64 | macOS x64 | Windows arm64 | Windows x64 | Linux arm64 |
|---|---|---|---|---|---|
| Person's input to fuse trip | 0.25–1.3 ms | | 0.12–0.51 ms | | 1.5–8 ms |
| One click (one batch) | 17 ms | 17 ms | 15–17 ms | 10–16 ms | 17 ms |
| One move | 8 ms | 8 ms | 5–8 ms | 5–11 ms | 8 ms |
| Typing (Latin / Chinese) | ~1700 chars/s | ~1700 chars/s | ~200 chars/s | ~200 chars/s | ~105 / 97 chars/s |
| Trip during typing to stop | 2.4 ms | 5 ms | 3–7 ms | 2–4 ms | 5–8 ms |
| Capture at 10 fps while typing: fps, CPU | 8.2, 11% | 8.8, 6% | 8, 12% | 7, 21% | 8, 16% |
| Background step | 30–160 ms | | | | |
| Borrowed step | 0.3–0.5 s | | | | |

`node scripts/bench.mjs` reproduces the per-action numbers.

## Platform limits

- **Linux:** X11 only. Wayland allows no global listening or injection, and Pi Bot doesn't offer
  computer use there.
- **Windows:** coordinates are physical pixels; the engine's threads are Per-Monitor DPI Aware v2,
  and the host multiplies Electron's DIPs by the display's scale. Elevated windows are refused.
- **macOS:** posting events on macOS 27 needs "System & App Protection Override", which apps
  can't request through an API; the person adds the app by hand.
