//! One engine for a host: listener, fuses, grants and batches behind a single handle. The Node
//! module and the `skydive` program are thin layers over it; a Rust host can use it directly or
//! put the parts of [`crate::input_guard`] together itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::input_guard::{
    run_batch, Action, Arbiter, Fuse, FuseState, GuardedInjector, Meant, Policy, PolicyHandle,
    Rect, SafetyProbe, TripReason,
};
use crate::protocol::{parse_actions, report_json, trip_reason_name};
use crate::{Error, Result};

#[cfg(target_os = "linux")]
use crate::input_guard::linux::{self as plat, LinuxInjector as Inject, LinuxSafetyProbe as Probe};
#[cfg(target_os = "macos")]
use crate::input_guard::macos::{self as plat, MacInjector as Inject, MacSafetyProbe as Probe};
#[cfg(windows)]
use crate::input_guard::windows::{self as plat, WinInjector as Inject, WinSafetyProbe as Probe};
use plat::{BackgroundInjector, ClickWatch, InputListener};

/// Longest pause after each character that [`Engine::batch_in_window`] takes.
#[cfg(windows)]
const PACE_MAX: Duration = Duration::from_millis(50);

/// How often the background fuse looks at the front app and the person's last click.
const BACKGROUND_WATCH: Duration = Duration::from_millis(25);

/// Input this recent means the person is using the app in front (as on macOS).
#[cfg(not(target_os = "macos"))]
const PERSON_ACTIVE: Duration = Duration::from_secs(5);

/// System permissions required by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// Input Monitoring: needed to detect the user taking over.
    pub input_monitoring: bool,
    /// Posting synthetic events ("System & App Protection Override" on macOS 27.3).
    pub post_events: bool,
}

/// Reports the current permission state without prompting.
pub fn permissions() -> Permissions {
    Permissions {
        input_monitoring: plat::listen_permission_granted(),
        post_events: plat::post_permission_granted(),
    }
}

/// Asks for Input Monitoring (shows the system prompt on systems that still prompt) and returns
/// the current state. Call only from an explicit user action. Windows and X11 have no prompt.
pub fn request_input_monitoring() -> bool {
    #[cfg(target_os = "macos")]
    return plat::request_listen_permission();
    #[cfg(not(target_os = "macos"))]
    plat::listen_permission_granted()
}

/// Asks for permission to post synthetic events and returns the current state. On macOS 27.3 no
/// prompt appears: guide the user to "System & App Protection Override" (it also grants
/// Accessibility). Call only from an explicit user action. Windows and X11 have no prompt.
pub fn request_post_events() -> bool {
    #[cfg(target_os = "macos")]
    return plat::request_post_permission();
    #[cfg(not(target_os = "macos"))]
    plat::post_permission_granted()
}

/// One window of an app, as [`Engine::background_batch`] takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// CGWindowID, HWND or X11 client window.
    pub id: u32,
    pub title: String,
    /// On screen: global points on macOS, physical pixels elsewhere.
    pub frame: Option<Rect>,
    /// Where the window's web content starts on screen, when it shows a page.
    pub content: Option<Rect>,
}

/// Every window of app `pid` that accessibility reaches (macOS: on any Space).
pub fn background_windows(pid: i32) -> Vec<Window> {
    // A macro, because macOS has a frame type of its own.
    macro_rules! rect {
        ($frame:expr) => {
            $frame.map(|f| Rect {
                x: f.x,
                y: f.y,
                width: f.width,
                height: f.height,
            })
        };
    }
    plat::background_windows(pid)
        .into_iter()
        .map(|w| Window {
            id: w.id,
            title: w.title,
            frame: rect!(w.frame),
            content: rect!(w.content),
        })
        .collect()
}

/// The password fields of one window, as [`secure_frames`] found them.
#[derive(Debug, Clone, PartialEq)]
pub struct SecureFields {
    pub frames: Vec<Rect>,
    /// `false`: the walk did not cover the whole window, so this is no evidence that a field is
    /// safe to type into.
    pub complete: bool,
    /// Where the time went, in milliseconds: finding the window, reading, walking.
    pub window_ms: f64,
    pub attributes_ms: f64,
    pub queue_ms: f64,
}

/// Which window [`secure_frames`] walks.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WantedWindow {
    pub title: Option<String>,
    pub bounds: Option<Rect>,
    /// The window server's id: the window is then found on any Space.
    pub id: Option<u32>,
}

/// macOS: frames of the password fields in window `window` of app `pid` (all its windows when
/// `None`), from the accessibility tree. It visits at most `max_nodes` nodes and takes at most
/// `budget`.
#[cfg(target_os = "macos")]
pub fn secure_frames(
    pid: i32,
    window: Option<&WantedWindow>,
    max_nodes: u32,
    budget: Duration,
) -> Result<SecureFields> {
    use plat::secure_scan::{secure_frames, Frame, WindowWant};
    let want = window.map(|w| WindowWant {
        title: w.title.clone(),
        id: w.id,
        bounds: w.bounds.map(|b| Frame {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }),
    });
    let scan = secure_frames(pid, want.as_ref(), max_nodes as usize, budget);
    Ok(SecureFields {
        frames: scan
            .frames
            .into_iter()
            .map(|f| Rect {
                x: f.x,
                y: f.y,
                width: f.width,
                height: f.height,
            })
            .collect(),
        complete: scan.complete,
        window_ms: scan.timing.window_ms,
        attributes_ms: scan.timing.attributes_ms,
        queue_ms: scan.timing.queue_ms,
    })
}

/// macOS only.
#[cfg(not(target_os = "macos"))]
pub fn secure_frames(
    _: i32,
    _: Option<&WantedWindow>,
    _: u32,
    _: Duration,
) -> Result<SecureFields> {
    Err(Error::NotReady("secureFrames is macOS only"))
}

/// Listener counters.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub listening: bool,
    pub events_seen: u64,
    pub self_injected_seen: u64,
    pub reenable_count: u64,
    /// Since the last human input past the jitter threshold; `None` when the listener is off or
    /// has seen none since it started.
    pub human_idle: Option<Duration>,
}

/// The engine as a host holds it.
pub struct Engine {
    fuse: Fuse,
    /// Background batches have a fuse of their own: the person's input elsewhere does not stop
    /// them, the target app coming to the front or a click into the target window does.
    background_fuse: Fuse,
    policy: PolicyHandle,
    overlay_pids: Vec<i32>,
    busy: Arc<AtomicBool>,
    listener: Option<InputListener>,
}

impl Engine {
    /// `overlay_pids` are processes whose windows the hit test ignores (the agent's own
    /// overlay). The policy starts empty (deny all) and the fuse armed.
    pub fn new(overlay_pids: Vec<i32>) -> Self {
        Self {
            fuse: Fuse::new(),
            background_fuse: Fuse::new(),
            policy: PolicyHandle::new(Policy::default()),
            overlay_pids,
            busy: Arc::new(AtomicBool::new(false)),
            listener: None,
        }
    }

    /// Starts the physical-input listener. Fails when Input Monitoring is missing.
    pub fn start(&mut self) -> Result<()> {
        if self.listener.is_none() {
            self.listener = Some(InputListener::start(Arbiter::new(self.fuse.clone()))?);
        }
        Ok(())
    }

    /// Stops the listener; both fuses trip (no injection without a guard). On macOS, apps whose
    /// accessibility tree was switched on for the agent have it switched off again.
    pub fn stop(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.stop();
        }
        self.fuse.trip(TripReason::HostStop);
        self.background_fuse.trip(TripReason::HostStop);
        #[cfg(target_os = "macos")]
        plat::release_trees();
    }

    /// Replaces the set of process ids the agent may act on.
    pub fn set_granted_pids(&self, pids: impl IntoIterator<Item = i32>) {
        self.policy.set(Policy::new(pids));
    }

    /// A batch for the app in front. Fails when the JSON is invalid, the listener is not running
    /// or a batch is in flight; the batch itself runs in [`Batch::run`], on any thread.
    pub fn batch(&self, actions_json: &str) -> Result<Batch> {
        self.claim(parse_actions(actions_json)?, |_| Target::Front)
    }

    /// Windows: types on in window `window`, where the host has let another program begin a text.
    /// Every action has to be text. The window must be in front and is never brought there; typing
    /// stops before the next character when another window comes to the front; one that it owns is
    /// no other. `pace` is the pause after each character (at most 50 ms); the usual one when
    /// absent.
    pub fn batch_in_window(
        &self,
        window: u32,
        actions_json: &str,
        pace: Option<Duration>,
    ) -> Result<Batch> {
        if !cfg!(windows) {
            return Err(Error::Unsupported("typing in a window"));
        }
        let actions = parse_actions(actions_json)?;
        if !actions.iter().all(|a| matches!(a, Action::TypeText(_))) {
            return Err(Error::Protocol("only text goes on in a window".into()));
        }
        self.claim(actions, |_| Target::Typing { window, pace })
    }

    /// The same batch on window `window` of app `pid`, brought forward for it and given back
    /// afterwards. The report gains `borrow` with the cost.
    pub fn borrowed_batch(&self, pid: i32, window: u32, actions_json: &str) -> Result<Batch> {
        self.claim(parse_actions(actions_json)?, |_| Target::Borrowed {
            pid,
            window,
        })
    }

    /// The same batch on window `window` of app `pid`, which stays where it is.
    ///
    /// `meant_json` names the element the batch is for, as the host read it:
    /// `{"frame":{"x","y","width","height"},"text"?,"password"?,"replace"?}`, the frame as the
    /// actions count their points. A click or context menu and the first keys that would go to
    /// another element are refused before anything is touched. Linux also compares the text. With
    /// `replace` false, text never goes over what is selected in the field, which the app itself
    /// may have done.
    pub fn background_batch(
        &self,
        pid: i32,
        window: u32,
        actions_json: &str,
        meant_json: Option<&str>,
    ) -> Result<Batch> {
        let actions = parse_actions(actions_json)?;
        let meant = meant_json.map(Meant::from_json).transpose()?;
        self.claim(actions, |listener| Target::Background {
            pid,
            window,
            clicks: listener.click_watch(),
            meant,
        })
    }

    /// Tells the listener that another program, a driver with an input connection of its own, now
    /// sends input for the host: what programs send is not taken for the person's until
    /// [`Engine::end_own_input`], at the latest after `limit` (at most 10 s). A real mouse or
    /// keyboard always counts; a person's input over a remote desktop does not in that time. Does
    /// nothing while the listener is not running, and nothing yet on macOS.
    pub fn begin_own_input(&self, limit: Duration) {
        #[cfg(not(target_os = "macos"))]
        if let Some(listener) = &self.listener {
            listener.own_input().begin(Instant::now(), limit);
        }
        #[cfg(target_os = "macos")]
        let _ = limit;
    }

    /// Ends the step of [`Engine::begin_own_input`]; its last events may still arrive for a
    /// moment.
    pub fn end_own_input(&self) {
        #[cfg(not(target_os = "macos"))]
        if let Some(listener) = &self.listener {
            listener.own_input().end(Instant::now());
        }
    }

    fn claim(
        &self,
        actions: Vec<Action>,
        target: impl FnOnce(&InputListener) -> Target,
    ) -> Result<Batch> {
        let listener = self
            .listener
            .as_ref()
            .ok_or(Error::NotReady("listener not running: call start() first"))?;
        let target = target(listener);
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(Error::NotReady("a batch is already running"));
        }
        let fuse = match target {
            Target::Background { .. } => &self.background_fuse,
            _ => &self.fuse,
        };
        Ok(Batch {
            actions,
            target,
            fuse: fuse.clone(),
            policy: self.policy.clone(),
            overlay_pids: self.overlay_pids.clone(),
            busy: Arc::clone(&self.busy),
        })
    }

    /// The fuse of batches in front, for waiting on it from another thread.
    pub fn fuse(&self) -> &Fuse {
        &self.fuse
    }

    /// Trips both fuses; whether this call caused a trip.
    pub fn trip(&self, reason: TripReason) -> bool {
        let background = self.background_fuse.trip(reason);
        self.fuse.trip(reason) || background
    }

    /// Re-arms both fuses after the host decided to resume.
    pub fn reset(&self) -> bool {
        let background = self.background_fuse.reset();
        self.fuse.reset() || background
    }

    /// `"armed"` or the trip reason.
    pub fn state(&self) -> &'static str {
        match self.fuse.state() {
            FuseState::Armed => "armed",
            FuseState::Tripped(reason) => trip_reason_name(reason),
        }
    }

    pub fn stats(&self) -> Stats {
        self.listener
            .as_ref()
            .map_or_else(Stats::default, |l| Stats {
                listening: true,
                events_seen: l.events_seen(),
                self_injected_seen: l.self_injected_seen(),
                reenable_count: l.reenable_count(),
                human_idle: l.human_idle(),
            })
    }
}

enum Target {
    Front,
    /// See [`Engine::batch_in_window`].
    #[cfg_attr(not(windows), allow(dead_code))]
    Typing {
        window: u32,
        pace: Option<Duration>,
    },
    Borrowed {
        pid: i32,
        window: u32,
    },
    Background {
        pid: i32,
        window: u32,
        clicks: ClickWatch,
        meant: Option<Meant>,
    },
}

/// A batch that has the engine to itself until it is dropped.
pub struct Batch {
    actions: Vec<Action>,
    target: Target,
    fuse: Fuse,
    policy: PolicyHandle,
    overlay_pids: Vec<i32>,
    busy: Arc<AtomicBool>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

impl Batch {
    /// Runs the batch on this thread and returns the report JSON.
    pub fn run(&self) -> Result<String> {
        match &self.target {
            Target::Front | Target::Typing { .. } => Ok(self.in_front()),
            Target::Borrowed { pid, window } => self.borrowed(*pid, *window),
            Target::Background {
                pid,
                window,
                clicks,
                meant,
            } => Ok(self.in_background(*pid, *window, clicks, meant.clone())),
        }
    }

    fn in_front(&self) -> String {
        let probe = Probe::new(self.overlay_pids.iter().copied());
        // A dialog of the app over the borrowed window must not get what is meant for the window.
        #[cfg(not(target_os = "macos"))]
        let probe = match self.target {
            Target::Borrowed { window, .. } => probe.for_window(window),
            _ => probe,
        };
        let mut injector = GuardedInjector::new(self.injector(), probe, self.policy.clone());
        report_json(&run_batch(&self.fuse, &mut injector, &self.actions))
    }

    #[cfg(not(windows))]
    fn injector(&self) -> Inject {
        Inject::new(self.fuse.clone())
    }

    #[cfg(windows)]
    fn injector(&self) -> Inject {
        if let Target::Borrowed { window, .. } = self.target {
            // The foreground goes back right after the batch.
            return Inject::new(self.fuse.clone()).borrowing(window);
        }
        let Target::Typing { window, pace } = self.target else {
            return Inject::new(self.fuse.clone());
        };
        let mut pacing = plat::Pacing::default();
        if let Some(pace) = pace {
            pacing.between_events = pace.min(PACE_MAX);
        }
        Inject::with_pacing(self.fuse.clone(), pacing).typing_into(window)
    }

    fn borrowed(&self, pid: i32, window: u32) -> Result<String> {
        // The pid must be granted before anything comes forward.
        if !self.policy.snapshot().allows(pid) {
            return Err(Error::PolicyDenied(format!("pid {pid} not granted")));
        }
        let (json, cost) = plat::borrow_foreground(pid, window, &self.fuse, || self.in_front())?;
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
        Ok(json.replacen('{', &borrow, 1))
    }

    fn in_background(
        &self,
        pid: i32,
        window: u32,
        clicks: &ClickWatch,
        meant: Option<Meant>,
    ) -> String {
        // The person working elsewhere does not stop the batch; the target app coming to the
        // front, or their click into the target window, does.
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (done, fuse, clicks) = (Arc::clone(&done), self.fuse.clone(), clicks.clone());
            std::thread::spawn(move || {
                let probe = Probe::new(std::iter::empty());
                let (seen, _) = clicks.last();
                let started = Instant::now();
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
        let mut injector =
            BackgroundInjector::new(pid, window, self.fuse.clone(), self.policy.clone())
                .meaning(meant);
        let report = run_batch(&self.fuse, &mut injector, &self.actions);
        done.store(true, Ordering::Release);
        let _ = watcher.join();
        report_json(&report)
    }
}

/// Whether the target app being in front is the person's doing (see
/// [`ClickWatch::person_in_front`]).
#[cfg(target_os = "macos")]
fn person_in_front(clicks: &ClickWatch, front_at_start: bool, running: Duration) -> bool {
    clicks.person_in_front(front_at_start, running)
}

/// Whether the target app being in front is the person's doing. An app in front since before the
/// batch counts only while the person is active: with nobody at the machine it stopped every
/// batch as a takeover. One that came forward during the batch counts, unless a press (Windows)
/// or focus (Linux) is handing back the foreground it was given.
#[cfg(not(target_os = "macos"))]
fn person_in_front(clicks: &ClickWatch, front_at_start: bool, _: Duration) -> bool {
    if front_at_start {
        return clicks
            .human_idle()
            .is_some_and(|idle| idle <= PERSON_ACTIVE);
    }
    !plat::returning_foreground()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_runs_without_the_listener() {
        let engine = Engine::new(Vec::new());
        let refused = |batch: Result<Batch>| batch.err().map(|e| e.to_string());
        let why = Some("listener not running: call start() first".to_string());
        assert_eq!(refused(engine.batch("[]")), why);
        assert_eq!(refused(engine.background_batch(1, 1, "[]", None)), why);
        assert_eq!(refused(engine.borrowed_batch(1, 1, "[]")), why);
        let typed = refused(engine.batch_in_window(1, "[]", None));
        if cfg!(windows) {
            assert_eq!(typed, why);
            let click = r#"[{"type":"click","x":1,"y":1}]"#;
            assert_eq!(
                refused(engine.batch_in_window(1, click, None)).as_deref(),
                Some("protocol error: only text goes on in a window")
            );
        } else {
            let unsupported = "unsupported on this platform: typing in a window";
            assert_eq!(typed.as_deref(), Some(unsupported));
        }
        assert_eq!(
            refused(engine.background_batch(1, 1, "[]", Some("{}"))).as_deref(),
            Some("protocol error: the meant element is malformed")
        );
        assert!(refused(engine.batch("nonsense"))
            .is_some_and(|e| e.starts_with("protocol error: invalid action batch")));
        assert_eq!(engine.stats(), Stats::default());
    }

    #[test]
    fn a_trip_holds_until_the_host_resets_it() {
        let engine = Engine::new(Vec::new());
        assert_eq!(engine.state(), "armed");
        assert!(engine.trip(TripReason::Voice));
        assert!(!engine.trip(TripReason::HostStop));
        assert_eq!(engine.state(), "voice");
        assert!(engine.reset());
        assert_eq!(engine.state(), "armed");
    }
}
