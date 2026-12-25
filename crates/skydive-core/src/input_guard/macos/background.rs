//! Background input (macOS): acting on one window of an app the person is not using, without
//! raising it, activating its app or moving the pointer.
//!
//! What reaches such a window was measured first (2026-12-21, the person working in a
//! full-screen terminal, the targets on another Space; Safari, an Electron Chromium, TextEdit,
//! VS Code):
//!
//! - Synthetic mouse events never did: posted to the app's process (CoreGraphics or SkyLight
//!   post-to-pid), with or without the window-under-pointer fields, clicks, drags and wheel
//!   events all vanished in Safari and Chromium. So did position-based accessibility
//!   (element at a screen point), which hit-tests the current Space only.
//! - Accessibility on the window's own elements did, with the front app and the pointer
//!   untouched: press (a button's click handler ran), show-menu (the page's contextmenu event),
//!   increment / decrement on sliders, scroll-to-visible on both axes, focus, and a value write
//!   after focus (Chromium also fired the page's `input` event). Setting a slider's value or a
//!   text's selected text did nothing; web pages expose no scroll bars.
//! - A window on another Space is missing from the app's window list. The app's focused or main
//!   window (TextEdit), or an element made from a remote token (Safari, Chromium) reaches it.
//! - Key events posted to the process reached the focused field in Cocoa apps (Safari,
//!   TextEdit) but not in Chromium; shortcuts and menu commands (Cmd+S, File > Save) did nothing
//!   in an inactive app: with no key window, their target resolves to nothing.
//! - VS Code exposed no editor to accessibility (8 elements), so it has no background path.
//! - Safari flattens a scrolling list without a role into the page: the box that clips it is
//!   not exposed, and its hidden items keep frames that ignore its scroll offset, so how far it
//!   scrolled cannot be seen. Such a scroll is refused (needs foreground) without touching
//!   anything; a list in an exposed container scrolls (Chromium exposes them).
//!
//! So a left click becomes press, or focus for a text field; a right click show-menu; a drag
//! on a slider increment / decrement steps to the point; a scroll makes the element that far
//! past the container's edge visible; typed text is spliced into the focused field's value at
//! its selection and read back. Return confirms when the field offers that, Backspace and
//! Delete are splices. Everything else (hover, double clicks, free drags, shortcuts) fails with
//! [`Error::NeedsForeground`], never with a silent success, so the host can borrow the
//! foreground for that one step.
//!
//! Safety: the target pid must be granted on every action, as in the foreground; an element in
//! or under a password field is refused (it is never pressed, focused or typed into); the
//! focused field must belong to the target window. Every step checks the background fuse.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFArray, CFBoolean, CFData, CFNumber, CFRetained, CFString, CFType};

use super::secure_scan::{attribute, ax_value, frame_of, string_of, Frame};
use super::sheets::clicked_in;
use crate::input_guard::meant::typed_over;
use crate::input_guard::{
    Action, Fuse, Injector, Meant, Modifiers, MouseButton, Point, PolicyHandle, Rect,
};
use crate::{Error, Result};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementSetAttributeValue(element: &CFType, attribute: &CFString, value: &CFType) -> i32;
    fn AXUIElementPerformAction(element: &CFType, action: &CFString) -> i32;
    fn AXUIElementCopyActionNames(element: &CFType, names: *mut *mut CFArray) -> i32;
    fn AXUIElementSetMessagingTimeout(element: &CFType, timeout_seconds: f32) -> i32;
    fn AXValueCreate(value_type: u32, value: *const c_void) -> *mut CFType;
    /// Private: the window server id of an accessibility window element.
    fn _AXUIElementGetWindow(element: &CFType, window: *mut u32) -> i32;
    /// Private: an element from its remote token (process id, a fixed marker, element id).
    fn _AXUIElementCreateWithRemoteToken(token: &CFData) -> *mut CFType;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFGetTypeID(cf: &CFType) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
}

const AX_SUCCESS: i32 = 0;
const AX_VALUE_CF_RANGE: u32 = 4;
/// Element ids tried when a window is reachable only through a remote token, and the time
/// that search may take. Safari's window was id 844, Chromium's 42.
const TOKEN_IDS: u64 = 4096;
const TOKEN_BUDGET: Duration = Duration::from_millis(500);
/// Bounds of one hit-test or scroll search through a window's tree.
const WALK_NODES: usize = 6000;
const WALK_BUDGET: Duration = Duration::from_millis(400);
/// One wheel line, in points (Safari and Chromium scrolled ~40 pt per line).
const LINE: f64 = 40.0;
/// How far up from the hit element a press, menu or text field is looked for.
const ANCESTORS: usize = 6;
/// Slider steps per drag at most, and the pause between reads of the stepped value.
const SLIDER_STEPS: usize = 400;
const SLIDER_SETTLE: Duration = Duration::from_millis(5);
/// How much of an item must lie inside its container to count as shown, in points.
const MIN_SHOWN: f64 = 2.0;
/// How long a freshly woken Chromium tree drops presses (see `wake_tree`).
const TREE_WAKE: Duration = Duration::from_millis(2500);
/// How long an effect (a scrolled element, a written value) may take to show.
const VERIFY_WITHIN: Duration = Duration::from_millis(400);

const TEXT_ROLES: [&str; 4] = ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"];
/// Roles whose press is a click. Chromium offers press on nearly every element (a button's
/// text too, where it clicks nothing), so a control in the lineage wins over the first press.
const CONTROL_ROLES: [&str; 10] = [
    "AXButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXPopUpButton",
    "AXMenuButton",
    "AXMenuItem",
    "AXDisclosureTriangle",
    "AXTab",
    "AXCell",
];

/// `CFRange`, as accessibility stores a selection.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct CfRange {
    location: isize,
    length: isize,
}

type Ax = CFRetained<CFType>;

fn retained(raw: *mut CFType) -> Option<Ax> {
    // SAFETY: the callers pass a +1 reference (a Create or Copy result) or null.
    NonNull::new(raw).map(|v| unsafe { CFRetained::from_raw(v) })
}

fn retain(element: &CFType) -> Ax {
    // SAFETY: retaining a borrowed live CF object.
    unsafe { CFRetained::retain(NonNull::from(element)) }
}

pub(crate) fn application(pid: i32) -> Option<Ax> {
    // SAFETY: plain constructor; the element comes back +1.
    let app = retained(unsafe { AXUIElementCreateApplication(pid) })?;
    // SAFETY: a live element. A hung app must not stall the batch.
    unsafe { AXUIElementSetMessagingTimeout(&app, 1.0) };
    Some(app)
}

fn text(element: &CFType, name: &'static str) -> Option<String> {
    attribute(element, name).and_then(|v| string_of(&v))
}

pub(super) fn role(element: &CFType) -> String {
    text(element, "AXRole").unwrap_or_default()
}

fn number(element: &CFType, name: &'static str) -> Option<f64> {
    let value = attribute(element, name)?;
    // SAFETY: CFGetTypeID accepts any CF object.
    if unsafe { CFGetTypeID(&value) != CFNumberGetTypeID() } {
        return None;
    }
    // SAFETY: the type id says it is a CFNumber.
    let n: &CFNumber = unsafe { &*(&*value as *const CFType).cast::<CFNumber>() };
    n.as_f64()
}

/// A boolean attribute; Chromium answers with a number.
fn flag(element: &CFType, name: &'static str) -> Option<bool> {
    let value = attribute(element, name)?;
    if let Ok(b) = value.clone().downcast::<CFBoolean>() {
        return Some(b.as_bool());
    }
    number(element, name).map(|n| n != 0.0)
}

/// Asks Chromium and Electron to build their accessibility tree (apps that do not know the
/// attribute refuse it, which changes nothing). When that switches it on, the tree shows at
/// once but for about two seconds every press returns success and does nothing (measured on
/// an Electron page, 2.0-2.1 s, whether the app had just started or not): wait that out, once
/// per app process. [`release_trees`] switches it off again: left on, a large app keeps
/// rebuilding its tree for as long as it runs.
fn wake_tree(pid: i32, app: &CFType) {
    {
        let mut woken = WOKEN.lock().unwrap_or_else(|e| e.into_inner());
        if woken.contains(&pid) || flag(app, "AXManualAccessibility") == Some(true) {
            return;
        }
        woken.push(pid);
    }
    if set(app, "AXManualAccessibility", CFBoolean::new(true)).is_ok() {
        thread::sleep(TREE_WAKE);
    }
}

/// Processes whose tree this process switched on. Electron does not read the attribute back.
static WOKEN: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

/// Switches off the accessibility trees `wake_tree` switched on, except in an app that a screen
/// reader is using. Call it when the agent stops working; the next use wakes them again.
pub fn release_trees() {
    let woken = std::mem::take(&mut *WOKEN.lock().unwrap_or_else(|e| e.into_inner()));
    for pid in woken {
        let Some(app) = application(pid) else {
            continue;
        };
        if flag(&app, "AXEnhancedUserInterface") != Some(true) {
            let _ = set(&app, "AXManualAccessibility", CFBoolean::new(false));
        }
    }
}

pub(super) fn list(element: &CFType, name: &'static str) -> Vec<Ax> {
    list_told(element, name).unwrap_or_default()
}

/// The same; `None` when the element does not tell.
pub(super) fn list_told(element: &CFType, name: &'static str) -> Option<Vec<Ax>> {
    let value = attribute(element, name)?;
    // SAFETY: CFGetTypeID accepts any CF object.
    if unsafe { CFGetTypeID(&value) != CFArrayGetTypeID() } {
        return None;
    }
    // SAFETY: the type id says it is an array of CF objects.
    let array: &CFArray<CFType> = unsafe { &*(&*value as *const CFType).cast::<CFArray<CFType>>() };
    Some(array.to_vec())
}

fn actions(element: &CFType) -> Vec<String> {
    let mut out: *mut CFArray = ptr::null_mut();
    // SAFETY: a live element and a valid out pointer; the array comes back +1.
    if unsafe { AXUIElementCopyActionNames(element, &mut out) } != AX_SUCCESS {
        return Vec::new();
    }
    let Some(names) = NonNull::new(out).map(|v| unsafe { CFRetained::from_raw(v) }) else {
        return Vec::new();
    };
    // SAFETY: action names are CF objects (strings).
    let names: &CFArray<CFType> = unsafe { names.cast_unchecked() };
    names.to_vec().iter().filter_map(|n| string_of(n)).collect()
}

fn has_action(element: &CFType, action: &str) -> bool {
    actions(element).iter().any(|a| a == action)
}

pub(crate) fn perform(element: &CFType, action: &'static str) -> Result<()> {
    // SAFETY: a live element and a CFString action name.
    let err = unsafe { AXUIElementPerformAction(element, &CFString::from_static_str(action)) };
    if err == AX_SUCCESS {
        Ok(())
    } else {
        Err(Error::InjectionFailed(format!("{action} failed ({err})")))
    }
}

pub(crate) fn set(element: &CFType, name: &'static str, value: &CFType) -> Result<()> {
    // SAFETY: a live element, a CFString attribute name and a CF value.
    let err =
        unsafe { AXUIElementSetAttributeValue(element, &CFString::from_static_str(name), value) };
    if err == AX_SUCCESS {
        Ok(())
    } else {
        Err(Error::InjectionFailed(format!(
            "setting {name} failed ({err})"
        )))
    }
}

pub(crate) fn window_id(element: &CFType) -> Option<u32> {
    let mut id = 0u32;
    // SAFETY: a live element and a valid out pointer.
    let err = unsafe { _AXUIElementGetWindow(element, &mut id) };
    (err == AX_SUCCESS && id != 0).then_some(id)
}

fn is_secure(element: &CFType) -> bool {
    role(element) == "AXSecureTextField"
        || text(element, "AXSubrole").as_deref() == Some("AXSecureTextField")
}

/// The element and up to `depth` of its ancestors, the element first.
fn lineage(element: &CFType, depth: usize) -> Vec<Ax> {
    let mut out = Vec::new();
    let mut current = Some(retain(element));
    while let Some(e) = current {
        if out.len() > depth {
            break;
        }
        current = attribute(&e, "AXParent");
        out.push(e);
    }
    out
}

fn near_secure(element: &CFType) -> bool {
    lineage(element, 4).iter().any(|e| is_secure(e))
}

fn contains(f: Frame, p: Point) -> bool {
    p.x >= f.x && p.x < f.x + f.width && p.y >= f.y && p.y < f.y + f.height
}

/// Whether window `window` of app `pid` is on the current Space: the app's window list holds
/// only those.
pub(crate) fn on_current_space(pid: i32, window: u32) -> bool {
    application(pid).is_some_and(|app| {
        list(&app, "AXWindows")
            .iter()
            .any(|w| window_id(w) == Some(window))
    })
}

/// The window `window` of app `pid`, wherever it is (the three ways in the module doc).
pub fn resolve_window(pid: i32, window: u32) -> Option<CFRetained<CFType>> {
    let app = application(pid)?;
    wake_tree(pid, &app);
    if let Some(w) = list(&app, "AXWindows")
        .into_iter()
        .find(|w| window_id(w) == Some(window))
    {
        return Some(w);
    }
    for name in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(w) = attribute(&app, name).filter(|w| window_id(w) == Some(window)) {
            return Some(w);
        }
    }
    token_windows(pid, |w| window_id(w) == Some(window))
        .into_iter()
        .next()
}

/// One window of a background app, as [`background_windows`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub frame: Option<Frame>,
    /// The frame of the window's web content, when it shows a page: where page coordinates
    /// start on screen.
    pub content: Option<Frame>,
}

/// Every window of app `pid` that accessibility reaches, on any Space.
pub fn background_windows(pid: i32) -> Vec<WindowInfo> {
    let Some(app) = application(pid) else {
        return Vec::new();
    };
    wake_tree(pid, &app);
    let mut found: Vec<Ax> = list(&app, "AXWindows");
    for name in ["AXFocusedWindow", "AXMainWindow"] {
        found.extend(attribute(&app, name));
    }
    found.extend(token_windows(pid, |_| true));
    let mut out: Vec<WindowInfo> = Vec::new();
    for w in found {
        let Some(id) = window_id(&w) else { continue };
        if out.iter().any(|o| o.id == id) {
            continue;
        }
        let content = framed_descendants(&w)
            .into_iter()
            .find(|(e, _, _)| role(e) == "AXWebArea")
            .map(|(_, f, _)| f);
        out.push(WindowInfo {
            id,
            title: text(&w, "AXTitle").unwrap_or_default(),
            frame: frame_of(&w),
            content,
        });
    }
    out
}

/// Windows of app `pid` made from remote tokens that pass `keep`, within the token budget.
fn token_windows(pid: i32, keep: impl Fn(&CFType) -> bool) -> Vec<Ax> {
    let mut out = Vec::new();
    let started = Instant::now();
    for id in 0..TOKEN_IDS {
        if started.elapsed() > TOKEN_BUDGET {
            break;
        }
        let mut token = [0u8; 20];
        token[0..4].copy_from_slice(&pid.to_le_bytes());
        token[8..12].copy_from_slice(&0x636f_636f_u32.to_le_bytes());
        token[12..20].copy_from_slice(&id.to_le_bytes());
        let data = CFData::from_bytes(&token);
        // SAFETY: a CFData token; the element comes back +1 or null.
        let Some(element) = retained(unsafe { _AXUIElementCreateWithRemoteToken(&data) }) else {
            continue;
        };
        if role(&element) == "AXWindow" && keep(&element) {
            out.push(element);
        }
    }
    out
}

/// The deepest element of `window` whose frame holds `at`. Subtrees whose frame misses the
/// point are skipped; elements without a frame are looked into.
fn element_at(window: &CFType, at: Point) -> Option<Ax> {
    let started = Instant::now();
    let mut best: Option<(usize, Ax)> = None;
    let mut stack = vec![(0usize, retain(window))];
    let mut visited = 0;
    while let Some((depth, element)) = stack.pop() {
        visited += 1;
        if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        match frame_of(&element) {
            Some(f) if !contains(f, at) => continue,
            Some(_) if best.as_ref().is_none_or(|(d, _)| depth >= *d) => {
                best = Some((depth, element.clone()));
            }
            _ => {}
        }
        for child in list(&element, "AXChildren") {
            stack.push((depth + 1, child));
        }
    }
    best.map(|(_, e)| e)
}

/// Every descendant of `root` with a frame, in tree order (depth first) within the walk
/// bounds, with whether it is a leaf.
fn framed_descendants(root: &CFType) -> Vec<(Ax, Frame, bool)> {
    let started = Instant::now();
    let mut out = Vec::new();
    let mut stack: Vec<Ax> = list(root, "AXChildren").into_iter().rev().collect();
    while let Some(element) = stack.pop() {
        if out.len() > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        let children = list(&element, "AXChildren");
        if let Some(f) = frame_of(&element) {
            out.push((element, f, children.is_empty()));
        }
        stack.extend(children.into_iter().rev());
    }
    out
}

/// Which of `items` (frame, is a leaf; in tree order) to make visible so that about `lines`
/// wheel lines of the content of `container` scroll into view along one axis; positive moves
/// toward the end. `None`: nothing lies past that edge.
///
/// Positions, not geometry: Chromium reports elements scrolled out of view as 0 x 0 at the
/// container's far corner, as 1 pt slivers on its near edge, or clipped to the page instead of
/// the container (all measured), so how far away a hidden item is shows only in its place in
/// the tree. The pitch between items comes from the visible ones.
fn scroll_mark(
    container: Frame,
    items: &[(Frame, bool)],
    vertical: bool,
    lines: i32,
) -> Option<usize> {
    let (start, end) = if vertical {
        (container.y, container.y + container.height)
    } else {
        (container.x, container.x + container.width)
    };
    let span = |f: &Frame| {
        if vertical {
            (f.y, f.y + f.height)
        } else {
            (f.x, f.x + f.width)
        }
    };
    let leaves: Vec<(usize, Frame)> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, leaf))| *leaf)
        .map(|(i, (f, _))| (i, *f))
        .collect();
    let shown: Vec<usize> = (0..leaves.len())
        .filter(|&k| {
            let f = leaves[k].1;
            let (a, b) = span(&f);
            f.width > 0.0 && f.height > 0.0 && b.min(end) - a.max(start) >= MIN_SHOWN
        })
        .collect();
    let (&first, &last) = (shown.first()?, shown.last()?);
    // Rows, not leaves: a form row is a label and a field a few points apart, and counting
    // those as two items made the pitch 4 pt and a 5-line scroll jump 25 rows (measured).
    let mut row_starts: Vec<f64> = Vec::new();
    let mut starts: Vec<(f64, f64)> = shown.iter().map(|&k| span(&leaves[k].1)).collect();
    starts.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (a, b) in starts {
        let same_row = row_starts
            .last()
            .is_some_and(|&top| a - top < ((b - a) / 2.0).max(MIN_SHOWN));
        if !same_row {
            row_starts.push(a);
        }
    }
    let mut gaps: Vec<f64> = row_starts.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let pitch = gaps
        .get(gaps.len() / 2)
        .copied()
        .unwrap_or_else(|| {
            let (a, b) = span(&leaves[first].1);
            b - a
        })
        .max(1.0);
    let per_row = shown.len() as f64 / row_starts.len().max(1) as f64;
    // Chromium centres a hidden element it scrolls to, which adds about half the container to
    // the move (5 lines moved a page 575 pt instead of 200); asking for that much less keeps a
    // scroll from skipping past content. An engine that scrolls the least instead then moves
    // less than asked, never more.
    let wanted = f64::from(lines.unsigned_abs()) * LINE - (end - start) / 2.0;
    let rows = (wanted / pitch).ceil().max(1.0);
    let steps = ((rows * per_row).ceil() as usize).max(1);
    let k = if lines > 0 {
        if last + 1 >= leaves.len() {
            return None;
        }
        (last + steps).min(leaves.len() - 1)
    } else {
        if first == 0 {
            return None;
        }
        first.saturating_sub(steps)
    };
    Some(leaves[k].0)
}

/// `value` with UTF-16 `range` (start, length) replaced by `insert`, and the caret after it.
fn splice(value: &str, range: (usize, usize), insert: &str) -> (String, usize) {
    let units: Vec<u16> = value.encode_utf16().collect();
    let start = range.0.min(units.len());
    let end = range.0.saturating_add(range.1).min(units.len()).max(start);
    let added: Vec<u16> = insert.encode_utf16().collect();
    let mut out = units[..start].to_vec();
    out.extend_from_slice(&added);
    out.extend_from_slice(&units[end..]);
    (String::from_utf16_lossy(&out), start + added.len())
}

/// The range an edit replaces: the selection, or with none, `back` units before the caret and
/// `forward` units after it.
fn edit_range(
    selected: (usize, usize),
    length: usize,
    back: usize,
    forward: usize,
) -> (usize, usize) {
    if selected.1 > 0 {
        return selected;
    }
    let caret = selected.0.min(length);
    let start = caret.saturating_sub(back);
    (start, caret - start + forward.min(length - caret))
}

/// Background injector for one window of one app; see the module doc.
pub struct BackgroundInjector {
    pid: i32,
    window_id: u32,
    fuse: Fuse,
    policy: PolicyHandle,
    window: Option<Ax>,
    /// The field the last click focused: an app that is not active reports no focused element.
    focus: Option<Ax>,
    /// Until the first keys went out: a field may grow with its text.
    meant: Option<Meant>,
    /// Whether text goes over a selection, by the host's word.
    replace: Option<bool>,
}

impl std::fmt::Debug for BackgroundInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundInjector")
            .field("pid", &self.pid)
            .field("window_id", &self.window_id)
            .finish()
    }
}

/// The selection of a field, as UTF-16 (start, length).
fn selected_range(field: &Ax) -> Option<(usize, usize)> {
    attribute(field, "AXSelectedTextRange")
        .and_then(|v| ax_value::<CfRange>(&v, AX_VALUE_CF_RANGE))
        .map(|r| (r.location.max(0) as usize, r.length.max(0) as usize))
}

/// Puts the caret there. A courtesy: the value of the field is what counts.
fn place_caret(field: &Ax, at: usize) {
    let caret = CfRange {
        location: at as isize,
        length: 0,
    };
    // SAFETY: a CFRange for an AXValue of the CFRange type; the value comes back +1.
    let range =
        retained(unsafe { AXValueCreate(AX_VALUE_CF_RANGE, (&caret as *const CfRange).cast()) });
    if let Some(range) = range {
        let _ = set(field, "AXSelectedTextRange", &range);
    }
}

impl BackgroundInjector {
    /// An injector for window `window_id` of app `pid`, stopped by `fuse`, allowed by `policy`.
    pub fn new(pid: i32, window_id: u32, fuse: Fuse, policy: PolicyHandle) -> Self {
        Self {
            pid,
            window_id,
            fuse,
            policy,
            window: None,
            focus: None,
            meant: None,
            replace: None,
        }
    }

    /// Has a click, and the first keys of the batch, refused unless they go to this element.
    pub fn meaning(mut self, meant: Option<Meant>) -> Self {
        self.replace = meant.as_ref().and_then(|m| m.replace);
        self.meant = meant;
        self
    }

    /// Refuses a field or a control unless it is or lies in the element the host means. One that
    /// tells no place cannot be compared and passes.
    fn proven(&self, field: &CFType, secure: bool) -> Result<()> {
        let rect = |e: &Ax| {
            frame_of(e).map(|f| Rect {
                x: f.x,
                y: f.y,
                width: f.width,
                height: f.height,
            })
        };
        match &self.meant {
            Some(meant) if frame_of(field).is_some() => {
                let around: Vec<Rect> = lineage(field, ANCESTORS).iter().filter_map(rect).collect();
                meant.check(&around, secure)
            }
            _ => Ok(()),
        }
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    fn window(&mut self) -> Result<Ax> {
        if let Some(w) = &self.window {
            if window_id(w) == Some(self.window_id) {
                return Ok(w.clone());
            }
        }
        let w = resolve_window(self.pid, self.window_id).ok_or_else(|| {
            Error::NeedsForeground(format!(
                "window {} of pid {} is not reachable through accessibility",
                self.window_id, self.pid
            ))
        })?;
        self.window = Some(w.clone());
        Ok(w)
    }

    fn hit(&mut self, at: Point) -> Result<Ax> {
        let window = self.window()?;
        // The deepest element at a point can be one of the document, under the sheet drawn there.
        let window = clicked_in(self.pid, window, |sheet| {
            frame_of(sheet).is_some_and(|f| contains(f, at))
        })
        .ok_or_else(|| {
            Error::NeedsForeground("a sheet on the window takes the clicks".to_string())
        })?;
        let element = element_at(&window, at)
            .ok_or_else(|| Error::NeedsForeground(format!("no element at ({}, {})", at.x, at.y)))?;
        if near_secure(&element) {
            // A password field that only lies where another one was meant says nothing about that.
            self.proven(&element, true)?;
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        Ok(element)
    }

    fn click(&mut self, at: Point) -> Result<()> {
        let element = self.hit(at)?;
        let line = lineage(&element, ANCESTORS);
        if let Some(field) = line.iter().find(|e| TEXT_ROLES.contains(&role(e).as_str())) {
            self.proven(field, false)?;
            set(field, "AXFocused", CFBoolean::new(true))?;
            if self.replace != Some(true) {
                // As a real click ends it. If the field keeps it, the edit minds what the host said.
                if let Some((at, n)) = selected_range(field).filter(|(_, n)| *n > 0) {
                    place_caret(field, at + n);
                }
            }
            self.focus = Some(field.clone());
            return Ok(());
        }
        self.proven(&element, false)?;
        let target = line
            .iter()
            .find(|e| CONTROL_ROLES.contains(&role(e).as_str()) && has_action(e, "AXPress"))
            .ok_or_else(|| Error::NeedsForeground("no control to press there".to_string()))?;
        perform(target, "AXPress")
    }

    fn menu(&mut self, at: Point) -> Result<()> {
        let element = self.hit(at)?;
        self.proven(&element, false)?;
        let target = lineage(&element, ANCESTORS)
            .into_iter()
            .find(|e| has_action(e, "AXShowMenu"))
            .ok_or_else(|| Error::NeedsForeground("no menu there".to_string()))?;
        perform(&target, "AXShowMenu")
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<()> {
        let element = self.hit(from)?;
        let slider = lineage(&element, 2)
            .into_iter()
            .find(|e| role(e) == "AXSlider")
            .ok_or_else(|| {
                Error::NeedsForeground("only sliders can be dragged in the background".to_string())
            })?;
        let (Some(f), Some(min), Some(max)) = (
            frame_of(&slider),
            number(&slider, "AXMinValue"),
            number(&slider, "AXMaxValue"),
        ) else {
            return Err(Error::NeedsForeground(
                "the slider has no frame or range".to_string(),
            ));
        };
        let fraction = if f.width >= f.height {
            (to.x - f.x) / f.width
        } else {
            1.0 - (to.y - f.y) / f.height
        };
        let target = min + (max - min) * fraction.clamp(0.0, 1.0);
        let mut value = number(&slider, "AXValue").unwrap_or(min);
        let mut step = 0.0_f64;
        for _ in 0..SLIDER_STEPS {
            if self.tripped() {
                return Ok(());
            }
            let up = value < target;
            let reached = step > 0.0 && ((target - value).abs() <= step / 2.0);
            if reached || (target - value).abs() < f64::EPSILON {
                break;
            }
            perform(&slider, if up { "AXIncrement" } else { "AXDecrement" })?;
            let before = value;
            let settle = Instant::now();
            while settle.elapsed() < VERIFY_WITHIN {
                thread::sleep(SLIDER_SETTLE);
                value = number(&slider, "AXValue").unwrap_or(value);
                if value != before {
                    break;
                }
            }
            if value == before {
                break;
            }
            step = (value - before).abs();
            if (up && value >= target) || (!up && value <= target) {
                break;
            }
        }
        if (value - target).abs() <= step.max(f64::EPSILON) {
            Ok(())
        } else {
            Err(Error::InjectionFailed(format!(
                "the slider stopped at {value}, wanted {target:.1}"
            )))
        }
    }

    fn scroll(&mut self, at: Point, dx: i32, dy: i32) -> Result<()> {
        let element = self.hit(at)?;
        for (vertical, lines) in [(true, dy), (false, dx)] {
            if lines == 0 || self.tripped() {
                continue;
            }
            let mut moved = false;
            for container in lineage(&element, 15) {
                let Some(cf) = frame_of(&container) else {
                    continue;
                };
                let items = framed_descendants(&container);
                let frames: Vec<(Frame, bool)> = items.iter().map(|(_, f, l)| (*f, *l)).collect();
                let Some(i) = scroll_mark(cf, &frames, vertical, lines) else {
                    continue;
                };
                let (mark, before, _) = &items[i];
                perform(mark, "AXScrollToVisible")?;
                let started = Instant::now();
                while started.elapsed() < VERIFY_WITHIN && !moved {
                    moved = frame_of(mark).is_some_and(|f| f != *before);
                    thread::sleep(Duration::from_millis(15));
                }
                if moved {
                    break;
                }
            }
            if !moved {
                let way = match (vertical, lines > 0) {
                    (true, true) => "down",
                    (true, false) => "up",
                    (false, true) => "right",
                    (false, false) => "left",
                };
                return Err(Error::NeedsForeground(format!(
                    "nothing to scroll {way} there"
                )));
            }
        }
        Ok(())
    }

    /// The app's focused element, which must be a non-password element of the target window.
    fn focused_field(&mut self) -> Result<Ax> {
        let window = self.window()?;
        let app = application(self.pid)
            .ok_or_else(|| Error::InjectionFailed("no application element".to_string()))?;
        // An app that is not active often reports no focused element: then the field the last
        // click focused, if it still says it has the focus.
        let field = attribute(&app, "AXFocusedUIElement")
            .or_else(|| {
                self.focus
                    .clone()
                    .filter(|f| flag(f, "AXFocused") == Some(true))
            })
            .or_else(|| {
                framed_descendants(&window)
                    .into_iter()
                    .map(|(e, _, _)| e)
                    .find(|e| {
                        TEXT_ROLES.contains(&role(e).as_str()) && flag(e, "AXFocused") == Some(true)
                    })
            })
            .ok_or_else(|| Error::NeedsForeground("nothing has the keyboard focus".to_string()))?;
        let owner = attribute(&field, "AXWindow").and_then(|w| window_id(&w));
        if owner.is_none() || owner != window_id(&window) {
            return Err(Error::NeedsForeground(
                "the keyboard focus is not in the target window".to_string(),
            ));
        }
        if near_secure(&field) {
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        // The app names what has its focus, which a click on another field need not have moved.
        // The clicked one is proven already, and may have moved or grown as it got the focus; so
        // is one inside it.
        let clicked = |f: &Ax| lineage(&field, ANCESTORS).contains(f);
        if !self.focus.as_ref().is_some_and(clicked) {
            self.proven(&field, false)?;
        }
        self.meant = None;
        Ok(field)
    }

    /// Replaces the focused field's selection (with none: `back` UTF-16 units before the caret
    /// and `forward` after it) with `insert`, then reads the value back.
    fn edit(&mut self, insert: &str, back: usize, forward: usize) -> Result<()> {
        let field = self.focused_field()?;
        let value = text(&field, "AXValue").ok_or_else(|| {
            Error::NeedsForeground("the focused element takes no text".to_string())
        })?;
        let length = value.encode_utf16().count();
        let selected = typed_over(selected_range(&field).unwrap_or((length, 0)), self.replace);
        let (new, caret) = splice(&value, edit_range(selected, length, back, forward), insert);
        if self.tripped() {
            return Ok(());
        }
        set(&field, "AXValue", &CFString::from_str(&new))?;
        place_caret(&field, caret);
        let started = Instant::now();
        loop {
            if text(&field, "AXValue").as_deref() == Some(new.as_str()) {
                return Ok(());
            }
            if started.elapsed() > VERIFY_WITHIN {
                return Err(Error::InjectionFailed(
                    "the field did not take the text".to_string(),
                ));
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn key(&mut self, key: &str, modifiers: Modifiers) -> Result<()> {
        if modifiers != Modifiers::default() {
            return Err(Error::NeedsForeground(
                "shortcuts do nothing in an app that is not in front".to_string(),
            ));
        }
        match key {
            "Enter" | "Return" => {
                let field = self.focused_field()?;
                if has_action(&field, "AXConfirm") {
                    perform(&field, "AXConfirm")
                } else {
                    Err(Error::NeedsForeground(
                        "Return in this field needs the foreground".to_string(),
                    ))
                }
            }
            "Backspace" => self.edit("", 1, 0),
            "Delete" => self.edit("", 0, 1),
            _ => Err(Error::NeedsForeground(format!(
                "the key {key} needs the foreground"
            ))),
        }
    }
}

impl Injector for BackgroundInjector {
    fn inject(&mut self, action: &Action) -> Result<()> {
        if !self.policy.snapshot().allows(self.pid) {
            return Err(Error::PolicyDenied(format!("pid {} not granted", self.pid)));
        }
        if self.tripped() {
            return Ok(());
        }
        match action {
            Action::MoveTo(_) => Err(Error::NeedsForeground(
                "hovering needs the pointer".to_string(),
            )),
            Action::Click {
                at,
                button: MouseButton::Left,
                count: 1,
            } => self.click(*at),
            Action::Click {
                at,
                button: MouseButton::Right,
                count: 1,
            } => self.menu(*at),
            Action::Click { button, count, .. } => Err(Error::NeedsForeground(format!(
                "a {button:?} click x{count} needs the foreground"
            ))),
            Action::Drag {
                from,
                to,
                button: MouseButton::Left,
            } => self.drag(*from, *to),
            Action::Drag { .. } => Err(Error::NeedsForeground(
                "this drag needs the foreground".to_string(),
            )),
            Action::Scroll { at, dx, dy } => self.scroll(*at, *dx, *dy),
            Action::Key { key, modifiers } => self.key(key, *modifiers),
            Action::TypeText(t) => self.edit(t, 0, 0),
            Action::Wait(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: f64, y: f64, w: f64, h: f64) -> Frame {
        Frame {
            x,
            y,
            width: w,
            height: h,
        }
    }

    /// 20 rows of 40 pt in tree order, as Chromium reports them in a 100 pt tall list
    /// scrolled `scrolled` pt: rows below the view are 0 x 0 at the list's far corner, rows
    /// above it 1 pt slivers on its top edge.
    fn clipped_rows(list: Frame, scrolled: f64) -> Vec<(Frame, bool)> {
        (0..20)
            .map(|i| {
                let top = list.y + f64::from(i) * 40.0 - scrolled;
                let (a, b) = (top.max(list.y), (top + 40.0).min(list.y + list.height));
                let f = if b > a {
                    f(list.x, a, list.width, b - a)
                } else if top < list.y {
                    f(list.x, list.y, list.width, 1.0)
                } else {
                    f(list.x + list.width, list.y + list.height, 0.0, 0.0)
                };
                (f, true)
            })
            .collect()
    }

    #[test]
    fn splice_inserts_replaces_and_deletes() {
        assert_eq!(
            splice("hello", (5, 0), " you"),
            ("hello you".to_string(), 9)
        );
        assert_eq!(splice("hello", (0, 5), "new"), ("new".to_string(), 3));
        assert_eq!(splice("abc", (2, 1), ""), ("ab".to_string(), 2));
        // UTF-16 units: the emoji is two.
        assert_eq!(splice("a😀b", (1, 2), ""), ("ab".to_string(), 1));
        assert_eq!(splice("中文", (9, 0), "!"), ("中文!".to_string(), 3));
    }

    #[test]
    fn edit_range_uses_the_selection_or_the_caret() {
        assert_eq!(edit_range((2, 3), 10, 1, 0), (2, 3));
        assert_eq!(edit_range((5, 0), 10, 1, 0), (4, 1));
        assert_eq!(edit_range((0, 0), 10, 1, 0), (0, 0));
        assert_eq!(edit_range((10, 0), 10, 0, 1), (10, 0));
        assert_eq!(edit_range((3, 0), 10, 0, 1), (3, 1));
        assert_eq!(edit_range((50, 0), 10, 0, 0), (10, 0));
    }

    #[test]
    fn scroll_mark_counts_items_past_the_last_visible_one() {
        let list = f(0.0, 0.0, 300.0, 100.0);
        // Rows 0, 1 and the top half of 2 show. 2 lines (80 pt) less half the list (centring)
        // is 30 pt: one row past row 2.
        let rows = clipped_rows(list, 0.0);
        assert_eq!(scroll_mark(list, &rows, true, 2), Some(3));
        // Past the end: the last row. Up from the top: nothing.
        assert_eq!(scroll_mark(list, &rows, true, 100), Some(19));
        assert_eq!(scroll_mark(list, &rows, true, -1), None);
        // Scrolled 400 pt: rows 10..12 show; up 3 lines (120 pt, less 50) is 2 rows from row 10.
        let rows = clipped_rows(list, 400.0);
        assert_eq!(scroll_mark(list, &rows, true, -3), Some(8));
        // At the end: nothing further down.
        let rows = clipped_rows(list, 700.0);
        assert_eq!(scroll_mark(list, &rows, true, 1), None);
    }

    #[test]
    fn scroll_mark_with_real_frames_and_wrappers() {
        // Safari-like: hidden items keep their real frames; each item is a wrapper with a
        // narrower text leaf, so the pitch comes from the leaves' spacing (120 pt).
        let strip = f(0.0, 0.0, 300.0, 40.0);
        let mut items = Vec::new();
        for i in 0..20 {
            let x = f64::from(i) * 120.0;
            items.push((f(x, 0.0, 120.0, 40.0), false));
            items.push((f(x, 0.0, 43.0, 20.0), true));
        }
        // Columns 0..2 show; 5 lines (200 pt) less half the strip (150) is one column past 2.
        assert_eq!(scroll_mark(strip, &items, false, 5), Some(2 * 3 + 1));
        assert_eq!(scroll_mark(strip, &items, false, -1), None);
    }

    #[test]
    fn scroll_mark_counts_rows_of_several_leaves_once() {
        // A form as Chromium reports it: each 60 pt row is a label and a field 4 pt lower;
        // hidden rows are 0 x 0 at the far corner. Rows 0..4 show in a 300 pt page.
        let page = f(0.0, 0.0, 600.0, 300.0);
        let mut items = Vec::new();
        for i in 0..30 {
            let y = f64::from(i) * 60.0;
            let (label, field) = if y + 23.0 <= 300.0 {
                (f(20.0, y, 66.0, 23.0), f(90.0, y + 4.0, 147.0, 21.0))
            } else {
                (f(600.0, 300.0, 0.0, 0.0), f(600.0, 300.0, 0.0, 0.0))
            };
            items.push((label, true));
            items.push((field, true));
        }
        // 12 lines (480 pt) less 150 is 330 pt: 6 rows (12 leaves) past the last shown field.
        assert_eq!(scroll_mark(page, &items, true, 12), Some(9 + 12));
    }

    #[test]
    fn point_containment() {
        let r = f(10.0, 10.0, 5.0, 5.0);
        assert!(contains(r, Point { x: 10.0, y: 14.9 }));
        assert!(!contains(r, Point { x: 15.0, y: 12.0 }));
    }
}
