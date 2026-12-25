//! napi-rs bindings for skydive-core, loaded in the Pi Bot Electron UtilityProcess.
//!
//! JS surface (coordinates: global logical points on macOS, physical virtual-desktop pixels on
//! Windows):
//! - `version()`, `permissions()`, `requestInputMonitoring()`, `requestPostEvents()`
//! - `new InputGuardEngine(overlayPids?)`
//!   - `start()` / `stop()`: physical-input listener (required before injecting)
//!   - `setGrantedPids(pids)`: safety policy snapshot from ComputerGrantService
//!   - `runBatch(actionsJson)`: Promise<string> with the report JSON (protocol module)
//!   - `runBackgroundBatch(pid, windowId, actionsJson)`: the same batch on one window of an
//!     app that stays in the background, through accessibility (core
//!     `input_guard::{macos,windows,linux}::background`: AX, UI Automation, AT-SPI); steps
//!     only the foreground can do fail with
//!     "needs foreground: ...". It has its own fuse: the person's input elsewhere does not stop
//!     it, the target app coming to the front or a click into the target window does;
//!     `trip()` and `reset()` act on both fuses.
//!   - `runBorrowedBatch(pid, windowId, actionsJson)`: the last resort for those steps: the
//!     window comes forward, the batch runs as `runBatch` does, then the app that was in front
//!     and the pointer position come back (core `borrow_foreground`; on Windows and Linux the
//!     report's `borrow` also says `how` the window came forward). Unsupported under Wayland.
//!     macOS: the id may be a sheet's (a save panel); `borrow.sheet` is there when another sheet
//!     than the one named lay on top and took the keys.
//!   - `beginOwnInput(limitMs)` / `endOwnInput()`: around input that another program sends for
//!     the host; it is not taken for the person's
//!   - `runBatchInWindow(windowId, actionsJson, paceMs?)`: Windows: text that goes on where
//!     another program has begun it; stops when another window comes to the front
//!   - `waitForTrip(timeoutMs)`: Promise<string | null> with the trip reason
//!   - `trip(reason)`, `reset()`, `state()`, `stats()`
//! - `backgroundWindows(pid)`: the app's windows (macOS: on any Space), for
//!   `runBackgroundBatch`. Window ids are CGWindowIDs, HWNDs or X11 client windows.
//!
//! Blocking work (`runBatch`, `waitForTrip`) runs on the libuv thread pool via
//! `AsyncTask`, so the UtilityProcess event loop never blocks.

use std::time::Duration;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub mod capture;
pub mod levels;

use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Task};
use napi_derive::napi;

use skydive_core::engine::{self, Batch, Engine, WantedWindow};
use skydive_core::input_guard::{Fuse, Rect};
use skydive_core::protocol::{parse_trip_reason, trip_reason_name};

fn js_err(e: skydive_core::Error) -> napi::Error {
    napi::Error::from_reason(e.to_string())
}

/// Returns the skydive-core version.
#[napi]
pub fn version() -> String {
    skydive_core::version().to_string()
}

/// System permissions required by the engine.
#[napi(object)]
pub struct Permissions {
    /// Input Monitoring: needed to detect the user taking over.
    pub input_monitoring: bool,
    /// Posting synthetic events ("System & App Protection Override" on macOS 27.3).
    pub post_events: bool,
}

/// Reports the current permission state without prompting.
#[napi]
pub fn permissions() -> Permissions {
    let now = engine::permissions();
    Permissions {
        input_monitoring: now.input_monitoring,
        post_events: now.post_events,
    }
}

/// See `engine::request_input_monitoring`. Call only from an explicit user action.
#[napi]
pub fn request_input_monitoring() -> bool {
    engine::request_input_monitoring()
}

/// See `engine::request_post_events`. Call only from an explicit user action.
#[napi]
pub fn request_post_events() -> bool {
    engine::request_post_events()
}

/// Listener counters.
#[napi(object)]
pub struct Stats {
    pub listening: bool,
    pub events_seen: f64,
    pub self_injected_seen: f64,
    pub reenable_count: f64,
    /// Milliseconds since the last human input past the jitter threshold;
    /// absent when the listener is off or has seen none since it started.
    pub human_idle_ms: Option<f64>,
}

/// Engine handle owned by the UtilityProcess.
/// Exported to JS under a neutral name: the host code that loads it is public.
#[napi(js_name = "InputGuardEngine")]
pub struct SkydiveEngine(Engine);

#[napi]
impl SkydiveEngine {
    /// Creates an engine. `overlayPids` are processes whose windows are
    /// ignored by the window hit-test (e.g. the agent overlay). The policy
    /// starts empty (deny all) and the fuse starts armed.
    #[napi(constructor)]
    pub fn new(overlay_pids: Option<Vec<i32>>) -> Self {
        Self(Engine::new(overlay_pids.unwrap_or_default()))
    }

    /// Starts the physical-input listener. Throws when Input Monitoring is missing.
    #[napi]
    pub fn start(&mut self) -> napi::Result<()> {
        self.0.start().map_err(js_err)
    }

    /// Stops the listener; the fuse trips (no injection without a guard). On macOS, apps whose
    /// accessibility tree was switched on for the agent have it switched off again.
    #[napi]
    pub fn stop(&mut self) {
        self.0.stop();
    }

    /// Replaces the set of process IDs the agent may act on.
    #[napi]
    pub fn set_granted_pids(&self, pids: Vec<i32>) {
        self.0.set_granted_pids(pids);
    }

    /// Runs a JSON action batch; resolves with the report JSON. Rejects if the
    /// JSON is invalid, the listener is not running, or a batch is in flight.
    #[napi]
    pub fn run_batch(&self, actions_json: String) -> napi::Result<AsyncTask<RunBatchTask>> {
        task(self.0.batch(&actions_json))
    }

    /// Windows: types on in window `windowId`, where the host has let another program begin a
    /// text. Every action has to be text. The window must be in front and is never brought there;
    /// typing stops before the next character when another window comes to the front; one that it
    /// owns is no other. `paceMs` is the pause after each character (at most 50); the usual one
    /// when absent.
    #[napi]
    pub fn run_batch_in_window(
        &self,
        window_id: u32,
        actions_json: String,
        pace_ms: Option<u32>,
    ) -> napi::Result<AsyncTask<RunBatchTask>> {
        let pace = pace_ms.map(|ms| Duration::from_millis(u64::from(ms)));
        task(self.0.batch_in_window(window_id, &actions_json, pace))
    }

    /// Runs a JSON action batch in the foreground on window `windowId` of app `pid`, then gives
    /// the foreground back: the app in front comes back and the pointer returns where
    /// it was, unless the person took over. The report gains `borrow` with the cost.
    #[napi]
    pub fn run_borrowed_batch(
        &self,
        pid: i32,
        window_id: u32,
        actions_json: String,
    ) -> napi::Result<AsyncTask<RunBatchTask>> {
        task(self.0.borrowed_batch(pid, window_id, &actions_json))
    }

    /// Tells the listener that another program, a driver with an input connection of its own, now
    /// sends input for the host: what programs send is not taken for the person's until
    /// `endOwnInput`, at the latest after `limitMs` (at most 10 s). A real mouse or keyboard
    /// always counts; a person's input over a remote desktop does not in that time. Does nothing
    /// while the listener is not running, and nothing yet on macOS.
    #[napi]
    pub fn begin_own_input(&self, limit_ms: u32) {
        self.0
            .begin_own_input(Duration::from_millis(u64::from(limit_ms)));
    }

    /// Ends the step of `beginOwnInput`; its last events may still arrive for a moment.
    #[napi]
    pub fn end_own_input(&self) {
        self.0.end_own_input();
    }

    /// Resolves with the trip reason as soon as the fuse trips, or `null`
    /// after `timeoutMs`.
    #[napi]
    pub fn wait_for_trip(&self, timeout_ms: u32) -> AsyncTask<WaitForTripTask> {
        AsyncTask::new(WaitForTripTask {
            fuse: self.0.fuse().clone(),
            timeout: Duration::from_millis(u64::from(timeout_ms)),
        })
    }

    /// Trips the fuse (`"voice"` or `"host_stop"`; `"user_input"` and `"guard_lost"` are also
    /// accepted). The engine itself trips with `"guard_lost"` when its input guard stopped
    /// seeing events (hook removed or tap disabled by the system).
    /// Returns whether this call caused the trip.
    #[napi]
    pub fn trip(&self, reason: String) -> napi::Result<bool> {
        Ok(self.0.trip(parse_trip_reason(&reason).map_err(js_err)?))
    }

    /// Re-arms the fuse after the host decided to resume.
    #[napi]
    pub fn reset(&self) -> bool {
        self.0.reset()
    }

    /// Runs a JSON action batch on window `windowId` of app `pid` without bringing it forward;
    /// resolves with the report JSON. The pid must be granted.
    ///
    /// `meantJson` names the element the batch is for, as the host read it:
    /// `{"frame":{"x","y","width","height"},"text"?,"password"?,"replace"?}`, the frame as the
    /// actions count their points. A click or context menu and the first keys that would go to
    /// another element are refused before anything is touched. Linux also compares the text. With
    /// `replace` false, text never goes over what is selected in the field, which the app itself
    /// may have done.
    #[napi]
    pub fn run_background_batch(
        &self,
        pid: i32,
        window_id: u32,
        actions_json: String,
        meant_json: Option<String>,
    ) -> napi::Result<AsyncTask<RunBatchTask>> {
        let meant = meant_json.as_deref();
        task(
            self.0
                .background_batch(pid, window_id, &actions_json, meant),
        )
    }

    /// `"armed"` or the trip reason.
    #[napi]
    pub fn state(&self) -> String {
        self.0.state().to_string()
    }

    /// Listener counters.
    #[napi]
    pub fn stats(&self) -> Stats {
        let now = self.0.stats();
        Stats {
            listening: now.listening,
            events_seen: now.events_seen as f64,
            self_injected_seen: now.self_injected_seen as f64,
            reenable_count: now.reenable_count as f64,
            human_idle_ms: now.human_idle.map(|d| d.as_secs_f64() * 1000.0),
        }
    }
}

fn task(batch: skydive_core::Result<Batch>) -> napi::Result<AsyncTask<RunBatchTask>> {
    Ok(AsyncTask::new(RunBatchTask(batch.map_err(js_err)?)))
}

/// Background task behind the batch calls; dropping it frees the engine for the next one.
pub struct RunBatchTask(Batch);

impl Task for RunBatchTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> napi::Result<String> {
        self.0.run().map_err(js_err)
    }

    fn resolve(&mut self, _env: Env, output: String) -> napi::Result<String> {
        Ok(output)
    }
}

/// One window of a background app (`backgroundWindows`); frames in global points.
#[napi(object)]
pub struct BackgroundWindow {
    pub id: u32,
    pub title: String,
    pub frame: Option<ScanFrame>,
    /// Where the window's web content starts on screen, when it shows a page.
    pub content: Option<ScanFrame>,
}

/// Every window of app `pid` that accessibility reaches (macOS: on any Space). Window ids are
/// the ones `runBackgroundBatch` takes.
#[napi]
pub fn background_windows(pid: i32) -> Vec<BackgroundWindow> {
    engine::background_windows(pid)
        .into_iter()
        .map(|w| BackgroundWindow {
            id: w.id,
            title: w.title,
            frame: w.frame.map(Into::into),
            content: w.content.map(Into::into),
        })
        .collect()
}

/// Background task behind `waitForTrip`.
pub struct WaitForTripTask {
    fuse: Fuse,
    timeout: Duration,
}

impl Task for WaitForTripTask {
    type Output = Option<String>;
    type JsValue = Option<String>;

    fn compute(&mut self) -> napi::Result<Option<String>> {
        Ok(self
            .fuse
            .wait_for_trip(self.timeout)
            .map(|r| trip_reason_name(r).to_string()))
    }

    fn resolve(&mut self, _env: Env, output: Option<String>) -> napi::Result<Option<String>> {
        Ok(output)
    }
}

/// A rectangle in global points, as `secureFrames` takes and returns it.
#[napi(object)]
pub struct ScanFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<Rect> for ScanFrame {
    fn from(rect: Rect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

/// Which window of the app `secureFrames` walks.
#[napi(object)]
pub struct ScanWindow {
    pub title: Option<String>,
    pub bounds: Option<ScanFrame>,
    /// The window server's id: the window is then found on any Space.
    pub id: Option<u32>,
}

/// Where a secure scan spent its time, in milliseconds.
#[napi(object)]
pub struct ScanTimingJs {
    pub window_ms: f64,
    pub attributes_ms: f64,
    pub queue_ms: f64,
}

/// Password-field frames of one window and whether the walk covered all of it.
#[napi(object)]
pub struct SecureScanJs {
    pub frames: Vec<ScanFrame>,
    pub complete: bool,
    pub timing: ScanTimingJs,
}

pub struct SecureFramesTask {
    pid: i32,
    window: Option<WantedWindow>,
    max_nodes: u32,
    budget: Duration,
}

impl Task for SecureFramesTask {
    type Output = SecureScanJs;
    type JsValue = SecureScanJs;

    fn compute(&mut self) -> napi::Result<SecureScanJs> {
        let found =
            engine::secure_frames(self.pid, self.window.as_ref(), self.max_nodes, self.budget)
                .map_err(js_err)?;
        Ok(SecureScanJs {
            frames: found.frames.into_iter().map(Into::into).collect(),
            complete: found.complete,
            timing: ScanTimingJs {
                window_ms: found.window_ms,
                attributes_ms: found.attributes_ms,
                queue_ms: found.queue_ms,
            },
        })
    }

    fn resolve(&mut self, _env: Env, output: SecureScanJs) -> napi::Result<SecureScanJs> {
        Ok(output)
    }
}

/// macOS: frames of the password fields in window `window` of app `pid` (all its windows when
/// omitted), from the accessibility tree, off the JS thread. `complete: false` means the walk did
/// not cover the whole window and is no evidence that a field is safe to type into.
#[napi]
pub fn secure_frames(
    pid: i32,
    window: Option<ScanWindow>,
    max_nodes: u32,
    budget_ms: u32,
) -> AsyncTask<SecureFramesTask> {
    AsyncTask::new(SecureFramesTask {
        pid,
        window: window.map(|w| WantedWindow {
            title: w.title,
            bounds: w.bounds.map(|b| Rect {
                x: b.x,
                y: b.y,
                width: b.width,
                height: b.height,
            }),
            id: w.id,
        }),
        max_nodes,
        budget: Duration::from_millis(u64::from(budget_ms)),
    })
}
