//! macOS physical-input listener: a listen-only
//! `CGEventTap` on a dedicated thread that feeds every observed event to an
//! [`Arbiter`].
//!
//! Notes verified on macOS (2026-12):
//! - Without the Input Monitoring permission `CGEventTapCreate` still returns
//!   a tap, but it never delivers events. Permission must therefore be checked
//!   with `CGPreflightListenEventAccess`, not inferred from tap creation.
//! - The tap may be disabled by the system (timeout / user input); it is
//!   re-enabled from the callback and, as a watchdog, from the run loop. Human
//!   input may have gone unseen meanwhile, so the fuse trips with `GuardLost`.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use objc2_core_foundation::{kCFRunLoopDefaultMode, CFMachPort, CFRetained, CFRunLoop};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType, CGPreflightListenEventAccess,
    CGRequestListenEventAccess,
};

pub mod background;
pub mod borrow;
mod inject;
mod probe;
pub mod secure_scan;
mod sheets;
pub use background::{
    background_windows, release_trees, resolve_window, BackgroundInjector, WindowInfo,
};
pub use borrow::{borrow_foreground, BorrowReport};
pub use inject::{post_permission_granted, request_post_permission, MacInjector, Pacing};
pub use probe::MacSafetyProbe;

use super::arbiter::{Arbiter, RawEvent, RawKind, Verdict, INJECT_MAGIC, LEGACY_PIBOT_TAG};
use super::fuse::TripReason;
use crate::{Error, Result};

/// How long one run-loop slice lasts; bounds stop latency and watchdog period.
const RUN_SLICE_SECS: f64 = 0.1;
/// How long [`InputListener::start`] waits for the tap thread to come up.
const START_TIMEOUT: Duration = Duration::from_secs(2);

/// Returns whether this process has the Input Monitoring permission.
pub fn listen_permission_granted() -> bool {
    CGPreflightListenEventAccess()
}

/// Asks macOS to show the Input Monitoring prompt; returns the current state.
pub fn request_listen_permission() -> bool {
    CGRequestListenEventAccess()
}

/// Counters exposed for telemetry and tests.
#[derive(Debug)]
struct Counters {
    started: Instant,
    events: AtomicU64,
    self_injected: AtomicU64,
    reenabled: AtomicU64,
    /// Milliseconds after `started` of the last human input past the jitter
    /// threshold, plus one; 0 means none yet. Updated even while tripped.
    last_human_ms: AtomicU64,
    /// The last human mouse press: a press count in the high 32 bits, the window under the
    /// pointer in the low 32. A background batch stops when the person clicks into its window.
    last_human_click: AtomicU64,
    /// Like `last_human_ms`, for human input that can bring another app forward: a mouse press,
    /// Return, or a key with Command, Control or Option held.
    last_switch_ms: AtomicU64,
}

/// Input this recent means the person is using the app in front.
const PERSON_ACTIVE: Duration = Duration::from_secs(5);
/// How long an app may take to come forward after the input that asked for it.
const SWITCH_LEAD: Duration = Duration::from_secs(1);

/// Which window the person last clicked, for a background batch's fuse.
#[derive(Debug, Clone)]
pub struct ClickWatch(Arc<Counters>);

impl ClickWatch {
    /// The number of human presses so far and the window of the last one.
    pub fn last(&self) -> (u32, u32) {
        let v = self.0.last_human_click.load(Ordering::Acquire);
        ((v >> 32) as u32, v as u32)
    }

    /// Whether the target app being in front is the person's doing, `running` into a background
    /// batch. The app can also bring itself forward: Safari activates itself when accessibility
    /// acts on its page, and that stopped the batch as a takeover with nobody at the machine.
    ///
    /// An app in front since before the batch counts while the person is active; one that came
    /// forward during it counts when their input could have asked for that. Moving the pointer or
    /// typing in their own app could not.
    pub fn person_in_front(&self, front_at_start: bool, running: Duration) -> bool {
        let age = |stamp: &AtomicU64| match stamp.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(
                self.0
                    .started
                    .elapsed()
                    .saturating_sub(Duration::from_millis(ms - 1)),
            ),
        };
        if front_at_start {
            age(&self.0.last_human_ms).is_some_and(|a| a <= PERSON_ACTIVE)
        } else {
            age(&self.0.last_switch_ms).is_some_and(|a| a <= running + SWITCH_LEAD)
        }
    }
}

impl Counters {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            events: AtomicU64::new(0),
            self_injected: AtomicU64::new(0),
            reenabled: AtomicU64::new(0),
            last_human_ms: AtomicU64::new(0),
            last_human_click: AtomicU64::new(0),
            last_switch_ms: AtomicU64::new(0),
        }
    }
}

/// A running listener. Dropping it stops the tap thread.
#[derive(Debug)]
pub struct InputListener {
    stop: Arc<AtomicBool>,
    counters: Arc<Counters>,
    thread: Option<JoinHandle<()>>,
}

impl InputListener {
    /// Starts listening. Fails with [`Error::PermissionDenied`] when Input
    /// Monitoring is not granted, so the caller never runs unguarded.
    pub fn start(arbiter: Arbiter) -> Result<Self> {
        if !listen_permission_granted() {
            return Err(Error::PermissionDenied("input monitoring"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::new());
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("skydive-input-tap".to_string())
            .spawn({
                let stop = Arc::clone(&stop);
                let counters = Arc::clone(&counters);
                move || run_tap_thread(arbiter, stop, counters, ready_tx)
            })
            .map_err(|e| Error::ListenerFailed(format!("spawn tap thread: {e}")))?;
        let mut listener = Self {
            stop,
            counters,
            thread: Some(thread),
        };
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(listener),
            Ok(Err(e)) => {
                listener.shutdown();
                Err(e)
            }
            Err(_) => {
                listener.shutdown();
                Err(Error::ListenerFailed(
                    "tap thread did not start".to_string(),
                ))
            }
        }
    }

    /// Number of input events delivered to the arbiter so far.
    pub fn events_seen(&self) -> u64 {
        self.counters.events.load(Ordering::Relaxed)
    }

    /// Number of observed events that carried our injection tag.
    pub fn self_injected_seen(&self) -> u64 {
        self.counters.self_injected.load(Ordering::Relaxed)
    }

    /// Time since the last human input (past the jitter threshold) seen by this
    /// listener, or `None` if there has been none since it started. Our own
    /// tagged events never count, unlike the system HID idle clock.
    pub fn human_idle(&self) -> Option<Duration> {
        match self.counters.last_human_ms.load(Ordering::Relaxed) {
            0 => None,
            stamp => {
                let at = Duration::from_millis(stamp - 1);
                Some(self.counters.started.elapsed().saturating_sub(at))
            }
        }
    }

    /// Which window the person last clicked (see [`ClickWatch`]).
    pub fn click_watch(&self) -> ClickWatch {
        ClickWatch(Arc::clone(&self.counters))
    }

    /// Number of times the tap had to be re-enabled after the system disabled it.
    pub fn reenable_count(&self) -> u64 {
        self.counters.reenabled.load(Ordering::Relaxed)
    }

    /// Stops the tap thread and waits for it to exit.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for InputListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// State owned by the tap thread; the callback receives a pointer to it.
/// The callback only runs on the tap thread (inside `run_in_mode`), so the
/// `&mut` access in the callback is never concurrent.
struct TapState {
    arbiter: Arbiter,
    port: Option<CFRetained<CFMachPort>>,
    started: Instant,
    counters: Arc<Counters>,
}

/// Event types the tap listens to.
fn listened_types() -> [CGEventType; 14] {
    [
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ]
}

fn event_mask(types: &[CGEventType]) -> CGEventMask {
    types.iter().fold(0, |mask, t| mask | (1u64 << t.0))
}

/// Maps a CoreGraphics event type to the platform-neutral kind.
/// Returns `None` for types the arbiter does not care about.
fn raw_kind(ty: CGEventType, dx: f64, dy: f64) -> Option<RawKind> {
    match ty {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => Some(RawKind::MouseMove { dx, dy }),
        CGEventType::LeftMouseDown
        | CGEventType::LeftMouseUp
        | CGEventType::RightMouseDown
        | CGEventType::RightMouseUp
        | CGEventType::OtherMouseDown
        | CGEventType::OtherMouseUp => Some(RawKind::Button),
        CGEventType::ScrollWheel => Some(RawKind::Scroll),
        CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => Some(RawKind::Key),
        _ => None,
    }
}

/// Whether a key press can bring another app forward: a shortcut (the app switcher, Spaces, a
/// launcher's hotkey) or Return (a launcher's choice).
fn switching_key(ev: &CGEvent) -> bool {
    const RETURN: i64 = 36;
    const KEYPAD_ENTER: i64 = 76;
    let flags = CGEvent::flags(Some(ev));
    let code = CGEvent::integer_value_field(Some(ev), CGEventField::KeyboardEventKeycode);
    flags.intersects(
        CGEventFlags::MaskCommand | CGEventFlags::MaskControl | CGEventFlags::MaskAlternate,
    ) || matches!(code, RETURN | KEYPAD_ENTER)
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: `user_info` is the `TapState` boxed by `run_tap_thread`, which
    // outlives the tap (the port is invalidated before the box is freed), and
    // the callback only runs on the tap thread.
    let state = unsafe { &mut *user_info.cast::<TapState>() };

    if ty == CGEventType::TapDisabledByTimeout || ty == CGEventType::TapDisabledByUserInput {
        state.arbiter.fuse().trip(TripReason::GuardLost);
        if let Some(port) = &state.port {
            CGEvent::tap_enable(port, true);
            state.counters.reenabled.fetch_add(1, Ordering::Relaxed);
        }
        return event.as_ptr();
    }

    // SAFETY: CoreGraphics passes a valid event for the duration of the call.
    let ev = unsafe { event.as_ref() };
    let tag = CGEvent::integer_value_field(Some(ev), CGEventField::EventSourceUserData);
    let dx = CGEvent::double_value_field(Some(ev), CGEventField::MouseEventDeltaX);
    let dy = CGEvent::double_value_field(Some(ev), CGEventField::MouseEventDeltaY);

    if let Some(kind) = raw_kind(ty, dx, dy) {
        state.counters.events.fetch_add(1, Ordering::Relaxed);
        let raw = RawEvent {
            kind,
            tag,
            at: state.started.elapsed(),
        };
        // Never unwind into CoreGraphics. If the arbiter panics, fail safe:
        // stop the agent rather than keep injecting without a guard.
        let press = matches!(
            ty,
            CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown
        );
        if press && tag != INJECT_MAGIC && tag != LEGACY_PIBOT_TAG {
            let window = CGEvent::integer_value_field(
                Some(ev),
                CGEventField::MouseEventWindowUnderMousePointer,
            );
            let count = (state.counters.last_human_click.load(Ordering::Relaxed) >> 32) + 1;
            state
                .counters
                .last_human_click
                .store((count << 32) | u64::from(window as u32), Ordering::Release);
        }
        let ours = tag == INJECT_MAGIC || tag == LEGACY_PIBOT_TAG;
        if !ours && (press || (ty == CGEventType::KeyDown && switching_key(ev))) {
            let ms = u64::try_from(raw.at.as_millis()).unwrap_or(u64::MAX - 1);
            state
                .counters
                .last_switch_ms
                .store(ms + 1, Ordering::Relaxed);
        }
        match catch_unwind(AssertUnwindSafe(|| state.arbiter.on_event(&raw))) {
            Ok(Verdict::SelfInjected) => {
                state.counters.self_injected.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Verdict::Takeover) => {
                let ms = u64::try_from(raw.at.as_millis()).unwrap_or(u64::MAX - 1);
                state
                    .counters
                    .last_human_ms
                    .store(ms + 1, Ordering::Relaxed);
            }
            Ok(Verdict::BelowJitter) => {}
            Err(_) => {
                state.arbiter.fuse().trip(TripReason::HostStop);
            }
        }
    }
    event.as_ptr()
}

fn run_tap_thread(
    arbiter: Arbiter,
    stop: Arc<AtomicBool>,
    counters: Arc<Counters>,
    ready: mpsc::SyncSender<Result<()>>,
) {
    let fuse = arbiter.fuse().clone();
    let state = Box::into_raw(Box::new(TapState {
        arbiter,
        port: None,
        started: counters.started,
        counters: Arc::clone(&counters),
    }));

    // SAFETY: `tap_callback` matches `CGEventTapCallBack`; `state` stays valid
    // until after the port is invalidated below.
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            event_mask(&listened_types()),
            Some(tap_callback),
            state.cast(),
        )
    };
    let Some(port) = port else {
        // SAFETY: no tap was created, so nothing else references `state`.
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err(Error::ListenerFailed(
            "CGEventTapCreate returned null".to_string(),
        )));
        return;
    };
    // SAFETY: the callback cannot run before the source is added to the run
    // loop below, so this write does not race with it.
    unsafe { (*state).port = Some(port.clone()) };

    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
        CFMachPort::invalidate(&port);
        // SAFETY: the port is invalidated and was never scheduled.
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err(Error::ListenerFailed(
            "CFMachPortCreateRunLoopSource returned null".to_string(),
        )));
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        CFMachPort::invalidate(&port);
        // SAFETY: as above.
        drop(unsafe { Box::from_raw(state) });
        let _ = ready.send(Err(Error::ListenerFailed(
            "no current run loop".to_string(),
        )));
        return;
    };
    // SAFETY: reading an immutable CoreFoundation global.
    let mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(Some(&source), mode);
    let _ = ready.send(Ok(()));

    while !stop.load(Ordering::Acquire) {
        CFRunLoop::run_in_mode(mode, RUN_SLICE_SECS, false);
        if !CGEvent::tap_is_enabled(&port) {
            fuse.trip(TripReason::GuardLost);
            CGEvent::tap_enable(&port, true);
            counters.reenabled.fetch_add(1, Ordering::Relaxed);
        }
    }

    CFMachPort::invalidate(&port);
    // SAFETY: the port is invalidated, so the callback can no longer run.
    drop(unsafe { Box::from_raw(state) });
    // No guard is running any more: never let injection continue unguarded.
    fuse.trip(TripReason::HostStop);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_covers_all_listened_types() {
        let mask = event_mask(&listened_types());
        for t in listened_types() {
            assert_ne!(mask & (1u64 << t.0), 0, "type {} missing", t.0);
        }
        assert_eq!(mask.count_ones(), 14);
    }

    #[test]
    fn raw_kind_mapping() {
        assert_eq!(
            raw_kind(CGEventType::MouseMoved, 1.5, -2.0),
            Some(RawKind::MouseMove { dx: 1.5, dy: -2.0 })
        );
        assert_eq!(
            raw_kind(CGEventType::LeftMouseDragged, 3.0, 0.0),
            Some(RawKind::MouseMove { dx: 3.0, dy: 0.0 })
        );
        assert_eq!(
            raw_kind(CGEventType::RightMouseDown, 0.0, 0.0),
            Some(RawKind::Button)
        );
        assert_eq!(
            raw_kind(CGEventType::ScrollWheel, 0.0, 0.0),
            Some(RawKind::Scroll)
        );
        assert_eq!(
            raw_kind(CGEventType::FlagsChanged, 0.0, 0.0),
            Some(RawKind::Key)
        );
        assert_eq!(raw_kind(CGEventType::Null, 0.0, 0.0), None);
    }
}
