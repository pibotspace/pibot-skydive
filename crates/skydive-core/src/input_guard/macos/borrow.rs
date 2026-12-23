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
//!
//! A sheet (a save panel, say) is judged by the window it is attached to: that window is brought
//! forward, and only its own sheets may lie over it. Keys then reach the topmost sheet whichever
//! of them the step named, so the report says which one that was.

use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber,
    kCGWindowOwnerPID, CGEvent, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo,
    CGWindowListOption,
};

use super::background::{application, on_current_space, perform, resolve_window, set, window_id};
use super::secure_scan::attribute;
use super::sheets::{is_sheet, listed_window, sheets_on};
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
    /// The sheet that lay over the named window when the step began: it took the keys.
    pub sheet: Option<u32>,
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

/// A normal (layer 0) on-screen window, as the window server lists it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ListedWindow {
    pid: i32,
    id: u32,
    bounds: CGRect,
}

/// The normal (layer 0) on-screen windows, front to back, skipping this process's own windows
/// and invisible (fully transparent) ones.
fn normal_windows() -> Vec<ListedWindow> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: CGWindowListCopyWindowInfo returns an array of CFDictionary<CFString, CFType>.
    let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
    // SAFETY: reading immutable CoreGraphics globals.
    let (pid_key, layer_key, number_key, alpha_key, bounds_key) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowLayer,
            kCGWindowNumber,
            kCGWindowAlpha,
            kCGWindowBounds,
        )
    };
    let own = i32::try_from(std::process::id()).ok();
    let num = |dict: &CFDictionary<CFString, CFType>, key: &CFString| {
        dict.get(key)?.downcast::<CFNumber>().ok()
    };
    let int = |dict: &CFDictionary<CFString, CFType>, key: &CFString| num(dict, key)?.as_i64();
    list.iter()
        .filter_map(|dict| {
            let pid = i32::try_from(int(&dict, pid_key)?).ok()?;
            let alpha = num(&dict, alpha_key)
                .and_then(|a| a.as_f64())
                .unwrap_or(1.0);
            if int(&dict, layer_key)? != 0 || Some(pid) == own || alpha <= 0.0 {
                return None;
            }
            let bounds_dict = dict.get(bounds_key)?.downcast::<CFDictionary>().ok()?;
            let mut bounds = CGRect::default();
            // SAFETY: `bounds_dict` is a CGRect dictionary representation and `bounds` a valid
            // out pointer for the duration of the call.
            if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds_dict), &mut bounds) } {
                return None;
            }
            Some(ListedWindow {
                pid,
                id: u32::try_from(int(&dict, number_key)?).ok()?,
                bounds,
            })
        })
        .collect()
}

/// Whether `inner` lies within `outer` and covers at most a quarter of it: a field editor, a
/// popover or a small panel the app put over the window, not another document window.
fn small_inside(inner: &CGRect, outer: &CGRect) -> bool {
    inner.origin.x >= outer.origin.x
        && inner.origin.y >= outer.origin.y
        && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width
        && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height
        && inner.size.width * inner.size.height <= outer.size.width * outer.size.height / 4.0
}

/// Where window `window` of app `pid` stands in `list` (front to back): `Some(true)` when only
/// the app's own small windows inside it and its `sheets` are in front of it, `Some(false)`
/// when something else is, `None` when it is not listed.
///
/// Finder edits a file name in a small window of its own over the folder window. Raising the
/// folder window over that editor ended the edit: the rename then took no text, and the text
/// pasted after it went to the file list (a clipping file in the folder).
fn front_but_own_children(
    list: &[ListedWindow],
    pid: i32,
    window: u32,
    sheets: &[u32],
) -> Option<bool> {
    let target = list.iter().find(|w| w.id == window)?;
    Some(list.iter().take_while(|w| w.id != window).all(|w| {
        w.pid == pid && (sheets.contains(&w.id) || small_inside(&w.bounds, &target.bounds))
    }))
}

/// Whether the app's own small windows inside the target sit right above it (an edit in
/// progress, a popover), so raising the target would put it over them.
fn has_children_in_front(list: &[ListedWindow], pid: i32, window: u32) -> bool {
    let Some(at) = list.iter().position(|w| w.id == window) else {
        return false;
    };
    let target = &list[at];
    list[..at]
        .iter()
        .rev()
        .take_while(|w| w.pid == pid)
        .any(|w| small_inside(&w.bounds, &target.bounds))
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

/// Why keys sent now would not reach the sheet they are meant for, if so. `window` is the listed
/// window with the `sheets` on it, `named` what the step asked for.
///
/// A sheet that closed while its window came forward would leave the keys to the document. And a
/// sheet has the front only through its window: with another window of the app in use, the keys
/// would go there.
fn sheet_trouble(
    window: u32,
    named: u32,
    sheets: &[u32],
    focused: impl FnOnce() -> Option<u32>,
) -> Option<String> {
    if named != window && !sheets.contains(&named) {
        return Some(format!("sheet {named} on window {window} has closed"));
    }
    if sheets.is_empty() {
        return None;
    }
    focused()
        .filter(|id| *id != window && !sheets.contains(id))
        .map(|id| format!("window {id} is in use instead of window {window} and its sheet"))
}

fn focused_window(pid: i32) -> Option<u32> {
    window_id(&*attribute(&*application(pid)?, "AXFocusedWindow")?)
}

/// Waits for the target window to take key status: until the app names it as its focused
/// window, or one of the `sheets` on it (then a short margin), at most [`SETTLE`]. Stops at once
/// when the person takes over.
fn settle(pid: i32, window: u32, sheets: &[u32], taken: impl Fn() -> bool) {
    let started = Instant::now();
    let keyed = || focused_window(pid).is_some_and(|id| id == window || sheets.contains(&id));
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
/// pointer back unless the person took over (`fuse` tripped on their input). `window` may be a
/// sheet on one of the app's windows.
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
    let named = window;
    let target = match listed_window(pid, named) {
        Some(w) => w,
        // Not listed: a window on another Space, or a sheet that no listed window names.
        None => resolve_window(pid, named)
            .filter(|w| !is_sheet(w))
            .ok_or_else(|| {
                Error::InjectionFailed(format!(
                    "window {named} of pid {pid} not found: neither a window of the app nor a sheet on one"
                ))
            })?,
    };
    // From here on `window` is the one the app lists; for a sheet, the one it is attached to.
    let window = window_id(&target).unwrap_or(named);
    let other_space = !on_current_space(pid, window);
    // Which window comes forward with the app; an app without these still comes forward. Over
    // the app's own small windows (an edit in progress) activation alone brings both forward.
    let keep_children = has_children_in_front(&normal_windows(), pid, window);
    if !keep_children {
        let _ = set(&target, "AXMain", CFBoolean::new(true));
        let _ = perform(&target, "AXRaise");
    }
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
    let uncovered = || {
        let windows = normal_windows();
        // The sheets are asked for only when something does lie over the window.
        front_but_own_children(&windows, pid, window, &[]) == Some(true)
            || front_but_own_children(&windows, pid, window, &sheets_on(pid, &target)) == Some(true)
    };
    while !taken() && !uncovered() {
        let _ = set(&target, "AXMain", CFBoolean::new(true));
        let _ = perform(&target, "AXRaise");
        if wait_within(RAISE_AGAIN, || taken() || uncovered())
            || uncovering.elapsed() >= UNCOVER_WITHIN
        {
            break;
        }
    }
    if !taken() {
        settle(pid, window, &sheets_on(pid, &target), taken);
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
            settle(pid, window, &sheets_on(pid, &target), taken);
        }
    }
    let sheets = sheets_on(pid, &target);
    if !taken() {
        if let Some(why) = sheet_trouble(window, named, &sheets, || focused_window(pid)) {
            // Nothing was sent: the person's app goes back in front before this is reported.
            if let Some(f) = front.filter(|&f| f != pid) {
                set_frontmost(f);
            }
            return Err(Error::InjectionFailed(format!("{why} (pid {pid})")));
        }
    }
    let sheet = sheets.last().copied().filter(|&id| id != named);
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
            sheet,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    fn listed(pid: i32, id: u32, width: f64) -> ListedWindow {
        ListedWindow {
            pid,
            id,
            bounds: CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width,
                    height: 400.0,
                },
            },
        }
    }

    #[test]
    fn only_its_own_sheets_may_lie_over_a_window() {
        // A save panel (21) with a sheet of its own (22), wider than the document (20).
        let (go_to, panel, document) = (
            listed(1, 22, 500.0),
            listed(1, 21, 880.0),
            listed(1, 20, 600.0),
        );
        let front = |list: &[ListedWindow]| front_but_own_children(list, 1, 20, &[21, 22]);
        assert_eq!(front(&[go_to, panel, document]), Some(true));
        // Without knowing the sheets the document counts as covered.
        assert_eq!(
            front_but_own_children(&[panel, document], 1, 20, &[]),
            Some(false)
        );
        // Another window of the app, or another app, over the document or between it and a sheet.
        for other in [listed(1, 30, 600.0), listed(7, 40, 600.0)] {
            assert_eq!(front(&[other, panel, document]), Some(false));
            assert_eq!(front(&[panel, other, document]), Some(false));
        }
        // A sheet's id used by another process does not count.
        assert_eq!(front(&[listed(7, 21, 880.0), document]), Some(false));
        assert_eq!(front(&[panel]), None);
    }

    #[test]
    fn keys_for_a_sheet_go_nowhere_else() {
        let trouble =
            |named, sheets: &[u32], focused| sheet_trouble(20, named, sheets, || focused).is_some();
        // The document (20) or its panel (21), with the panel, its own sheet (22) or the document
        // in use; an app that does not say is not held against the step.
        for focused in [Some(20), Some(21), Some(22), None] {
            assert!(!trouble(20, &[21, 22], focused));
            assert!(!trouble(21, &[21, 22], focused));
        }
        // The panel closed meanwhile, or another window of the app is in use.
        assert!(trouble(21, &[], Some(20)));
        assert!(trouble(21, &[21], Some(30)));
        assert!(trouble(20, &[21], Some(30)));
        // Without a sheet the step is judged as before.
        assert!(!trouble(20, &[], Some(30)));
    }
}
