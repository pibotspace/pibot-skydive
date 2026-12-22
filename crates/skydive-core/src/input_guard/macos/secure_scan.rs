//! Where an app window's password fields are, from the accessibility tree: the frames of every
//! `AXSecureTextField` (role or subrole) under the target window, and whether the walk saw the
//! whole window.
//!
//! A host uses this to tell a password field from a plain one before it types, including web
//! `<input type=password>`, which Safari's tree reports as a plain `AXTextField` with that
//! subrole. Pi Bot ran the same walk in its JXA helper; there, bridging each node through
//! osascript made a 100-node web page cost about 250 ms per action. The rules are the
//! helper's, unchanged, so the two can be swapped:
//!
//! - The window is matched by title first (Stage Manager reports a background window's frame as
//!   its side-strip thumbnail), then by frame among duplicate titles; an app with a single
//!   window is its own target. No unambiguous target: incomplete.
//! - Per node one batched read of role, subrole and children. Any AX failure other than
//!   "attribute unsupported" or "no value" makes the scan incomplete; so does a missing role,
//!   a subrole that is not a string, or children that are not an array.
//! - A password field contributes its frame and is not descended into. A password field
//!   without a readable frame makes the scan incomplete.
//! - The node budget and the time budget each end the walk as incomplete.
//!
//! An incomplete scan is no evidence that a field is not a password field: the caller must fail
//! closed (ask the OS about the focused element, or refuse).

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFArray, CFRetained, CFString, CFType, CGPoint, CGSize};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementCopyAttributeValue(
        element: &CFType,
        attribute: &CFString,
        value: *mut *mut CFType,
    ) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(
        element: &CFType,
        attributes: &CFArray,
        options: u32,
        values: *mut *mut CFArray,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: &CFType, timeout_seconds: f32) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetType(value: &CFType) -> u32;
    fn AXValueGetValue(value: &CFType, value_type: u32, out: *mut c_void) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFGetTypeID(cf: &CFType) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFEqual(a: &CFType, b: &CFType) -> u8;
}

const AX_SUCCESS: i32 = 0;
/// kAXErrorAttributeUnsupported and kAXErrorNoValue: the attribute is absent, not unreadable.
const AX_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const AX_NO_VALUE: i32 = -25212;
const AX_VALUE_CG_POINT: u32 = 1;
const AX_VALUE_CG_SIZE: u32 = 2;
const AX_VALUE_AX_ERROR: u32 = 5;
/// Frames within this many points count as the same window.
const SAME_FRAME_SLACK: f64 = 2.0;

/// A rectangle in global points (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Which of the app's windows to scan; `None` fields are not used to match.
#[derive(Debug, Clone, Default)]
pub struct WindowWant {
    pub title: Option<String>,
    pub bounds: Option<Frame>,
    /// The window server's id. When given, the window is found on any Space: `AXWindows` lists
    /// only the current Space's windows, so a window on another one (the person working in a
    /// full-screen app) was never scanned, and typing into it was refused as unverifiable.
    pub id: Option<u32>,
}

/// Where the time went, in milliseconds (the helper's fields).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScanTiming {
    pub window_ms: f64,
    pub attributes_ms: f64,
    pub queue_ms: f64,
}

/// The result of one scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SecureScan {
    pub frames: Vec<Frame>,
    /// Whether the walk covered the whole target window.
    pub complete: bool,
    pub timing: ScanTiming,
}

/// One value of a batched attribute read: the value, or the AX error in its place.
enum Field {
    Value(CFRetained<CFType>),
    Error(i32),
}

fn absent(code: i32) -> bool {
    code == AX_ATTRIBUTE_UNSUPPORTED || code == AX_NO_VALUE
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

pub(crate) fn attribute(element: &CFType, name: &'static str) -> Option<CFRetained<CFType>> {
    let attribute = CFString::from_static_str(name);
    let mut value: *mut CFType = ptr::null_mut();
    // SAFETY: `element` is a live AXUIElement and `value` a valid out pointer; on success the
    // value is returned +1, which `from_raw` takes over.
    let err = unsafe { AXUIElementCopyAttributeValue(element, &attribute, &mut value) };
    if err != AX_SUCCESS {
        return None;
    }
    NonNull::new(value).map(|v| unsafe { CFRetained::from_raw(v) })
}

pub(crate) fn string_of(value: &CFType) -> Option<String> {
    // SAFETY: CFGetTypeID accepts any CF object.
    if unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
        return None;
    }
    // SAFETY: the type id says it is a CFString.
    let s: &CFString = unsafe { &*(value as *const CFType).cast::<CFString>() };
    Some(s.to_string())
}

pub(crate) fn ax_value<T: Default>(value: &CFType, kind: u32) -> Option<T> {
    // SAFETY: CFGetTypeID / AXValueGetType accept any CF object of the right type id.
    if unsafe { CFGetTypeID(value) != AXValueGetTypeID() || AXValueGetType(value) != kind } {
        return None;
    }
    let mut out = T::default();
    // SAFETY: `out` is a valid buffer of the type `kind` names.
    let ok = unsafe { AXValueGetValue(value, kind, (&mut out as *mut T).cast()) } != 0;
    ok.then_some(out)
}

pub(crate) fn frame_of(element: &CFType) -> Option<Frame> {
    let position = attribute(element, "AXPosition")?;
    let size = attribute(element, "AXSize")?;
    let origin: CGPoint = ax_value(&position, AX_VALUE_CG_POINT)?;
    let size: CGSize = ax_value(&size, AX_VALUE_CG_SIZE)?;
    Some(Frame {
        x: origin.x,
        y: origin.y,
        width: size.width,
        height: size.height,
    })
}

fn same_frame(a: Frame, b: Frame) -> bool {
    (a.x - b.x).abs() <= SAME_FRAME_SLACK
        && (a.y - b.y).abs() <= SAME_FRAME_SLACK
        && (a.width - b.width).abs() <= SAME_FRAME_SLACK
        && (a.height - b.height).abs() <= SAME_FRAME_SLACK
}

/// The window(s) to walk, or `None` when no unambiguous target exists (see the module doc).
fn target_windows(
    list: Vec<CFRetained<CFType>>,
    want: Option<&WindowWant>,
) -> Option<Vec<CFRetained<CFType>>> {
    let Some(want) = want else {
        return Some(list);
    };
    let title = want.title.as_deref().map(str::trim).unwrap_or("");
    let by_title: Vec<usize> = if title.is_empty() {
        Vec::new()
    } else {
        (0..list.len())
            .filter(|&i| {
                attribute(&list[i], "AXTitle")
                    .and_then(|v| string_of(&v))
                    .is_some_and(|seen| seen.trim() == title)
            })
            .collect()
    };
    if by_title.len() == 1 {
        return Some(vec![list[by_title[0]].clone()]);
    }
    let pool: Vec<usize> = if by_title.is_empty() {
        (0..list.len()).collect()
    } else {
        by_title.clone()
    };
    let by_frame: Vec<usize> = match want.bounds {
        Some(bounds) => pool
            .into_iter()
            .filter(|&i| frame_of(&list[i]).is_some_and(|f| same_frame(f, bounds)))
            .collect(),
        None => Vec::new(),
    };
    if by_frame.len() == 1 {
        return Some(vec![list[by_frame[0]].clone()]);
    }
    if by_title.is_empty() && by_frame.is_empty() && list.len() == 1 {
        return Some(list);
    }
    None
}

/// The batched read of role, subrole and children; `None` when the read itself failed.
fn read_fields(element: &CFType, names: &CFArray) -> Option<[Field; 3]> {
    let mut out: *mut CFArray = ptr::null_mut();
    // SAFETY: `element` is a live AXUIElement, `names` an array of CFStrings and `out` a valid
    // out pointer; on success the array is returned +1. Options 0 puts per-attribute errors in
    // the array as AXValues of type kAXValueAXErrorType.
    let status = unsafe { AXUIElementCopyMultipleAttributeValues(element, names, 0, &mut out) };
    let values = NonNull::new(out).map(|v| unsafe { CFRetained::from_raw(v) })?;
    if status != AX_SUCCESS {
        return None;
    }
    // SAFETY: the values are CF objects.
    let values: &CFArray<CFType> = unsafe { values.cast_unchecked() };
    let field = |index: usize| -> Field {
        match values.get(index) {
            None => Field::Error(i32::MIN),
            Some(value) => match ax_value::<i32>(&value, AX_VALUE_AX_ERROR) {
                Some(code) => Field::Error(code),
                None => Field::Value(value),
            },
        }
    };
    Some([field(0), field(1), field(2)])
}

/// Scans window `want` of app `pid` (see the module doc). `max_nodes` bounds the nodes visited
/// and queued, `budget` the wall time.
pub fn secure_frames(
    pid: i32,
    want: Option<&WindowWant>,
    max_nodes: usize,
    budget: Duration,
) -> SecureScan {
    let started = Instant::now();
    let mut scan = SecureScan {
        complete: true,
        ..SecureScan::default()
    };
    let over = |started: Instant| started.elapsed() >= budget;
    let incomplete = |mut scan: SecureScan| {
        scan.complete = false;
        scan
    };
    // SAFETY: returns a +1 AXUIElement (or null), taken over by `from_raw`.
    let Some(app) = NonNull::new(unsafe { AXUIElementCreateApplication(pid) })
        .map(|v| unsafe { CFRetained::from_raw(v) })
    else {
        return incomplete(scan);
    };
    // One hung call must not outlast the whole scan.
    // SAFETY: `app` is a live AXUIElement.
    unsafe { AXUIElementSetMessagingTimeout(&app, budget.as_secs_f32().max(0.1)) };

    // A window named by id is found wherever it is (current Space or not); then the app's
    // window list is not needed.
    let by_id = want
        .and_then(|w| w.id)
        .and_then(|id| super::background::resolve_window(pid, id));
    // An app that cannot be asked for its windows is not one without password fields (the helper
    // only got this right when a window was named).
    let windows = if by_id.is_some() {
        None
    } else {
        let name = CFString::from_static_str("AXWindows");
        let mut value: *mut CFType = ptr::null_mut();
        // SAFETY: `app` is a live AXUIElement and `value` a valid out pointer; on success the
        // value is returned +1, which `from_raw` takes over.
        match unsafe { AXUIElementCopyAttributeValue(&app, &name, &mut value) } {
            AX_SUCCESS => NonNull::new(value).map(|v| unsafe { CFRetained::from_raw(v) }),
            AX_NO_VALUE => None,
            _ => {
                scan.timing.window_ms = ms(started);
                return incomplete(scan);
            }
        }
    };
    let mut list = Vec::new();
    if let Some(windows) = windows.and_then(|w| w.downcast::<CFArray>().ok()) {
        // SAFETY: AXWindows is an array of AXUIElements.
        let windows: &CFArray<CFType> = unsafe { windows.cast_unchecked() };
        for w in windows.iter() {
            if list.len() >= max_nodes || over(started) {
                scan.timing.window_ms = ms(started);
                return incomplete(scan);
            }
            list.push(w);
        }
    }
    let picked = match by_id {
        Some(window) => Some(vec![window]),
        None => target_windows(list, want),
    };
    scan.timing.window_ms = ms(started);
    let Some(picked) = picked else {
        return incomplete(scan);
    };

    let names = CFArray::from_retained_objects(&[
        CFString::from_static_str("AXRole"),
        CFString::from_static_str("AXSubrole"),
        CFString::from_static_str("AXChildren"),
    ]);
    // SAFETY: an array of CFStrings is an array of CF objects.
    let names: &CFArray = names.as_opaque();
    let mut queue: Vec<Option<CFRetained<CFType>>> = picked.into_iter().map(Some).collect();
    let mut cursor = 0;
    let mut visited = 0;
    while cursor < queue.len() {
        if visited >= max_nodes || over(started) {
            return incomplete(scan);
        }
        let Some(element) = queue[cursor].take() else {
            cursor += 1;
            continue;
        };
        cursor += 1;
        visited += 1;
        let at = Instant::now();
        let fields = read_fields(&element, names);
        scan.timing.attributes_ms += ms(at);
        let Some([role, subrole, children]) = fields else {
            scan.complete = false;
            continue;
        };
        let role = match role {
            Field::Value(v) => string_of(&v),
            Field::Error(_) => None,
        };
        let subrole = match subrole {
            Field::Value(v) => match string_of(&v) {
                Some(s) => Some(s),
                None => {
                    scan.complete = false;
                    None
                }
            },
            Field::Error(code) => {
                if !absent(code) {
                    scan.complete = false;
                }
                None
            }
        };
        if role.is_none() {
            scan.complete = false;
        }
        if role.as_deref() == Some("AXSecureTextField")
            || subrole.as_deref() == Some("AXSecureTextField")
        {
            let at = Instant::now();
            match frame_of(&element) {
                Some(f) if f.width > 0.0 && f.height > 0.0 => scan.frames.push(f),
                _ => scan.complete = false,
            }
            scan.timing.attributes_ms += ms(at);
            continue;
        }
        let at = Instant::now();
        match children {
            Field::Error(code) => {
                if !absent(code) {
                    scan.complete = false;
                }
            }
            Field::Value(kids) => {
                // SAFETY: CFGetTypeID accepts any CF object.
                if unsafe { CFGetTypeID(&kids) != CFArrayGetTypeID() } {
                    scan.complete = false;
                } else {
                    // SAFETY: the type id says it is an array; AXChildren holds AXUIElements.
                    let kids: &CFArray<CFType> =
                        unsafe { &*(&*kids as *const CFType).cast::<CFArray<CFType>>() };
                    for child in kids.iter() {
                        if queue.len() - cursor >= max_nodes || over(started) {
                            scan.timing.queue_ms += ms(at);
                            return incomplete(scan);
                        }
                        // SAFETY: both are live CF objects.
                        if unsafe { CFEqual(&child, &element) } == 0 {
                            queue.push(Some(child));
                        }
                    }
                }
            }
        }
        scan.timing.queue_ms += ms(at);
    }
    if over(started) {
        scan.complete = false;
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_within_two_points_match() {
        let a = Frame {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 200.0,
        };
        assert!(same_frame(a, Frame { x: 12.0, ..a }));
        assert!(!same_frame(a, Frame { width: 303.0, ..a }));
    }

    #[test]
    fn absent_attributes_are_not_failures() {
        assert!(absent(AX_ATTRIBUTE_UNSUPPORTED));
        assert!(absent(AX_NO_VALUE));
        assert!(!absent(-25204));
    }

    #[test]
    fn a_missing_app_is_an_incomplete_scan() {
        // No process has pid -1: nothing can be walked, so nothing can be certified.
        let scan = secure_frames(-1, None, 100, Duration::from_millis(200));
        assert!(!scan.complete);
        assert!(scan.frames.is_empty());
    }
}
