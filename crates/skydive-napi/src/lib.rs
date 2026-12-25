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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub mod capture;
pub mod levels;

use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Task};
use napi_derive::napi;

use skydive_core::input_guard::{run_batch, Action, Fuse, FuseState, Policy, PolicyHandle};
use skydive_core::protocol::{parse_actions, parse_trip_reason, report_json, trip_reason_name};

/// The platform's listener, injector and probe behind one set of names.
#[cfg(target_os = "macos")]
mod plat {
    pub use skydive_core::input_guard::macos::{
        background_windows, borrow_foreground, BackgroundInjector, ClickWatch,
    };
    pub use skydive_core::input_guard::macos::{
        listen_permission_granted, post_permission_granted, request_listen_permission,
        request_post_permission, InputListener, MacInjector as Injector, MacSafetyProbe as Probe,
    };
    /// Whether the target app being in front is the person's doing (see
    /// [`ClickWatch::person_in_front`]).
    pub fn person_in_front(
        clicks: &ClickWatch,
        front_at_start: bool,
        running: std::time::Duration,
    ) -> bool {
        clicks.person_in_front(front_at_start, running)
    }
}
/// Input this recent means the person is using the app in front (as on macOS).
#[cfg(any(windows, target_os = "linux"))]
const PERSON_ACTIVE: Duration = Duration::from_secs(5);

/// Whether the target app being in front is the person's doing. An app in front since before the
/// batch counts only while the person is active: with nobody at the machine it stopped every
/// batch as a takeover. One that came forward during the batch counts, unless a press (Windows)
/// or focus (Linux) is handing back the foreground it was given.
#[cfg(any(windows, target_os = "linux"))]
fn person_in_front(clicks: &plat::ClickWatch, front_at_start: bool, _: Duration) -> bool {
    if front_at_start {
        return clicks
            .human_idle()
            .is_some_and(|idle| idle <= PERSON_ACTIVE);
    }
    !plat::returning_foreground()
}
#[cfg(target_os = "macos")]
use plat::person_in_front;
#[cfg(windows)]
mod plat {
    pub use skydive_core::input_guard::windows::{
        background_windows, borrow_foreground, listen_permission_granted, post_permission_granted,
        returning_foreground, BackgroundInjector, ClickWatch, InputListener,
        WinInjector as Injector, WinSafetyProbe as Probe,
    };
    /// Windows has no prompt for low-level hooks.
    pub fn request_listen_permission() -> bool {
        true
    }
    /// Windows has no prompt for SendInput.
    pub fn request_post_permission() -> bool {
        true
    }
}
#[cfg(target_os = "linux")]
mod plat {
    pub use skydive_core::input_guard::linux::{
        background_windows, borrow_foreground, listen_permission_granted, post_permission_granted,
        returning_foreground, BackgroundInjector, ClickWatch, InputListener,
        LinuxInjector as Injector, LinuxSafetyProbe as Probe,
    };
    /// X11 has no prompt for XInput2 or XTEST.
    pub fn request_listen_permission() -> bool {
        listen_permission_granted()
    }
    /// See `request_listen_permission`.
    pub fn request_post_permission() -> bool {
        post_permission_granted()
    }
}
#[cfg(skydive_guard)]
use plat::{
    listen_permission_granted, post_permission_granted, request_listen_permission,
    request_post_permission, InputListener,
};
#[cfg(skydive_guard)]
use skydive_core::input_guard::{Arbiter, GuardedInjector};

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
    #[cfg(skydive_guard)]
    {
        Permissions {
            input_monitoring: listen_permission_granted(),
            post_events: post_permission_granted(),
        }
    }
    #[cfg(not(skydive_guard))]
    {
        Permissions {
            input_monitoring: false,
            post_events: false,
        }
    }
}

/// Asks for Input Monitoring (shows the system prompt on systems that still
/// prompt) and returns the current state. Call only from an explicit user action.
#[napi]
pub fn request_input_monitoring() -> bool {
    #[cfg(skydive_guard)]
    {
        request_listen_permission()
    }
    #[cfg(not(skydive_guard))]
    {
        false
    }
}

/// Asks for permission to post synthetic events and returns the current state.
/// On macOS 27.3 no prompt appears: guide the user to "System & App Protection
/// Override" (it also grants Accessibility). Call only from an explicit user action.
#[napi]
pub fn request_post_events() -> bool {
    #[cfg(skydive_guard)]
    {
        request_post_permission()
    }
    #[cfg(not(skydive_guard))]
    {
        false
    }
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
pub struct SkydiveEngine {
    fuse: Fuse,
    /// The fuse of background batches (see the module doc).
    background_fuse: Fuse,
    policy: PolicyHandle,
    overlay_pids: Vec<i32>,
    busy: Arc<AtomicBool>,
    #[cfg(skydive_guard)]
    listener: Option<InputListener>,
}

#[napi]
impl SkydiveEngine {
    /// Creates an engine. `overlayPids` are processes whose windows are
    /// ignored by the window hit-test (e.g. the agent overlay). The policy
    /// starts empty (deny all) and the fuse starts armed.
    #[napi(constructor)]
    pub fn new(overlay_pids: Option<Vec<i32>>) -> Self {
        Self {
            fuse: Fuse::new(),
            background_fuse: Fuse::new(),
            policy: PolicyHandle::new(Policy::default()),
            overlay_pids: overlay_pids.unwrap_or_default(),
            busy: Arc::new(AtomicBool::new(false)),
            #[cfg(skydive_guard)]
            listener: None,
        }
    }

    /// Starts the physical-input listener. Throws when Input Monitoring is missing.
    #[napi]
    pub fn start(&mut self) -> napi::Result<()> {
        #[cfg(skydive_guard)]
        {
            if self.listener.is_none() {
                let listener =
                    InputListener::start(Arbiter::new(self.fuse.clone())).map_err(js_err)?;
                self.listener = Some(listener);
            }
            Ok(())
        }
        #[cfg(not(skydive_guard))]
        {
            Err(js_err(skydive_core::Error::Unsupported("input listener")))
        }
    }

    /// Stops the listener; the fuse trips (no injection without a guard). On macOS, apps whose
    /// accessibility tree was switched on for the agent have it switched off again.
    #[napi]
    pub fn stop(&mut self) {
        #[cfg(skydive_guard)]
        if let Some(listener) = self.listener.take() {
            listener.stop();
        }
        self.fuse
            .trip(skydive_core::input_guard::TripReason::HostStop);
        self.background_fuse
            .trip(skydive_core::input_guard::TripReason::HostStop);
        #[cfg(target_os = "macos")]
        skydive_core::input_guard::macos::release_trees();
    }

    /// Replaces the set of process IDs the agent may act on.
    #[napi]
    pub fn set_granted_pids(&self, pids: Vec<i32>) {
        self.policy.set(Policy::new(pids));
    }

    /// Runs a JSON action batch; resolves with the report JSON. Rejects if the
    /// JSON is invalid, the listener is not running, or a batch is in flight.
    #[napi]
    pub fn run_batch(&self, actions_json: String) -> napi::Result<AsyncTask<RunBatchTask>> {
        self.batch(actions_json, None, None)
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
        if !cfg!(windows) {
            return Err(js_err(skydive_core::Error::Unsupported(
                "typing in a window",
            )));
        }
        let pace = pace_ms.map(|ms| Duration::from_millis(u64::from(ms.min(50))));
        self.batch(actions_json, None, Some((window_id, pace)))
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
        if !cfg!(skydive_guard) {
            return Err(js_err(skydive_core::Error::Unsupported("borrowed batches")));
        }
        self.batch(actions_json, Some((pid, window_id)), None)
    }

    fn batch(
        &self,
        actions_json: String,
        borrow: Option<(i32, u32)>,
        only: Option<(u32, Option<Duration>)>,
    ) -> napi::Result<AsyncTask<RunBatchTask>> {
        let actions = parse_actions(&actions_json).map_err(js_err)?;
        if only.is_some() && !actions.iter().all(|a| matches!(a, Action::TypeText(_))) {
            return Err(js_err(skydive_core::Error::Protocol(
                "only text goes on in a window".into(),
            )));
        }
        #[cfg(skydive_guard)]
        if self.listener.is_none() {
            return Err(napi::Error::from_reason(
                "listener not running: call start() first",
            ));
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(napi::Error::from_reason("a batch is already running"));
        }
        Ok(AsyncTask::new(RunBatchTask {
            actions,
            borrow,
            only,
            fuse: self.fuse.clone(),
            policy: self.policy.clone(),
            overlay_pids: self.overlay_pids.clone(),
            busy: Arc::clone(&self.busy),
        }))
    }

    /// Tells the listener that another program, a driver with an input connection of its own, now
    /// sends input for the host: what programs send is not taken for the person's until
    /// `endOwnInput`, at the latest after `limitMs` (at most 10 s). A real mouse or keyboard
    /// always counts; a person's input over a remote desktop does not in that time. Does nothing
    /// while the listener is not running, and nothing yet on macOS.
    #[napi]
    pub fn begin_own_input(&self, limit_ms: u32) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(listener) = &self.listener {
            listener.own_input().begin(
                std::time::Instant::now(),
                Duration::from_millis(u64::from(limit_ms)),
            );
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = limit_ms;
    }

    /// Ends the step of `beginOwnInput`; its last events may still arrive for a moment.
    #[napi]
    pub fn end_own_input(&self) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(listener) = &self.listener {
            listener.own_input().end(std::time::Instant::now());
        }
    }

    /// Resolves with the trip reason as soon as the fuse trips, or `null`
    /// after `timeoutMs`.
    #[napi]
    pub fn wait_for_trip(&self, timeout_ms: u32) -> AsyncTask<WaitForTripTask> {
        AsyncTask::new(WaitForTripTask {
            fuse: self.fuse.clone(),
            timeout: Duration::from_millis(u64::from(timeout_ms)),
        })
    }

    /// Trips the fuse (`"voice"` or `"host_stop"`; `"user_input"` and `"guard_lost"` are also
    /// accepted). The engine itself trips with `"guard_lost"` when its input guard stopped
    /// seeing events (hook removed or tap disabled by the system).
    /// Returns whether this call caused the trip.
    #[napi]
    pub fn trip(&self, reason: String) -> napi::Result<bool> {
        let reason = parse_trip_reason(&reason).map_err(js_err)?;
        let background = self.background_fuse.trip(reason);
        Ok(self.fuse.trip(reason) || background)
    }

    /// Re-arms the fuse after the host decided to resume.
    #[napi]
    pub fn reset(&self) -> bool {
        let background = self.background_fuse.reset();
        self.fuse.reset() || background
    }

    /// Runs a JSON action batch on window `windowId` of app `pid` without bringing it forward;
    /// resolves with the report JSON. The pid must be granted.
    ///
    /// `meantJson` names the element the batch is for, as the host read it:
    /// `{"frame":{"x","y","width","height"},"text"?,"password"?,"replace"?}`, the frame as the
    /// actions count their points. A click or context menu and the first keys that would go to another element are
    /// refused before anything is touched. Linux also compares the text. With `replace` false, text
    /// never goes over what is selected in the field, which the app itself may have done.
    #[napi]
    pub fn run_background_batch(
        &self,
        pid: i32,
        window_id: u32,
        actions_json: String,
        meant_json: Option<String>,
    ) -> napi::Result<AsyncTask<RunBackgroundBatchTask>> {
        let actions = parse_actions(&actions_json).map_err(js_err)?;
        let meant = meant_json
            .map(|json| skydive_core::input_guard::Meant::from_json(&json))
            .transpose()
            .map_err(js_err)?;
        #[cfg(skydive_guard)]
        let clicks = match &self.listener {
            Some(listener) => listener.click_watch(),
            None => {
                return Err(napi::Error::from_reason(
                    "listener not running: call start() first",
                ))
            }
        };
        #[cfg(not(skydive_guard))]
        {
            let _ = (pid, window_id, actions, meant);
            return Err(js_err(skydive_core::Error::Unsupported(
                "background batches",
            )));
        }
        #[cfg(skydive_guard)]
        {
            if self
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(napi::Error::from_reason("a batch is already running"));
            }
            Ok(AsyncTask::new(RunBackgroundBatchTask {
                pid,
                window_id,
                actions,
                fuse: self.background_fuse.clone(),
                policy: self.policy.clone(),
                clicks,
                busy: Arc::clone(&self.busy),
                meant,
            }))
        }
    }

    /// `"armed"` or the trip reason.
    #[napi]
    pub fn state(&self) -> String {
        match self.fuse.state() {
            FuseState::Armed => "armed".to_string(),
            FuseState::Tripped(r) => trip_reason_name(r).to_string(),
        }
    }

    /// Listener counters.
    #[napi]
    pub fn stats(&self) -> Stats {
        #[cfg(skydive_guard)]
        if let Some(l) = &self.listener {
            return Stats {
                listening: true,
                events_seen: l.events_seen() as f64,
                self_injected_seen: l.self_injected_seen() as f64,
                reenable_count: l.reenable_count() as f64,
                human_idle_ms: l.human_idle().map(|d| d.as_secs_f64() * 1000.0),
            };
        }
        Stats {
            listening: false,
            events_seen: 0.0,
            self_injected_seen: 0.0,
            reenable_count: 0.0,
            human_idle_ms: None,
        }
    }
}

/// Background task behind `runBatch`.
pub struct RunBatchTask {
    actions: Vec<Action>,
    /// Pid and window to borrow the foreground for (`runBorrowedBatch`).
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    borrow: Option<(i32, u32)>,
    /// Window and pause between characters (`runBatchInWindow`).
    #[cfg_attr(not(windows), allow(dead_code))]
    only: Option<(u32, Option<Duration>)>,
    fuse: Fuse,
    policy: PolicyHandle,
    overlay_pids: Vec<i32>,
    busy: Arc<AtomicBool>,
}

impl Task for RunBatchTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> napi::Result<String> {
        #[cfg(skydive_guard)]
        let run = || {
            let probe = plat::Probe::new(self.overlay_pids.iter().copied());
            #[cfg(any(windows, target_os = "linux"))]
            let probe = match self.borrow {
                Some((_, window)) => probe.for_window(window),
                None => probe,
            };
            #[cfg(not(windows))]
            let keys = plat::Injector::new(self.fuse.clone());
            #[cfg(windows)]
            let keys = match self.only {
                None => plat::Injector::new(self.fuse.clone()),
                Some((window, pace)) => {
                    let mut pacing = skydive_core::input_guard::windows::Pacing::default();
                    if let Some(pace) = pace {
                        pacing.between_events = pace;
                    }
                    plat::Injector::with_pacing(self.fuse.clone(), pacing).typing_into(window)
                }
            };
            let mut injector = GuardedInjector::new(keys, probe, self.policy.clone());
            run_batch(&self.fuse, &mut injector, &self.actions)
        };
        #[cfg(skydive_guard)]
        if let Some((pid, window)) = self.borrow {
            use plat::borrow_foreground;
            // The pid must be granted before anything comes forward.
            if !self.policy.snapshot().allows(pid) {
                return Err(js_err(skydive_core::Error::PolicyDenied(format!(
                    "pid {pid} not granted"
                ))));
            }
            let (report, cost) = borrow_foreground(pid, window, &self.fuse, run).map_err(js_err)?;
            let json = report_json(&report);
            #[cfg(target_os = "macos")]
            let how = cost
                .sheet
                .map_or(String::new(), |id| format!(r#","sheet":{id}"#));
            #[cfg(not(target_os = "macos"))]
            let how = format!(r#","how":"{}""#, cost.how);
            let borrow = format!(
                r#"{{"borrow":{{"front":{},"otherSpace":{},"activateMs":{},"stepMs":{},"restoreMs":{},"restored":{}{}}},"#,
                cost.front.map_or("null".to_string(), |p| p.to_string()),
                cost.other_space,
                cost.activate_ms,
                cost.step_ms,
                cost.restore_ms,
                cost.restored,
                how
            );
            return Ok(json.replacen('{', &borrow, 1));
        }
        #[cfg(skydive_guard)]
        let report = run();
        #[cfg(not(skydive_guard))]
        let report = {
            let _ = (&self.policy, &self.overlay_pids);
            struct NoInjector;
            impl skydive_core::input_guard::Injector for NoInjector {
                fn inject(&mut self, _: &Action) -> skydive_core::Result<()> {
                    Err(skydive_core::Error::Unsupported("injection"))
                }
            }
            run_batch(&self.fuse, &mut NoInjector, &self.actions)
        };
        Ok(report_json(&report))
    }

    fn resolve(&mut self, _env: Env, output: String) -> napi::Result<String> {
        Ok(output)
    }

    fn finally(self, _env: Env) -> napi::Result<()> {
        self.busy.store(false, Ordering::Release);
        Ok(())
    }
}

/// Background task behind `runBackgroundBatch`.
pub struct RunBackgroundBatchTask {
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    pid: i32,
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    window_id: u32,
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    actions: Vec<Action>,
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    fuse: Fuse,
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    policy: PolicyHandle,
    #[cfg(skydive_guard)]
    clicks: plat::ClickWatch,
    busy: Arc<AtomicBool>,
    #[cfg_attr(not(skydive_guard), allow(dead_code))]
    meant: Option<skydive_core::input_guard::Meant>,
}

/// How often the background fuse looks at the front app and the person's last click.
#[cfg(skydive_guard)]
const BACKGROUND_WATCH: Duration = Duration::from_millis(25);

impl Task for RunBackgroundBatchTask {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> napi::Result<String> {
        #[cfg(skydive_guard)]
        {
            use plat::BackgroundInjector;
            use skydive_core::input_guard::{SafetyProbe, TripReason};
            // The background fuse: the person working elsewhere does not stop the batch; the
            // target app coming to the front, or their click into the target window, does.
            let done = Arc::new(AtomicBool::new(false));
            let watcher = {
                let (done, fuse, clicks) =
                    (Arc::clone(&done), self.fuse.clone(), self.clicks.clone());
                let (pid, window) = (self.pid, self.window_id);
                std::thread::spawn(move || {
                    let probe = plat::Probe::new(std::iter::empty());
                    let (seen, _) = clicks.last();
                    let started = std::time::Instant::now();
                    let front_at_start = probe.frontmost_pid() == Some(pid);
                    while !done.load(Ordering::Acquire) {
                        let (count, clicked) = clicks.last();
                        if (probe.frontmost_pid() == Some(pid)
                            && person_in_front(&clicks, front_at_start, started.elapsed()))
                            || (count != seen && clicked == window)
                        {
                            fuse.trip(TripReason::UserInput);
                            break;
                        }
                        std::thread::sleep(BACKGROUND_WATCH);
                    }
                })
            };
            let mut injector = BackgroundInjector::new(
                self.pid,
                self.window_id,
                self.fuse.clone(),
                self.policy.clone(),
            )
            .meaning(self.meant.take());
            let report = run_batch(&self.fuse, &mut injector, &self.actions);
            done.store(true, Ordering::Release);
            let _ = watcher.join();
            Ok(report_json(&report))
        }
        #[cfg(not(skydive_guard))]
        Err(js_err(skydive_core::Error::Unsupported(
            "background batches",
        )))
    }

    fn resolve(&mut self, _env: Env, output: String) -> napi::Result<String> {
        Ok(output)
    }

    fn finally(self, _env: Env) -> napi::Result<()> {
        self.busy.store(false, Ordering::Release);
        Ok(())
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

/// Every window of app `pid` that accessibility reaches (macOS: on any Space; empty where
/// there is no guard). Window ids are the ones `runBackgroundBatch` takes.
#[napi]
pub fn background_windows(pid: i32) -> Vec<BackgroundWindow> {
    #[cfg(skydive_guard)]
    {
        plat::background_windows(pid)
            .into_iter()
            .map(|w| BackgroundWindow {
                id: w.id,
                title: w.title,
                frame: w.frame.map(|f| ScanFrame {
                    x: f.x,
                    y: f.y,
                    width: f.width,
                    height: f.height,
                }),
                content: w.content.map(|f| ScanFrame {
                    x: f.x,
                    y: f.y,
                    width: f.width,
                    height: f.height,
                }),
            })
            .collect()
    }
    #[cfg(not(skydive_guard))]
    {
        let _ = pid;
        Vec::new()
    }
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

/// A window to scan, owned by the task: a title, an (x, y, width, height) frame and an id.
type WantedWindow = (Option<String>, Option<(f64, f64, f64, f64)>, Option<u32>);

pub struct SecureFramesTask {
    pid: i32,
    window: Option<WantedWindow>,
    max_nodes: u32,
    budget_ms: u32,
}

impl Task for SecureFramesTask {
    type Output = SecureScanJs;
    type JsValue = SecureScanJs;

    fn compute(&mut self) -> napi::Result<SecureScanJs> {
        #[cfg(target_os = "macos")]
        {
            use skydive_core::input_guard::macos::secure_scan::{secure_frames, Frame, WindowWant};
            let want = self.window.clone().map(|(title, bounds, id)| WindowWant {
                title,
                id,
                bounds: bounds.map(|(x, y, width, height)| Frame {
                    x,
                    y,
                    width,
                    height,
                }),
            });
            let scan = secure_frames(
                self.pid,
                want.as_ref(),
                self.max_nodes as usize,
                Duration::from_millis(u64::from(self.budget_ms)),
            );
            Ok(SecureScanJs {
                frames: scan
                    .frames
                    .into_iter()
                    .map(|f| ScanFrame {
                        x: f.x,
                        y: f.y,
                        width: f.width,
                        height: f.height,
                    })
                    .collect(),
                complete: scan.complete,
                timing: ScanTimingJs {
                    window_ms: scan.timing.window_ms,
                    attributes_ms: scan.timing.attributes_ms,
                    queue_ms: scan.timing.queue_ms,
                },
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (self.pid, &self.window, self.max_nodes, self.budget_ms);
            Err(napi::Error::from_reason("secureFrames is macOS only"))
        }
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
        window: window.map(|w| {
            (
                w.title,
                w.bounds.map(|b| (b.x, b.y, b.width, b.height)),
                w.id,
            )
        }),
        max_nodes,
        budget_ms,
    })
}
