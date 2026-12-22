//! macOS implementation of [`SafetyProbe`].
//!
//! - Window hit-test: `CGWindowListCopyWindowInfo` (on-screen windows, front to
//!   back). Owner PID and bounds need no Screen Recording permission.
//! - Frontmost app (keyboard focus owner), asked live each time: the Process Manager's
//!   `GetFrontProcess` (deprecated, still served on macOS 27, no permission needed),
//!   cross-checked with that app's accessibility `AXFrontmost`; a disagreement denies.
//!   Not `NSWorkspace.frontmostApplication`: that value is cached and only refreshed by the
//!   main thread's Cocoa run loop, which a Node or Electron utility process does not run, so
//!   it stayed on the first app it saw and let keystrokes through to an app that was not
//!   granted (found in the interactive demo). The system-wide `AXFocusedApplication` was
//!   tried too and failed with kAXErrorCannotComplete in a terminal session.
//! - Secure input: Carbon `IsSecureEventInputEnabled` (true while a password
//!   field or other secure-entry UI has keyboard focus), or the frontmost app's
//!   focused accessibility element (or one of its 4 nearest parents) being an
//!   `AXSecureTextField`, the same walk as Pi Bot's own check (Chromium focuses an
//!   inner editor of `<input type=password>`). Not every app turns on secure event
//!   input for its password fields. A focus that cannot be read counts as secure;
//!   an app that reports no focused element (nowhere to type) does not.
//!
//! The Dock shell: on macOS 27 the Dock draws in one transparent, click-through
//! window that covers the whole display (layer 20, alpha 1 in the window list),
//! also while the Dock is hidden. Taken at face value it would sit on top of
//! every app. Only its visible bar (read with the accessibility API) counts as
//! covering a point; if the bar cannot be read, the Dock is treated as covering
//! it (refuse rather than click the wrong thing).
//!
//! Known limits: menu-bar clicks hit the system menu-bar process and are
//! refused (use the accessibility path for menus); secure-input detection
//! relies on the focused app enabling secure event input.

use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
    CGDisplayBounds, CGGetActiveDisplayList, CGRectMakeWithDictionaryRepresentation,
    CGWindowListCopyWindowInfo, CGWindowListOption,
};
use objc2_foundation::NSString;

use crate::input_guard::{Point, SafetyProbe};

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementCopyAttributeValue(
        element: &CFType,
        attribute: &CFString,
        value: *mut *mut CFType,
    ) -> i32;
    fn AXValueGetValue(value: &CFType, value_type: u32, out: *mut c_void) -> u8;
    fn AXUIElementSetMessagingTimeout(element: &CFType, timeout_seconds: f32) -> i32;
    fn GetFrontProcess(psn: *mut ProcessSerialNumber) -> i16;
    fn GetProcessPID(psn: *const ProcessSerialNumber, pid: *mut i32) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

/// Bounds how long a hung focused app can stall the check; a timeout denies the action.
const AX_TIMEOUT_SECONDS: f32 = 0.5;

const AX_SUCCESS: i32 = 0;
/// kAXErrorNoValue: the attribute exists but has no value (e.g. no focused element).
const AX_NO_VALUE: i32 = -25212;
/// The focused element and this many parents are checked for a password role.
const SECURE_PARENT_DEPTH: usize = 4;
const AX_VALUE_CG_POINT: u32 = 1;
const AX_VALUE_CG_SIZE: u32 = 2;
const AX_VALUE_CF_RANGE: u32 = 4;
/// Short: the mark is read while waiting for a paste, and a slow answer only means waiting the
/// fixed time instead.
const FOCUS_MARK_TIMEOUT_SECONDS: f32 = 0.1;
const DOCK_BUNDLE_ID: &str = "com.apple.dock";

/// One on-screen window, as needed for hit-testing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowInfo {
    pub pid: i32,
    pub alpha: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Exactly the bounds of an active display.
    pub full_display: bool,
}

impl WindowInfo {
    fn contains(&self, at: Point) -> bool {
        rect_contains(self.x, self.y, self.width, self.height, at)
    }
}

fn rect_contains(x: f64, y: f64, width: f64, height: f64, at: Point) -> bool {
    at.x >= x && at.x < x + width && at.y >= y && at.y < y + height
}

/// Returns the owner of the topmost window containing `at`, skipping fully
/// transparent windows and windows owned by `ignore` (our own overlays).
/// A full-display window of `dock_pid` is the Dock shell: it only covers the
/// points inside `dock_bars()`, and covers everything when that is `None`
/// (the bar could not be read). `windows` must be ordered front to back.
pub(crate) fn owner_at(
    windows: &[WindowInfo],
    at: Point,
    ignore: &HashSet<i32>,
    dock_pid: Option<i32>,
    mut dock_bars: impl FnMut() -> Option<Vec<CGRect>>,
) -> Option<i32> {
    windows
        .iter()
        .filter(|w| w.alpha > 0.0 && !ignore.contains(&w.pid) && w.contains(at))
        .find(|w| {
            if Some(w.pid) != dock_pid || !w.full_display {
                return true;
            }
            match dock_bars() {
                None => true,
                Some(bars) => bars.iter().any(|r| {
                    rect_contains(r.origin.x, r.origin.y, r.size.width, r.size.height, at)
                }),
            }
        })
        .map(|w| w.pid)
}

fn number(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<CFRetained<CFNumber>> {
    dict.get(key)?.downcast::<CFNumber>().ok()
}

/// Bounds of every active display, in global points.
fn display_bounds() -> Vec<CGRect> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: both pointers are valid for the duration of the call and `ids`
    // holds `ids.len()` entries.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err.0 != 0 {
        return Vec::new();
    }
    ids.iter()
        .take(count as usize)
        .map(|&id| CGDisplayBounds(id))
        .collect()
}

/// The pid of the Dock, looked up by bundle id (a process name can be faked).
fn dock_pid() -> Option<i32> {
    let id = NSString::from_str(DOCK_BUNDLE_ID);
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&id)
        .firstObject()
        .map(|app| app.processIdentifier())
}

/// Copies an accessibility attribute; `None` on any AX error.
fn ax_attribute(element: &CFType, name: &'static str) -> Option<CFRetained<CFType>> {
    ax_attribute_or_error(element, name).ok().flatten()
}

/// Copies an accessibility attribute: `Ok(None)` when it has no value, `Err(code)` on any
/// other AX error.
fn ax_attribute_or_error(
    element: &CFType,
    name: &'static str,
) -> Result<Option<CFRetained<CFType>>, i32> {
    let attribute = CFString::from_static_str(name);
    let mut value: *mut CFType = ptr::null_mut();
    // SAFETY: `element` is a live AXUIElement and `value` a valid out pointer;
    // on success the value is returned +1, which `from_raw` takes over.
    let err = unsafe { AXUIElementCopyAttributeValue(element, &attribute, &mut value) };
    match err {
        // SAFETY: see above.
        AX_SUCCESS => Ok(NonNull::new(value).map(|v| unsafe { CFRetained::from_raw(v) })),
        AX_NO_VALUE => Ok(None),
        code => Err(code),
    }
}

fn ax_string(element: &CFType, name: &'static str) -> Option<String> {
    ax_attribute(element, name)?
        .downcast::<CFString>()
        .ok()
        .map(|s| s.to_string())
}

/// Whether an element with this role and subrole is a password field.
pub(crate) fn is_secure_role(role: Option<&str>, subrole: Option<&str>) -> bool {
    role == Some("AXSecureTextField") || subrole == Some("AXSecureTextField")
}

/// Whether the frontmost app's keyboard focus is in a password field: `true` also when the
/// focus cannot be read (fail closed); `false` when the app has no focused element.
fn focus_is_secure() -> bool {
    let Some(pid) = focused_app_pid() else {
        return true;
    };
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    let Some(app) = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })
    else {
        return true;
    };
    // SAFETY: `app` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&app, AX_TIMEOUT_SECONDS) };
    let mut element = match ax_attribute_or_error(&app, "AXFocusedUIElement") {
        Ok(Some(focused)) => focused,
        Ok(None) => return false,
        Err(_) => return true,
    };
    for _ in 0..=SECURE_PARENT_DEPTH {
        let role = ax_string(&element, "AXRole");
        let subrole = ax_string(&element, "AXSubrole");
        if is_secure_role(role.as_deref(), subrole.as_deref()) {
            return true;
        }
        match ax_attribute(&element, "AXParent") {
            Some(parent) => element = parent,
            None => break,
        }
    }
    false
}

/// Where the keyboard focus's text stands, as far as its element says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FocusMark {
    /// Selection start and length.
    range: Option<(isize, isize)>,
    /// Character count.
    count: Option<i64>,
}

/// The front app's focused element's [`FocusMark`]; `None` when there is no readable focused
/// element or it reports neither. A paste moves the selection, so a change shows that the app
/// has handled it (and read the pasteboard).
pub(crate) fn focus_mark() -> Option<FocusMark> {
    let pid = focused_app_pid()?;
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    let app = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })?;
    // SAFETY: `app` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&app, FOCUS_MARK_TIMEOUT_SECONDS) };
    let field = ax_attribute(&app, "AXFocusedUIElement")?;
    // SAFETY: `field` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&field, FOCUS_MARK_TIMEOUT_SECONDS) };
    let range = ax_attribute(&field, "AXSelectedTextRange").and_then(|value| {
        let mut range = CfRange::default();
        // SAFETY: `range` matches the CFRange layout AX fills for this value type.
        (unsafe {
            AXValueGetValue(
                &value,
                AX_VALUE_CF_RANGE,
                (&mut range as *mut CfRange).cast(),
            )
        } != 0)
            .then_some((range.location, range.length))
    });
    let count = ax_attribute(&field, "AXNumberOfCharacters")
        .and_then(|v| v.downcast::<CFNumber>().ok())
        .and_then(|n| n.as_i64());
    (range.is_some() || count.is_some()).then_some(FocusMark { range, count })
}

/// Whether the front app's focused element takes text. `Some(false)` only when the app names a
/// focused element and it is no text control: no selection, no character count, and a role that
/// is not a text role. `None` when that cannot be told (no focused element, no role).
///
/// Pasted text needs this: Cmd+V is a command wherever no text field has the focus, and in
/// Finder's file list it saved the text as a clipping file in the open folder.
pub(crate) fn focus_takes_text() -> Option<bool> {
    let pid = focused_app_pid()?;
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    let app = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })?;
    // SAFETY: `app` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&app, FOCUS_MARK_TIMEOUT_SECONDS) };
    let field = ax_attribute(&app, "AXFocusedUIElement")?;
    // SAFETY: `field` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&field, FOCUS_MARK_TIMEOUT_SECONDS) };
    if ax_attribute(&field, "AXSelectedTextRange").is_some()
        || ax_attribute(&field, "AXNumberOfCharacters").is_some()
    {
        return Some(true);
    }
    let role = ax_string(&field, "AXRole")?;
    Some(matches!(
        role.as_str(),
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" | "AXWebArea"
    ))
}

/// `CFRange`, as accessibility stores a selection.
#[repr(C)]
#[derive(Default)]
struct CfRange {
    location: isize,
    length: isize,
}

/// The process that owns keyboard focus, asked live; `None` (deny) when it cannot be read or
/// the two sources disagree.
fn focused_app_pid() -> Option<i32> {
    let mut psn = ProcessSerialNumber::default();
    let mut pid = 0;
    // SAFETY: valid out pointers; both calls only fill them in.
    if unsafe { GetFrontProcess(&mut psn) } != 0 || unsafe { GetProcessPID(&psn, &mut pid) } != 0 {
        return None;
    }
    if pid <= 0 {
        return None;
    }
    // Cross-check. An AX error (e.g. the app is busy) keeps the Process Manager's answer;
    // an explicit "not frontmost" means the sources disagree mid-switch: refuse.
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    if let Some(app) = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })
    {
        // SAFETY: `app` is a live AXUIElement.
        unsafe { AXUIElementSetMessagingTimeout(&app, AX_TIMEOUT_SECONDS) };
        if let Some(front) = ax_attribute(&app, "AXFrontmost") {
            if front.downcast::<CFBoolean>().is_ok_and(|b| !b.as_bool()) {
                return None;
            }
        }
    }
    Some(pid)
}

/// Frames of the Dock's visible bar (its accessibility children), in global
/// points; `None` when they cannot be read (e.g. no Accessibility access).
fn dock_bar_frames(pid: i32) -> Option<Vec<CGRect>> {
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    let app = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })?;
    let children = ax_attribute(&app, "AXChildren")?
        .downcast::<CFArray>()
        .ok()?;
    // SAFETY: AXChildren is documented as an array of AXUIElements.
    let children: &CFArray<CFType> = unsafe { children.cast_unchecked() };
    let mut frames = Vec::with_capacity(children.len());
    for child in children.iter() {
        let position = ax_attribute(&child, "AXPosition")?;
        let size = ax_attribute(&child, "AXSize")?;
        let mut origin = CGPoint::default();
        let mut extent = CGSize::default();
        // SAFETY: the values are AXValues of the requested types and the out
        // pointers are valid for the call.
        let ok = unsafe {
            AXValueGetValue(
                &position,
                AX_VALUE_CG_POINT,
                (&mut origin as *mut CGPoint).cast(),
            ) != 0
                && AXValueGetValue(&size, AX_VALUE_CG_SIZE, (&mut extent as *mut CGSize).cast())
                    != 0
        };
        if !ok {
            return None;
        }
        frames.push(CGRect {
            origin,
            size: extent,
        });
    }
    Some(frames)
}

/// The mouse pointer's own level (`CGWindowLevelForKey(kCGCursorWindowLevelKey)`). The window
/// server lists the pointer as a small window there at times (it sat on a borrowed scroll's
/// point and refused it as "not the app's window" 3 of 3 times): it never takes input.
const CURSOR_LAYER: i64 = 2_147_483_630;

/// On-screen windows, front to back, without the pointer.
fn on_screen_windows() -> Vec<WindowInfo> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: CGWindowListCopyWindowInfo returns an array of
    // CFDictionary<CFString, CFType>, as documented by CoreGraphics.
    let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { list.cast_unchecked() };
    // SAFETY: reading immutable CoreGraphics globals.
    let (pid_key, alpha_key, bounds_key, layer_key) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowAlpha,
            kCGWindowBounds,
            kCGWindowLayer,
        )
    };

    let displays = display_bounds();
    let mut windows = Vec::with_capacity(list.len());
    for dict in list.iter() {
        let Some(pid) = number(&dict, pid_key).and_then(|n| n.as_i32()) else {
            continue;
        };
        if number(&dict, layer_key).and_then(|n| n.as_i64()) == Some(CURSOR_LAYER) {
            continue;
        }
        let alpha = number(&dict, alpha_key)
            .and_then(|n| n.as_f64())
            .unwrap_or(1.0);
        let Some(bounds_dict) = dict
            .get(bounds_key)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
        else {
            continue;
        };
        let mut rect = CGRect::default();
        // SAFETY: `bounds_dict` is a CGRect dictionary representation and
        // `rect` is a valid out pointer for the duration of the call.
        if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds_dict), &mut rect) } {
            continue;
        }
        windows.push(WindowInfo {
            pid,
            alpha,
            x: rect.origin.x,
            y: rect.origin.y,
            width: rect.size.width,
            height: rect.size.height,
            full_display: displays.contains(&rect),
        });
    }
    windows
}

/// Live macOS safety probe.
#[derive(Debug, Clone)]
pub struct MacSafetyProbe {
    ignore: HashSet<i32>,
}

impl MacSafetyProbe {
    /// Creates a probe that ignores windows of this process and of
    /// `overlay_pids` (e.g. Pi Bot's click-through agent overlay).
    pub fn new(overlay_pids: impl IntoIterator<Item = i32>) -> Self {
        let mut ignore: HashSet<i32> = overlay_pids.into_iter().collect();
        if let Ok(own) = i32::try_from(std::process::id()) {
            ignore.insert(own);
        }
        Self { ignore }
    }
}

impl SafetyProbe for MacSafetyProbe {
    fn window_owner_at(&self, at: Point) -> Option<i32> {
        let dock = dock_pid();
        owner_at(&on_screen_windows(), at, &self.ignore, dock, || {
            dock.and_then(dock_bar_frames)
        })
    }

    fn frontmost_pid(&self) -> Option<i32> {
        focused_app_pid()
    }

    fn secure_input_active(&self) -> bool {
        // SAFETY: argument-less Carbon query with no preconditions.
        let secure_event_input = unsafe { IsSecureEventInputEnabled() != 0 };
        secure_event_input || focus_is_secure()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roles() {
        assert!(is_secure_role(Some("AXSecureTextField"), None));
        assert!(is_secure_role(
            Some("AXTextField"),
            Some("AXSecureTextField")
        ));
        assert!(!is_secure_role(Some("AXTextField"), None));
        assert!(!is_secure_role(Some("AXTextArea"), Some("AXSearchField")));
        assert!(!is_secure_role(None, None));
    }

    fn win(pid: i32, alpha: f64, x: f64, width: f64) -> WindowInfo {
        WindowInfo {
            pid,
            alpha,
            x,
            y: 0.0,
            width,
            height: 100.0,
            full_display: false,
        }
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize { width, height },
        }
    }

    #[test]
    fn hit_test_picks_topmost_and_skips_ignored_and_transparent() {
        let windows = [
            win(9, 1.0, 0.0, 1000.0), // our overlay, covers everything
            win(7, 0.0, 0.0, 1000.0), // fully transparent
            win(1, 1.0, 0.0, 100.0),
            win(2, 1.0, 50.0, 200.0),
        ];
        let ignore: HashSet<i32> = [9].into_iter().collect();
        let at = |x: f64| Point { x, y: 10.0 };
        let hit = |x: f64| owner_at(&windows, at(x), &ignore, None, || None);
        assert_eq!(hit(10.0), Some(1));
        assert_eq!(hit(60.0), Some(1));
        assert_eq!(hit(150.0), Some(2));
        assert_eq!(hit(500.0), None);
        assert_eq!(hit(100.0), Some(2)); // right edge exclusive
    }

    #[test]
    fn dock_shell_only_covers_its_visible_bar() {
        const DOCK: i32 = 50;
        let shell = WindowInfo {
            pid: DOCK,
            alpha: 1.0,
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 800.0,
            full_display: true,
        };
        let app = WindowInfo {
            pid: 1,
            alpha: 1.0,
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 700.0,
            full_display: false,
        };
        let windows = [shell, app];
        let none = HashSet::new();
        let bar = || Some(vec![rect(100.0, 720.0, 800.0, 70.0)]);
        let pt = |x: f64, y: f64| Point { x, y };
        // Above the bar the shell is transparent: the app is on top.
        assert_eq!(
            owner_at(&windows, pt(500.0, 300.0), &none, Some(DOCK), bar),
            Some(1)
        );
        // Inside the visible bar the Dock covers the point.
        assert_eq!(
            owner_at(&windows, pt(500.0, 750.0), &none, Some(DOCK), bar),
            Some(DOCK)
        );
        // Hidden Dock (bar off-screen): nothing on screen is covered.
        let hidden = || Some(vec![rect(100.0, 800.0, 800.0, 70.0)]);
        assert_eq!(
            owner_at(&windows, pt(500.0, 300.0), &none, Some(DOCK), hidden),
            Some(1)
        );
        // Bar unreadable: fail closed.
        assert_eq!(
            owner_at(&windows, pt(500.0, 300.0), &none, Some(DOCK), || None),
            Some(DOCK)
        );
        // A full-display window of another app is never skipped.
        let other = [WindowInfo { pid: 9, ..shell }, app];
        assert_eq!(
            owner_at(&other, pt(500.0, 300.0), &none, Some(DOCK), bar),
            Some(9)
        );
        // A Dock window that is not full-display (e.g. a stack popup) covers as usual.
        let popup = [
            WindowInfo {
                full_display: false,
                ..shell
            },
            app,
        ];
        assert_eq!(
            owner_at(&popup, pt(500.0, 300.0), &none, Some(DOCK), bar),
            Some(DOCK)
        );
    }

    #[test]
    fn live_dock_bar_is_readable() {
        // Needs Accessibility; prints what the probe sees for manual checks.
        let pid = dock_pid();
        println!("dock pid {pid:?}, bar {:?}", pid.and_then(dock_bar_frames));
        let probe = MacSafetyProbe::new([]);
        for (x, y) in [(700.0, 930.0), (700.0, 880.0), (400.0, 300.0)] {
            println!(
                "owner at ({x}, {y}): {:?}",
                probe.window_owner_at(Point { x, y })
            );
        }
    }

    #[test]
    fn live_probe_answers_without_panicking() {
        let probe = MacSafetyProbe::new([]);
        let _ = probe.frontmost_pid();
        let _ = probe.secure_input_active();
        let _ = probe.window_owner_at(Point { x: 1.0, y: 1.0 });
    }
}
