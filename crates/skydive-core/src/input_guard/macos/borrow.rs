//! Borrowing the foreground for a step the background path cannot do (a double click, a free
//! drag, a shortcut), and giving it back: the app in front and the pointer position are
//! remembered, the target app and window come forward, the step runs with real input under
//! the foreground guard, then the person's app goes back in front and the pointer back where it
//! was, without an event (a warp).
//!
//! If the person takes over during the step (the foreground fuse trips on their input),
//! nothing is given back: they are using the machine, and pulling their app forward under them
//! would fight them.
//!
//! The cost (Safari and an Electron Chromium behind TextEdit on the same Space, keyboard
//! layout without ASCII so text goes in by paste): 45-140 ms until the target is in front with
//! its window key, the step itself (a shortcut and a word: 85-120 ms), 15-35 ms to give the
//! front back; the pointer comes back to the point. It is visible: the target's window shows
//! for about a fifth of a second. A window on
//! another Space would also slide the Space over and back (not measured).
//!
//! "In front" means the target window is the frontmost normal window, not only that its app is
//! active: activating an app brings only its key and main windows forward, and with several
//! Safari windows behind a Finder window the app became active while the target stayed under
//! Finder (the step was then refused at its point, or the app never counted as active within
//! the wait). So the target window is raised again once its app is active, until nothing covers
//! it. AppKit's activation with all windows was tried instead and was worse: the app in front
//! often took the front back a moment later, after the wait had seen the target in front.

use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFString, CFType, CGPoint,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowAlpha, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerPID, CGEvent,
    CGWindowListCopyWindowInfo, CGWindowListOption,
};

use super::background::{application, on_current_space, perform, resolve_window, set, window_id};
use super::secure_scan::attribute;
use super::MacSafetyProbe;
use crate::input_guard::{Fuse, FuseState, Point, SafetyProbe, TripReason};
use crate::{Error, Result};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u8) -> i32;
}

/// How long the target may take to come forward (a Space switch included), and the person's
/// app to go back.
const SWITCH_WITHIN: Duration = Duration::from_millis(2500);
const SWITCH_POLL: Duration = Duration::from_millis(10);
/// How long activation may go unanswered before the app in front is activated again first.
const NUDGE_AFTER: Duration = Duration::from_millis(300);
/// How long the active target's window may stay covered before the step runs anyway (a
/// floating window of another app can cover it for good; the step's own checks then decide).
const UNCOVER_WITHIN: Duration = Duration::from_millis(600);
const RAISE_AGAIN: Duration = Duration::from_millis(150);
/// How often the target is brought forward again when the app in front takes it back.
const STAY_TRIES: usize = 3;
/// Pause once the target is in front, for its window to take key status before input, when
/// the app does not say which window is focused.
const SETTLE: Duration = Duration::from_millis(60);
/// Margin once the app reports the target as its focused window: keys sent at that point
/// landed in 6 of 6 runs each from Safari and Chromium, and the full settle was most of the
/// activation time.
const SETTLE_KEYED: Duration = Duration::from_millis(15);

/// What a borrow cost.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BorrowReport {
    /// The app that was in front, given back afterwards.
    pub front: Option<i32>,
    /// Whether the target window was on another Space (a Space switch each way).
    pub other_space: bool,
    /// From the start until the target was in front with its window shown.
    pub activate_ms: u64,
    /// The step itself.
    pub step_ms: u64,
    /// Until the person's app was back in front and the pointer back.
    pub restore_ms: u64,
    /// False when the person took over and nothing was given back, or giving back failed.
    pub restored: bool,
}

fn cursor() -> Point {
    let p = CGEvent::new(None)
        .map(|e| CGEvent::location(Some(&e)))
        .unwrap_or(CGPoint { x: 0.0, y: 0.0 });
    Point { x: p.x, y: p.y }
}

fn set_frontmost(pid: i32) -> bool {
    application(pid).is_some_and(|app| set(&app, "AXFrontmost", CFBoolean::new(true)).is_ok())
}

/// The frontmost normal (layer 0) on-screen window, as (owner pid, window id), skipping this
/// process's own windows and invisible (fully transparent) ones.
fn front_window() -> Option<(i32, u32)> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
    // SAFETY: CGWindowListCopyWindowInfo returns an array of CFDictionary<CFString, CFType>.
    let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
    // SAFETY: reading immutable CoreGraphics globals.
    let (pid_key, layer_key, number_key, alpha_key) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowLayer,
            kCGWindowNumber,
            kCGWindowAlpha,
        )
    };
    let own = i32::try_from(std::process::id()).ok();
    let num = |dict: &CFDictionary<CFString, CFType>, key: &CFString| {
        dict.get(key)?.downcast::<CFNumber>().ok()
    };
    let int = |dict: &CFDictionary<CFString, CFType>, key: &CFString| num(dict, key)?.as_i64();
    list.iter().find_map(|dict| {
        let pid = i32::try_from(int(&dict, pid_key)?).ok()?;
        let alpha = num(&dict, alpha_key)
            .and_then(|a| a.as_f64())
            .unwrap_or(1.0);
        if int(&dict, layer_key)? != 0 || Some(pid) == own || alpha <= 0.0 {
            return None;
        }
        Some((pid, u32::try_from(int(&dict, number_key)?).ok()?))
    })
}

fn wait_until(done: impl FnMut() -> bool) -> bool {
    wait_within(SWITCH_WITHIN, done)
}

fn wait_within(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < within {
        if done() {
            return true;
        }
        thread::sleep(SWITCH_POLL);
    }
    done()
}

/// Waits for the target window to take key status: until the app names it as its focused
/// window (then a short margin), at most [`SETTLE`]. Stops at once when the person takes over.
fn settle(pid: i32, window: u32, taken: impl Fn() -> bool) {
    let started = Instant::now();
    let keyed = || {
        application(pid)
            .and_then(|app| attribute(&app, "AXFocusedWindow"))
            .and_then(|focused| window_id(&focused))
            == Some(window)
    };
    let mut is_key = false;
    while started.elapsed() < SETTLE && !taken() {
        if keyed() {
            is_key = true;
            break;
        }
        thread::sleep(SWITCH_POLL);
    }
    if taken() {
        return;
    }
    let rest = if is_key {
        SETTLE_KEYED
    } else {
        SETTLE.saturating_sub(started.elapsed())
    };
    thread::sleep(rest);
}

fn ms(d: Duration) -> u64 {
    d.as_millis().min(u128::from(u64::MAX)) as u64
}

/// Brings window `window` of app `pid` forward, runs `step`, and gives the foreground and the
/// pointer back unless the person took over (`fuse` tripped on their input).
pub fn borrow_foreground<R>(
    pid: i32,
    window: u32,
    fuse: &Fuse,
    step: impl FnOnce() -> R,
) -> Result<(R, BorrowReport)> {
    let probe = MacSafetyProbe::new(std::iter::empty());
    let started = Instant::now();
    let front = probe.frontmost_pid();
    let home = cursor();
    let target = resolve_window(pid, window)
        .ok_or_else(|| Error::InjectionFailed(format!("window {window} of pid {pid} not found")))?;
    let other_space = !on_current_space(pid, window);
    // Which window comes forward with the app; an app without these still comes forward.
    let _ = set(&target, "AXMain", CFBoolean::new(true));
    let _ = perform(&target, "AXRaise");
    if !set_frontmost(pid) {
        return Err(Error::InjectionFailed(format!(
            "pid {pid} could not be brought forward"
        )));
    }
    // The person may act while the window comes forward: the fuse then trips on their input
    // and every retry below stops, so the target is never pushed in front of their app again.
    // The step itself then reports the trip without sending anything, and nothing is restored.
    let taken = || matches!(fuse.state(), FuseState::Tripped(_));
    let in_front = || probe.frontmost_pid() == Some(pid) && on_current_space(pid, window);
    let mut forward = wait_within(NUDGE_AFTER, || in_front() || taken());
    if !forward {
        // After a window-targeted background click (Cua's, which keys the window without
        // activating its app) Safari ignored activation until the app in front was activated
        // again: 3 of 3 borrows behind Finder waited out the whole switch time.
        if let Some(f) = front.filter(|&f| f != pid) {
            set_frontmost(f);
        }
        set_frontmost(pid);
        forward = wait_until(|| in_front() || taken());
    }
    if !forward {
        return Err(Error::InjectionFailed(format!(
            "window {window} of pid {pid} did not come forward"
        )));
    }
    // The app is active; another of its windows, or the window server's order, may still
    // cover the target. Raise it now that the app is active and wait until nothing covers it.
    // If that never happens the step still runs: its points are checked at injection.
    // After a window-targeted background click the window could stay under Finder's for some
    // hundreds of ms with its app already active; asking again brought it up.
    let uncovering = Instant::now();
    while !taken() {
        let _ = set(&target, "AXMain", CFBoolean::new(true));
        let _ = perform(&target, "AXRaise");
        if wait_within(RAISE_AGAIN, || {
            taken() || front_window() == Some((pid, window))
        }) || uncovering.elapsed() >= UNCOVER_WITHIN
        {
            break;
        }
    }
    if !taken() {
        settle(pid, window, taken);
    }
    // The app in front could take the front back right after the switch (a keyboard step behind
    // TextEdit or Finder was refused with that app in front 3 of 3 times from the Electron
    // host): ask again until the target stays in front through a settle.
    for _ in 0..STAY_TRIES {
        if taken() || probe.frontmost_pid() == Some(pid) {
            break;
        }
        set_frontmost(pid);
        if wait_within(UNCOVER_WITHIN, || in_front() || taken()) && !taken() {
            settle(pid, window, taken);
        }
    }
    let activate_ms = ms(started.elapsed());

    let stepped = Instant::now();
    let out = step();
    let step_ms = ms(stepped.elapsed());

    let restoring = Instant::now();
    let took_over = matches!(fuse.state(), FuseState::Tripped(TripReason::UserInput));
    let mut restored = false;
    if !took_over {
        let back = match front {
            Some(f) if f != pid => {
                set_frontmost(f) && wait_until(|| probe.frontmost_pid() == Some(f))
            }
            _ => true,
        };
        // SAFETY: plain calls. A warp leaves the person's mouse ignored for a moment unless
        // mouse and pointer are re-associated at once.
        let warped = unsafe {
            let ok = CGWarpMouseCursorPosition(CGPoint {
                x: home.x,
                y: home.y,
            }) == 0;
            CGAssociateMouseAndMouseCursorPosition(1);
            ok
        };
        restored = back && warped;
    }
    Ok((
        out,
        BorrowReport {
            front,
            other_space,
            activate_ms,
            step_ms,
            restore_ms: ms(restoring.elapsed()),
            restored,
        },
    ))
}
