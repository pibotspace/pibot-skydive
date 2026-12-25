//! Background input (Windows): acting on one window of an app the person is not using,
//! without bringing it to the foreground or moving the pointer, and borrowing the foreground
//! for one step as a last resort. The macOS counterpart is `macos/background.rs` and
//! `macos/borrow.rs`; the rules are the same, the means are UI Automation:
//!
//! - A left click becomes Invoke, Toggle, SelectionItem.Select or Expand on the nearest control
//!   at the point; on a text field it focuses the field (MSAA's take-focus selection, which
//!   does not activate the window) and remembers it for the keys that follow.
//! - A right click is refused: a context menu takes the foreground on Windows (borrow it).
//! - A drag on a slider sets its RangeValue to the point.
//! - A scroll moves the nearest scrollable container (ScrollPattern) by that many wheel lines
//!   in pixels, or makes an item that far past its edge visible (ScrollItemPattern).
//! - Typed text goes into the remembered field: an Edit or RichEdit window (Notepad's editor)
//!   takes it through EM_REPLACESEL at its own selection, as typing would; any other field
//!   through ValuePattern, spliced into its value at the TextPattern selection and read back.
//!   Backspace and Delete are splices too.
//! - A Chromium window (Edge, Chrome, Electron) is different: its UI Automation actions bring
//!   it to the front, so a left click is posted to the window as mouse messages (measured to
//!   land with the window left behind), and everything else there is refused for a borrow.
//!   Chromium builds its page's tree only once asked, and not at all while its window is
//!   covered whole: the first read of such a window waits for the page (see `wake_tree`).
//!
//! Hovers, double clicks, free drags and shortcuts fail with [`Error::NeedsForeground`] before
//! anything is sent; so does anything the patterns do not cover. A password field (IsPassword)
//! is refused, never pressed, focused or typed into. The target pid must be granted on every
//! action, and every step checks the background fuse.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
    IUIAutomationRangeValuePattern, IUIAutomationScrollItemPattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTextPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TreeScope_Descendants, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_LegacyIAccessiblePatternId, UIA_RangeValuePatternId, UIA_ScrollItemPatternId,
    UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_TextPatternId, UIA_TogglePatternId,
    UIA_ValuePatternId, UIA_CONTROLTYPE_ID,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumChildWindows, EnumWindows, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetWindow, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, PeekMessageW, PostMessageW, SendMessageTimeoutW,
    SetForegroundWindow, GUITHREADINFO, GW_OWNER, MSG, PM_NOREMOVE, SMTO_ABORTIFHUNG, WM_NULL,
};

use super::{
    absolute, belongs_to, button_held, cloaked, frame, keys_sent, mouse, per_monitor_dpi,
    wait_hooks_caught_up, wait_input_idle, window_pid,
};
use crate::input_guard::background_logic::{
    edit_range, scroll_mark, slider_value, splice, Rect, LINE,
};
use crate::input_guard::meant::{same_or_grown, typed_over};
use crate::input_guard::{
    Action, Fuse, FuseState, Injector, Meant, Modifiers, MouseButton, Point, PolicyHandle,
};
use crate::{Error, Result};

/// Bounds of one hit-test or scroll search through a window's tree.
const WALK_NODES: usize = 4000;
const WALK_BUDGET: Duration = Duration::from_millis(600);
/// How far up from the hit element a control, menu or text field is looked for.
const ANCESTORS: usize = 6;
/// How long an effect (a scrolled container, a written value) may take to show.
const VERIFY_WITHIN: Duration = Duration::from_millis(500);
const VERIFY_POLL: Duration = Duration::from_millis(15);
/// MSAA `SELFLAG_TAKEFOCUS`.
const SELFLAG_TAKEFOCUS: i32 = 0x1;
/// `UIA_ScrollPatternNoScroll`: leave that axis alone.
const NO_SCROLL: f64 = -1.0;
const EM_GETSEL: u32 = 0x00B0;
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const WM_GETTEXTLENGTH: u32 = 0x000E;
/// A hung target must not stall the batch.
const MESSAGE_TIMEOUT_MS: u32 = 1000;

/// The window behind a window id: ids are HWND values, which fit in 32 bits.
pub(crate) fn hwnd_of(window: u32) -> HWND {
    HWND(window as usize as *mut core::ffi::c_void)
}

fn id_of(hwnd: HWND) -> u32 {
    hwnd.0 as usize as u32
}

fn rect_of(r: RECT) -> Rect {
    Rect {
        x: f64::from(r.left),
        y: f64::from(r.top),
        width: f64::from(r.right - r.left),
        height: f64::from(r.bottom - r.top),
    }
}

fn uia() -> Result<IUIAutomation> {
    thread_local! {
        static UIA: std::cell::RefCell<Option<IUIAutomation>> = const { std::cell::RefCell::new(None) };
    }
    UIA.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            // S_FALSE / RPC_E_CHANGED_MODE just mean COM is already set up on this thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let made: IUIAutomation =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| Error::InjectionFailed(format!("UI Automation: {e}")))?;
            *slot = Some(made);
        }
        Ok(slot.clone().expect("set above"))
    })
}

fn win_err(what: &str, e: windows::core::Error) -> Error {
    Error::InjectionFailed(format!("{what} failed: {e}"))
}

fn bounds(e: &IUIAutomationElement) -> Option<Rect> {
    let r = unsafe { e.CurrentBoundingRectangle() }.ok()?;
    let r = rect_of(r);
    (r.width > 0.0 && r.height > 0.0).then_some(r)
}

fn control_type(e: &IUIAutomationElement) -> UIA_CONTROLTYPE_ID {
    unsafe { e.CurrentControlType() }.unwrap_or_default()
}

fn pattern<T: Interface>(
    e: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
) -> Option<T> {
    unsafe { e.GetCurrentPatternAs::<T>(id) }.ok()
}

fn is_password(e: &IUIAutomationElement) -> bool {
    unsafe { e.CurrentIsPassword() }.is_ok_and(|b| b.as_bool())
}

fn children(
    walker: &IUIAutomationTreeWalker,
    e: &IUIAutomationElement,
) -> Vec<IUIAutomationElement> {
    let mut out = Vec::new();
    let mut next = unsafe { walker.GetFirstChildElement(e) }.ok();
    while let Some(c) = next {
        next = unsafe { walker.GetNextSiblingElement(&c) }.ok();
        out.push(c);
        if out.len() > WALK_NODES {
            break;
        }
    }
    out
}

/// The element and up to `depth` of its ancestors, the element first.
fn lineage(
    walker: &IUIAutomationTreeWalker,
    e: &IUIAutomationElement,
    depth: usize,
) -> Vec<IUIAutomationElement> {
    let mut out = vec![e.clone()];
    while out.len() <= depth {
        let Ok(p) = (unsafe { walker.GetParentElement(out.last().expect("not empty")) }) else {
            break;
        };
        // The desktop's root has no runtime id to compare; its parent fails.
        out.push(p);
    }
    out
}

fn near_password(walker: &IUIAutomationTreeWalker, e: &IUIAutomationElement) -> bool {
    lineage(walker, e, 3).iter().any(is_password)
}

/// The deepest element of `root` whose bounds hold `at`; subtrees whose bounds miss the point
/// are skipped, elements without bounds looked into.
fn element_at(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    at: Point,
) -> Option<IUIAutomationElement> {
    let started = Instant::now();
    let mut best: Option<(usize, IUIAutomationElement)> = None;
    let mut stack = vec![(0usize, root.clone())];
    let mut visited = 0;
    while let Some((depth, e)) = stack.pop() {
        visited += 1;
        if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        match bounds(&e) {
            Some(r) if !r.contains(at.x, at.y) => continue,
            Some(_) if best.as_ref().is_none_or(|(d, _)| depth >= *d) => {
                best = Some((depth, e.clone()));
            }
            _ => {}
        }
        for c in children(walker, &e) {
            stack.push((depth + 1, c));
        }
    }
    best.map(|(_, e)| e)
}

/// Every descendant of `root` with bounds, in tree order within the walk bounds, with whether
/// it is a leaf.
fn framed_descendants(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
) -> Vec<(IUIAutomationElement, Rect, bool)> {
    let started = Instant::now();
    let mut out = Vec::new();
    let mut stack: Vec<IUIAutomationElement> = children(walker, root).into_iter().rev().collect();
    while let Some(e) = stack.pop() {
        if out.len() > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        let kids = children(walker, &e);
        if let Some(r) = bounds(&e) {
            out.push((e, r, kids.is_empty()));
        }
        stack.extend(kids.into_iter().rev());
    }
    out
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The Edit or RichEdit window behind an element, if it is one (Notepad's editor is a
/// RichEdit window): such a window takes text through its own edit messages.
fn edit_window(e: &IUIAutomationElement) -> Option<HWND> {
    let hwnd = unsafe { e.CurrentNativeWindowHandle() }.ok()?;
    if hwnd.is_invalid() {
        return None;
    }
    let class = class_name(hwnd).to_ascii_lowercase();
    (class == "edit" || class.starts_with("richedit")).then_some(hwnd)
}

fn send(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<usize> {
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            MESSAGE_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    if ok.0 == 0 {
        return Err(Error::InjectionFailed(format!(
            "message {msg:#x} to the field timed out"
        )));
    }
    Ok(result)
}

/// One window of a background app, as [`background_windows`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub frame: Option<Rect>,
    /// The bounds of the window's document (a browser's page), when it has one: where page
    /// coordinates start on screen, in physical pixels.
    pub content: Option<Rect>,
}

/// Visible, titled top-level windows of process `pid`, front to back.
fn top_windows(pid: i32) -> Vec<HWND> {
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> windows::core::BOOL {
        // SAFETY: `data` is the Vec passed below, alive for the whole enumeration.
        let found = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        found.push(hwnd);
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut all as *mut Vec<HWND> as isize)) };
    all.into_iter()
        .filter(|h| {
            window_pid(*h) == Some(pid)
                && unsafe { IsWindowVisible(*h) }.as_bool()
                && !title(*h).is_empty()
        })
        .collect()
}

/// Every visible top-level window of app `pid`, front to back.
pub fn background_windows(pid: i32) -> Vec<WindowInfo> {
    per_monitor_dpi();
    let automation = uia().ok();
    let walker = automation
        .as_ref()
        .and_then(|a| unsafe { a.ControlViewWalker() }.ok());
    top_windows(pid)
        .into_iter()
        .map(|hwnd| {
            // A browser's page is its render widget window; a document of the tree otherwise
            // (Notepad's editor). Searching Edge's tree for its page ran out of the walk budget
            // in the browser's own toolbars.
            let content = match (&automation, &walker) {
                (Some(a), Some(w)) => unsafe { a.ElementFromHandle(hwnd) }.ok().and_then(|root| {
                    wake_tree(hwnd, a, w, &root, true);
                    render_widget(hwnd)
                        .or_else(|| document_at_centre(w, &root))
                        .or_else(|| document_of(w, &root))
                }),
                _ => render_widget(hwnd),
            };
            WindowInfo {
                id: id_of(hwnd),
                title: title(hwnd),
                frame: frame(hwnd).map(rect_of),
                content,
            }
        })
        .collect()
}

/// The page area of a Chromium window: its render widget's own window.
fn render_widget(hwnd: HWND) -> Option<Rect> {
    unsafe extern "system" fn each(child: HWND, data: LPARAM) -> windows::core::BOOL {
        // SAFETY: `data` is the Option passed below, alive for the whole enumeration.
        let found = unsafe { &mut *(data.0 as *mut Option<HWND>) };
        if class_name(child) == "Chrome_RenderWidgetHostHWND"
            && unsafe { IsWindowVisible(child) }.as_bool()
        {
            *found = Some(child);
            return false.into();
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    let _ = unsafe {
        EnumChildWindows(
            Some(hwnd),
            Some(each),
            LPARAM(&mut found as *mut Option<HWND> as isize),
        )
    };
    found.and_then(frame).map(rect_of)
}

/// How long a Chromium window takes to show its page to UI Automation once asked (measured on
/// Edge: the page's document appeared 2-3 s after the first query of the whole tree).
const TREE_WAKE: Duration = Duration::from_millis(4000);
const TREE_WAKE_POLL: Duration = Duration::from_millis(200);
/// A wake that found no page is tried again after this long, not on every step.
const TREE_WAKE_RETRY: Duration = Duration::from_secs(10);

/// Windows (ids) whose page tree showed, and when a wake was last tried for the others. Per
/// window, not per process: a browser's small windows (Edge's "restore pages" bubble) have no
/// page, and waking one of them must not count for the main window.
static WOKEN: std::sync::Mutex<Vec<(u32, bool, Instant)>> = std::sync::Mutex::new(Vec::new());

fn is_chromium(hwnd: HWND) -> bool {
    class_name(hwnd).starts_with("Chrome_WidgetWin")
}

/// Asks Chromium about the whole window, which makes it build its page's tree; with `wait`,
/// waits until the page shows. Chromium (Edge, Chrome, Electron) exposes its page to UI
/// Automation only once a client asks: until then the page is an empty pane. A window covered
/// by others before that never builds it (Edge hides a covered page: no tree after 10 s);
/// woken while visible, the tree stays when covered, and presses and values reach the page.
/// So a wake that found nothing is tried again later, and a borrowed step wakes it while the
/// window is in front. A window whose page showed once is not waited on again: when its page
/// is gone later, Edge hid it (a window covered whole for a few seconds drops its page from
/// the tree and its render widget window), and waiting would not bring it back.
fn wake_tree(
    hwnd: HWND,
    a: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    wait: bool,
) {
    // Only a browser's main windows hold a page; its bubbles and popups (owned windows, such as
    // Edge's "restore pages") would only cost the wait.
    let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|o| !o.is_invalid());
    if !is_chromium(hwnd)
        || owned
        || frame(hwnd).is_none_or(|r| r.right - r.left < 400 || r.bottom - r.top < 300)
    {
        return;
    }
    let id = id_of(hwnd);
    {
        let mut woken = WOKEN.lock().unwrap_or_else(|e| e.into_inner());
        match woken.iter_mut().find(|(w, _, _)| *w == id) {
            Some((_, true, _)) => return,
            Some((_, false, at)) if at.elapsed() < TREE_WAKE_RETRY => return,
            Some((_, false, at)) => *at = Instant::now(),
            None => woken.push((id, false, Instant::now())),
        }
    }
    // The page's document in the tree, not its render widget window: Edge had that window while
    // the tree was still empty, and the first press found no button (measured).
    let shown = || document_at_centre(walker, root).is_some();
    let mut ok = shown();
    if !ok {
        // What wakes it is a question about each element of the window (UI Automation's own
        // search for the document did; listing the elements without asking anything did not).
        let _ = document_of(walker, root);
        if let Ok(all) = unsafe { a.CreateTrueCondition() } {
            let _ = unsafe { root.FindAll(TreeScope_Descendants, &all) };
        }
        if wait {
            let started = Instant::now();
            while !ok && started.elapsed() < TREE_WAKE {
                thread::sleep(TREE_WAKE_POLL);
                ok = shown();
            }
        }
    }
    if ok {
        let mut woken = WOKEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = woken.iter_mut().find(|(w, _, _)| *w == id) {
            entry.1 = true;
        }
    }
}

/// The bounds of the document under the middle of the window: a browser's page fills it.
fn document_at_centre(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
) -> Option<Rect> {
    let r = bounds(root)?;
    let centre = Point {
        x: r.x + r.width / 2.0,
        y: r.y + r.height / 2.0,
    };
    let hit = element_at(walker, root, centre)?;
    lineage(walker, &hit, 64)
        .into_iter()
        .find(|e| control_type(e) == UIA_DocumentControlTypeId)
        .and_then(|e| bounds(&e))
}

/// The bounds of the first document in `root`, breadth first.
fn document_of(walker: &IUIAutomationTreeWalker, root: &IUIAutomationElement) -> Option<Rect> {
    let started = Instant::now();
    let mut queue = std::collections::VecDeque::from([root.clone()]);
    let mut visited = 0;
    while let Some(e) = queue.pop_front() {
        visited += 1;
        if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        if control_type(&e) == UIA_DocumentControlTypeId {
            if let Some(r) = bounds(&e) {
                return Some(r);
            }
        }
        queue.extend(children(walker, &e));
    }
    None
}

/// A window (pid, window id), the point of a click in it, and the bounds of the field there.
type Focused = (i32, u32, Point, Option<Rect>);

/// Where the last background click focused a field: each batch has its own injector, and an app
/// that is not in front reports no focus to ask for, so the field is found again at that point.
static LAST_FOCUS: std::sync::Mutex<Option<Focused>> = std::sync::Mutex::new(None);

/// Set while a background press may have given its window the foreground and it is being
/// handed back (see [`BackgroundInjector::pressing`]).
static RETURNING_FOREGROUND: AtomicBool = AtomicBool::new(false);
/// How long a press may take to bring its window forward, for the foreground to be handed back.
const ACTIVATION_WITHIN: Duration = Duration::from_millis(100);

/// Whether a background press is handing the foreground back right now: the background fuse
/// must not take its target coming forward then for the person bringing it to the front.
pub fn returning_foreground() -> bool {
    RETURNING_FOREGROUND.load(Ordering::Acquire)
}

/// Background injector for one window of one app; see the module doc.
pub struct BackgroundInjector {
    pid: i32,
    window: HWND,
    fuse: Fuse,
    policy: PolicyHandle,
    /// The field the last click focused: an app that is not in front has no focus to ask for.
    focus: Option<IUIAutomationElement>,
    /// Until the first keys went out: a field may grow with its text.
    meant: Option<Meant>,
    /// Whether text goes over a selection, by the host's word.
    replace: Option<bool>,
}

impl std::fmt::Debug for BackgroundInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundInjector")
            .field("pid", &self.pid)
            .field("window", &id_of(self.window))
            .finish()
    }
}

impl BackgroundInjector {
    /// An injector for window `window_id` of app `pid`, stopped by `fuse`, allowed by `policy`.
    pub fn new(pid: i32, window_id: u32, fuse: Fuse, policy: PolicyHandle) -> Self {
        Self {
            pid,
            window: hwnd_of(window_id),
            fuse,
            policy,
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
    fn proven(
        &self,
        walker: &IUIAutomationTreeWalker,
        field: &IUIAutomationElement,
        password: bool,
    ) -> Result<()> {
        match &self.meant {
            Some(meant) if bounds(field).is_some() => {
                let line = lineage(walker, field, ANCESTORS);
                let around: Vec<Rect> = line.iter().filter_map(bounds).collect();
                meant.check(&around, password)
            }
            _ => Ok(()),
        }
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    /// Wheel lines in physical pixels at the window's scale.
    fn line(&self) -> f64 {
        let dpi = unsafe { GetDpiForWindow(self.window) };
        LINE * if dpi == 0 { 1.0 } else { f64::from(dpi) / 96.0 }
    }

    fn root(&self) -> Result<(IUIAutomationTreeWalker, IUIAutomationElement)> {
        if !unsafe { IsWindow(Some(self.window)) }.as_bool()
            || window_pid(self.window) != Some(self.pid)
        {
            return Err(Error::InjectionFailed(format!(
                "window {} of pid {} not found",
                id_of(self.window),
                self.pid
            )));
        }
        let a = uia()?;
        let walker = unsafe { a.ControlViewWalker() }.map_err(|e| win_err("tree walker", e))?;
        let root = unsafe { a.ElementFromHandle(self.window) }.map_err(|e| {
            Error::NeedsForeground(format!(
                "the window is not reachable through UI Automation: {e}"
            ))
        })?;
        wake_tree(self.window, &a, &walker, &root, true);
        Ok((walker, root))
    }

    fn hit(&self, at: Point) -> Result<(IUIAutomationTreeWalker, IUIAutomationElement)> {
        let (walker, root) = self.root()?;
        let e = element_at(&walker, &root, at)
            .ok_or_else(|| Error::NeedsForeground(format!("no element at ({}, {})", at.x, at.y)))?;
        if near_password(&walker, &e) {
            // A password field that only lies where another one was meant says nothing about that.
            self.proven(&walker, &e, true)?;
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        Ok((walker, e))
    }

    fn click(&mut self, at: Point) -> Result<()> {
        let (walker, e) = self.hit(at)?;
        let line = lineage(&walker, &e, ANCESTORS);
        if let Some(field) = line.iter().find(|e| is_text_field(e)) {
            self.proven(&walker, field, false)?;
            // A field with a window of its own (Notepad's RichEdit) takes edit messages without
            // the focus; MSAA's take-focus there goes through the window proxy, which brought
            // Notepad to the front (measured). Elements inside a browser page have no window:
            // their take-focus is the browser's own and moves the focus inside the page only.
            if edit_window(field).is_none() {
                if let Some(legacy) = pattern::<IUIAutomationLegacyIAccessiblePattern>(
                    field,
                    UIA_LegacyIAccessiblePatternId,
                ) {
                    let _ = unsafe { legacy.Select(SELFLAG_TAKEFOCUS) };
                }
            }
            if let Some(hwnd) = edit_window(field).filter(|_| self.replace != Some(true)) {
                // As a real click ends it. If the field keeps it, the edit minds what the host said.
                end_selection(hwnd);
            }
            *LAST_FOCUS.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((self.pid, id_of(self.window), at, bounds(field)));
            self.focus = Some(field.clone());
            return Ok(());
        }
        self.proven(&walker, &e, false)?;
        for c in &line {
            if let Some(p) = pattern::<IUIAutomationInvokePattern>(c, UIA_InvokePatternId) {
                return self.pressing(|| unsafe { p.Invoke() }.map_err(|e| win_err("Invoke", e)));
            }
            if let Some(p) = pattern::<IUIAutomationTogglePattern>(c, UIA_TogglePatternId) {
                return self.pressing(|| unsafe { p.Toggle() }.map_err(|e| win_err("Toggle", e)));
            }
            if let Some(p) =
                pattern::<IUIAutomationSelectionItemPattern>(c, UIA_SelectionItemPatternId)
            {
                return self.pressing(|| unsafe { p.Select() }.map_err(|e| win_err("Select", e)));
            }
            if let Some(p) =
                pattern::<IUIAutomationExpandCollapsePattern>(c, UIA_ExpandCollapsePatternId)
            {
                return self.pressing(|| unsafe { p.Expand() }.map_err(|e| win_err("Expand", e)));
            }
        }
        Err(Error::NeedsForeground(
            "no control to press there".to_string(),
        ))
    }

    /// Runs one pattern press, and gives the foreground back if the press took it: a provider
    /// may activate its window when pressed through UI Automation (a WinForms button did,
    /// measured), which left the app over the person's window and tripped the next batch's
    /// fuse as if they had brought it forward.
    fn pressing(&self, press: impl FnOnce() -> Result<()>) -> Result<()> {
        let before = unsafe { GetForegroundWindow() };
        if before.is_invalid() || window_pid(before) == Some(self.pid) {
            return press();
        }
        RETURNING_FOREGROUND.store(true, Ordering::Release);
        let out = press();
        let ours = || window_pid(unsafe { GetForegroundWindow() }) == Some(self.pid);
        if out.is_ok() && wait_within(ACTIVATION_WITHIN, ours) {
            let _ = bring_forward(before, &|| false);
        }
        RETURNING_FOREGROUND.store(false, Ordering::Release);
        out
    }

    /// A context menu is a popup that takes the foreground on Windows (a Win32 popup menu needs
    /// its window in front, and Edge's page menu took the front when shown through UI
    /// Automation's ShowContextMenu, measured): refused before anything is sent, for a borrow.
    fn menu(&mut self, at: Point) -> Result<()> {
        let _ = self.hit(at)?;
        Err(Error::NeedsForeground(
            "a context menu takes the foreground on Windows".to_string(),
        ))
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<()> {
        let (walker, e) = self.hit(from)?;
        let (slider, range) = lineage(&walker, &e, 2)
            .into_iter()
            .find_map(|c| {
                pattern::<IUIAutomationRangeValuePattern>(&c, UIA_RangeValuePatternId)
                    .map(|p| (c, p))
            })
            .ok_or_else(|| {
                Error::NeedsForeground("only sliders can be dragged in the background".to_string())
            })?;
        let f = bounds(&slider)
            .ok_or_else(|| Error::NeedsForeground("the slider has no bounds".to_string()))?;
        let (min, max) = unsafe { (range.CurrentMinimum(), range.CurrentMaximum()) };
        let (Ok(min), Ok(max)) = (min, max) else {
            return Err(Error::NeedsForeground(
                "the slider has no range".to_string(),
            ));
        };
        let target = slider_value(f, to.x, to.y, min, max);
        if self.tripped() {
            return Ok(());
        }
        unsafe { range.SetValue(target) }.map_err(|e| win_err("setting the slider", e))?;
        let step = unsafe { range.CurrentSmallChange() }
            .unwrap_or(0.0)
            .abs()
            .max(1e-9);
        let started = Instant::now();
        loop {
            let value = unsafe { range.CurrentValue() }.unwrap_or(f64::NAN);
            if (value - target).abs() <= step {
                return Ok(());
            }
            if started.elapsed() > VERIFY_WITHIN {
                return Err(Error::InjectionFailed(format!(
                    "the slider stopped at {value}, wanted {target:.1}"
                )));
            }
            thread::sleep(VERIFY_POLL);
        }
    }

    /// Scrolls the nearest container of `element` that scrolls along that axis by `lines`
    /// wheel lines. False when none moved.
    fn scroll_by_pattern(&self, line: &[IUIAutomationElement], vertical: bool, lines: i32) -> bool {
        let px = self.line();
        for c in line {
            let Some(sp) = pattern::<IUIAutomationScrollPattern>(c, UIA_ScrollPatternId) else {
                continue;
            };
            let Some(r) = bounds(c) else { continue };
            let (scrollable, percent, view, size) = unsafe {
                if vertical {
                    (
                        sp.CurrentVerticallyScrollable(),
                        sp.CurrentVerticalScrollPercent(),
                        sp.CurrentVerticalViewSize(),
                        r.height,
                    )
                } else {
                    (
                        sp.CurrentHorizontallyScrollable(),
                        sp.CurrentHorizontalScrollPercent(),
                        sp.CurrentHorizontalViewSize(),
                        r.width,
                    )
                }
            };
            let (Ok(scrollable), Ok(percent), Ok(view)) = (scrollable, percent, view) else {
                continue;
            };
            if !scrollable.as_bool() || percent < 0.0 || view <= 0.0 || view >= 100.0 {
                continue;
            }
            // The view is `view` % of the content: what lies beyond it, in pixels.
            let range = size * 100.0 / view - size;
            let wanted = (percent + f64::from(lines) * px / range * 100.0).clamp(0.0, 100.0);
            if (wanted - percent).abs() < 1e-6 {
                continue;
            }
            let set = unsafe {
                if vertical {
                    sp.SetScrollPercent(NO_SCROLL, wanted)
                } else {
                    sp.SetScrollPercent(wanted, NO_SCROLL)
                }
            };
            if set.is_err() {
                continue;
            }
            let started = Instant::now();
            while started.elapsed() < VERIFY_WITHIN {
                let now = unsafe {
                    if vertical {
                        sp.CurrentVerticalScrollPercent()
                    } else {
                        sp.CurrentHorizontalScrollPercent()
                    }
                };
                if now.is_ok_and(|p| (p - percent).abs() > 1e-6) {
                    return true;
                }
                thread::sleep(VERIFY_POLL);
            }
        }
        false
    }

    /// Makes an item about `lines` wheel lines past the edge of the nearest container visible.
    fn scroll_by_item(
        &self,
        walker: &IUIAutomationTreeWalker,
        line: &[IUIAutomationElement],
        vertical: bool,
        lines: i32,
    ) -> bool {
        let px = self.line();
        for container in line {
            let Some(cr) = bounds(container) else {
                continue;
            };
            let items = framed_descendants(walker, container);
            let frames: Vec<(Rect, bool)> = items.iter().map(|(_, r, l)| (*r, *l)).collect();
            let Some(i) = scroll_mark(cr, &frames, vertical, lines, px) else {
                continue;
            };
            let (mark, before, _) = &items[i];
            let Some(si) = pattern::<IUIAutomationScrollItemPattern>(mark, UIA_ScrollItemPatternId)
            else {
                continue;
            };
            if unsafe { si.ScrollIntoView() }.is_err() {
                continue;
            }
            let started = Instant::now();
            while started.elapsed() < VERIFY_WITHIN {
                if bounds(mark).is_some_and(|r| r != *before) {
                    return true;
                }
                thread::sleep(VERIFY_POLL);
            }
        }
        false
    }

    fn scroll(&mut self, at: Point, dx: i32, dy: i32) -> Result<()> {
        let (walker, e) = self.hit(at)?;
        let line = lineage(&walker, &e, 15);
        for (vertical, lines) in [(true, dy), (false, dx)] {
            if lines == 0 || self.tripped() {
                continue;
            }
            if !self.scroll_by_pattern(&line, vertical, lines)
                && !self.scroll_by_item(&walker, &line, vertical, lines)
            {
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

    /// The remembered field, which must still be a non-password element of the target window.
    fn field(&mut self) -> Result<IUIAutomationElement> {
        let (walker, root) = self.root()?;
        let remembered = || {
            let (pid, window, at, was) = (*LAST_FOCUS.lock().unwrap_or_else(|e| e.into_inner()))?;
            if pid != self.pid || window != id_of(self.window) {
                return None;
            }
            let hit = element_at(&walker, &root, at)?;
            lineage(&walker, &hit, ANCESTORS)
                .into_iter()
                .find(is_text_field)
                // After a scroll or a change of the form another field lies there.
                .filter(|field| match (was, bounds(field)) {
                    (Some(was), Some(now)) => same_or_grown(&was, &now),
                    _ => true,
                })
        };
        let field =
            self.focus.clone().or_else(remembered).ok_or_else(|| {
                Error::NeedsForeground("nothing has the keyboard focus".to_string())
            })?;
        let a = uia()?;
        let owned = lineage(&walker, &field, 64)
            .iter()
            .any(|e| unsafe { a.CompareElements(e, &root) }.is_ok_and(|b| b.as_bool()));
        if !owned {
            return Err(Error::NeedsForeground(
                "the keyboard focus is not in the target window".to_string(),
            ));
        }
        if near_password(&walker, &field) {
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        // The field clicked in this batch is proven already, and may have moved or grown since.
        if self.focus.is_none() {
            self.proven(&walker, &field, false)?;
        }
        self.meant = None;
        Ok(field)
    }

    /// Replaces the field's selection (with none: `back` UTF-16 units before the caret and
    /// `forward` after it) with `insert`, and checks the field took it.
    fn edit(&mut self, insert: &str, back: usize, forward: usize) -> Result<()> {
        let field = self.field()?;
        if self.tripped() {
            return Ok(());
        }
        match edit_window(&field) {
            Some(hwnd) => edit_by_messages(hwnd, insert, back, forward, self.replace),
            None => edit_by_value(&field, insert, back, forward, self.replace),
        }
    }

    fn key(&mut self, key: &str, modifiers: Modifiers) -> Result<()> {
        if modifiers != Modifiers::default() {
            return Err(Error::NeedsForeground(
                "shortcuts do nothing in an app that is not in front".to_string(),
            ));
        }
        match key {
            "Backspace" => self.edit("", 1, 0),
            "Delete" => self.edit("", 0, 1),
            "Enter" | "Return" => {
                // A new line where the field is an editor window; a form field's Enter is a
                // command (submit) the patterns cannot give.
                let field = self.field()?;
                match edit_window(&field) {
                    Some(hwnd) => edit_by_messages(hwnd, &newline(hwnd), 0, 0, self.replace),
                    None => Err(Error::NeedsForeground(
                        "Return in this field needs the foreground".to_string(),
                    )),
                }
            }
            _ => Err(Error::NeedsForeground(format!(
                "the key {key} needs the foreground"
            ))),
        }
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        let field = self.field()?;
        let text = match edit_window(&field) {
            Some(hwnd) => text.replace("\r\n", "\n").replace('\n', &newline(hwnd)),
            None => text.to_string(),
        };
        self.edit(&text, 0, 0)
    }
}

fn is_text_field(e: &IUIAutomationElement) -> bool {
    let kind = control_type(e);
    if kind == UIA_EditControlTypeId {
        return true;
    }
    if kind == UIA_DocumentControlTypeId {
        // An editor's document (Notepad) takes text; a browser's page does not.
        return edit_window(e).is_some()
            || pattern::<IUIAutomationValuePattern>(e, UIA_ValuePatternId)
                .is_some_and(|v| unsafe { v.CurrentIsReadOnly() }.is_ok_and(|r| !r.as_bool()));
    }
    false
}

/// A line break as the control stores it: RichEdit keeps paragraphs as CR.
fn newline(hwnd: HWND) -> String {
    if class_name(hwnd)
        .to_ascii_lowercase()
        .starts_with("richedit")
    {
        "\r".to_string()
    } else {
        "\r\n".to_string()
    }
}

/// Edit and RichEdit windows: EM_REPLACESEL replaces their selection as typing would (the
/// system carries the string across processes for these messages). The text length must
/// change by exactly what was replaced and inserted.
fn edit_by_messages(
    hwnd: HWND,
    insert: &str,
    back: usize,
    forward: usize,
    replace: Option<bool>,
) -> Result<()> {
    let length = send(hwnd, WM_GETTEXTLENGTH, 0, 0)?;
    let sel = send(hwnd, EM_GETSEL, 0, 0)?;
    let (start, end) = ((sel & 0xffff), ((sel >> 16) & 0xffff));
    // The packed answer holds positions up to 65535 only; past that the selection is unknown.
    let known = length < 0xffff;
    let (start, end) = if replace == Some(false) && (!known || end > start) {
        if known {
            send(hwnd, EM_SETSEL, end, end as isize)?;
        }
        // Past 32767 the answer comes with its sign carried into the upper half.
        if !known || send(hwnd, EM_GETSEL, 0, 0)? & 0xffff_ffff != (end | (end << 16)) {
            return Err(Error::NeedsForeground(
                "the field keeps a selection that the text would replace".to_string(),
            ));
        }
        (end, end)
    } else {
        (start, end)
    };
    if back > 0 || forward > 0 {
        if !known {
            return Err(Error::NeedsForeground(
                "the document is too long to edit in the background".to_string(),
            ));
        }
        let (s, n) = edit_range((start, end.saturating_sub(start)), length, back, forward);
        send(hwnd, EM_SETSEL, s, (s + n) as isize)?;
    }
    let sel = send(hwnd, EM_GETSEL, 0, 0)?;
    let replaced = ((sel >> 16) & 0xffff).saturating_sub(sel & 0xffff);
    let wide: Vec<u16> = insert.encode_utf16().chain(std::iter::once(0)).collect();
    // wParam TRUE: the edit can be undone, like typing.
    send(hwnd, EM_REPLACESEL, 1, wide.as_ptr() as isize)?;
    if !known {
        return Ok(());
    }
    let want = length - replaced + (wide.len() - 1);
    let started = Instant::now();
    loop {
        let now = send(hwnd, WM_GETTEXTLENGTH, 0, 0)?;
        if now == want {
            return Ok(());
        }
        if started.elapsed() > VERIFY_WITHIN {
            return Err(Error::InjectionFailed(format!(
                "the field did not take the text (length {now}, wanted {want})"
            )));
        }
        thread::sleep(VERIFY_POLL);
    }
}

/// Puts the caret where the selection of an Edit or RichEdit window ends, where there is one.
fn end_selection(hwnd: HWND) {
    let Ok(sel) = send(hwnd, EM_GETSEL, 0, 0) else {
        return;
    };
    let (start, end) = (sel & 0xffff, (sel >> 16) & 0xffff);
    if end > start && send(hwnd, WM_GETTEXTLENGTH, 0, 0).is_ok_and(|n| n < 0xffff) {
        let _ = send(hwnd, EM_SETSEL, end, end as isize);
    }
}

/// The selection of a field with a TextPattern, as UTF-16 (start, length).
fn selection(e: &IUIAutomationElement) -> Option<(usize, usize)> {
    let tp = pattern::<IUIAutomationTextPattern>(e, UIA_TextPatternId)?;
    unsafe {
        let ranges = tp.GetSelection().ok()?;
        if ranges.Length().ok()? < 1 {
            return None;
        }
        let sel = ranges.GetElement(0).ok()?;
        let before = tp.DocumentRange().ok()?;
        before
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                &sel,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        let start = before
            .GetText(-1)
            .ok()?
            .display()
            .to_string()
            .encode_utf16()
            .count();
        let length = sel
            .GetText(-1)
            .ok()?
            .display()
            .to_string()
            .encode_utf16()
            .count();
        Some((start, length))
    }
}

/// Any other field: its value with the edit spliced in at the selection, then read back.
fn edit_by_value(
    field: &IUIAutomationElement,
    insert: &str,
    back: usize,
    forward: usize,
    replace: Option<bool>,
) -> Result<()> {
    let vp = pattern::<IUIAutomationValuePattern>(field, UIA_ValuePatternId)
        .ok_or_else(|| Error::NeedsForeground("the field takes no text".to_string()))?;
    if unsafe { vp.CurrentIsReadOnly() }.is_ok_and(|r| r.as_bool()) {
        return Err(Error::NeedsForeground("the field is read-only".to_string()));
    }
    let value = unsafe { vp.CurrentValue() }
        .map(|b| b.display().to_string())
        .unwrap_or_default();
    let length = value.encode_utf16().count();
    let selected = typed_over(selection(field).unwrap_or((length, 0)), replace);
    let (new, _) = splice(&value, edit_range(selected, length, back, forward), insert);
    unsafe { vp.SetValue(&BSTR::from(new.as_str())) }
        .map_err(|e| win_err("setting the value", e))?;
    let started = Instant::now();
    loop {
        let now = unsafe { vp.CurrentValue() }
            .map(|b| b.display().to_string())
            .unwrap_or_default();
        if now == new {
            return Ok(());
        }
        if started.elapsed() > VERIFY_WITHIN {
            return Err(Error::InjectionFailed(
                "the field did not take the text".to_string(),
            ));
        }
        thread::sleep(VERIFY_POLL);
    }
}

impl BackgroundInjector {
    /// A Chromium window (Edge, Chrome, Electron). Its UI Automation actions bring the window
    /// to the front: Invoke, SetValue, SetFocus and RangeValue all did on a covered Edge, while
    /// a left click posted to the window landed with the window left behind (measured). A
    /// posted click does not move the keyboard focus into the page, and posted characters,
    /// key presses and wheel turns did nothing, so only a press is done in the background;
    /// the rest is refused before anything is sent, for a borrow.
    fn inject_page(&mut self, action: &Action) -> Result<()> {
        let refuse = |what: &str| {
            Err(Error::NeedsForeground(format!(
                "{what} in a browser window needs the foreground on Windows"
            )))
        };
        match action {
            Action::Click {
                at,
                button: MouseButton::Left,
                count: 1,
            } => self.post_click(*at),
            Action::Wait(_) => Ok(()),
            Action::MoveTo(_) => refuse("hovering"),
            Action::Click {
                button: MouseButton::Right,
                count: 1,
                ..
            } => refuse("a context menu"),
            Action::Click { .. } => refuse("this click"),
            Action::Drag { .. } => refuse("dragging"),
            Action::Scroll { .. } => refuse("scrolling"),
            Action::Key { .. } => refuse("a key press"),
            Action::TypeText(_) => refuse("typing"),
        }
    }

    /// A left click posted to the window at `at`, after the same checks as a press: the point
    /// must be in the window, and not on or near a password field. A text field is refused: the
    /// click would not give it the keyboard focus, so the typing after it could not follow.
    fn post_click(&mut self, at: Point) -> Result<()> {
        let (walker, e) = self.hit(at)?;
        if lineage(&walker, &e, ANCESTORS).iter().any(is_text_field) {
            return Err(Error::NeedsForeground(
                "typing in a browser window needs the foreground on Windows".to_string(),
            ));
        }
        let mut p = POINT {
            x: at.x.round() as i32,
            y: at.y.round() as i32,
        };
        if !unsafe { ScreenToClient(self.window, &mut p) }.as_bool() {
            return Err(Error::InjectionFailed(
                "the click point is not in the window".to_string(),
            ));
        }
        let lparam = LPARAM((((p.y as u32 & 0xFFFF) << 16) | (p.x as u32 & 0xFFFF)) as isize);
        let post = |msg: u32, wparam: usize| {
            unsafe { PostMessageW(Some(self.window), msg, WPARAM(wparam), lparam) }
                .map_err(|e| win_err("PostMessage", e))
        };
        post(WM_LBUTTONDOWN, MK_LBUTTON)?;
        thread::sleep(POSTED_CLICK_HOLD);
        if self.tripped() {
            // The button went down: it must come up, whatever the fuse says.
            let _ = post(WM_LBUTTONUP, 0);
            return Ok(());
        }
        post(WM_LBUTTONUP, 0)
    }
}

/// Between a posted button's down and up, as a quick real click.
const POSTED_CLICK_HOLD: Duration = Duration::from_millis(30);
const MK_LBUTTON: usize = 0x0001;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;

impl Injector for BackgroundInjector {
    fn inject(&mut self, action: &Action) -> Result<()> {
        if !self.policy.snapshot().allows(self.pid) {
            return Err(Error::PolicyDenied(format!("pid {} not granted", self.pid)));
        }
        if self.tripped() {
            return Ok(());
        }
        per_monitor_dpi();
        if is_chromium(self.window) {
            return self.inject_page(action);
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
            Action::TypeText(t) => self.type_text(t),
            Action::Wait(_) => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Borrowing the foreground
// ---------------------------------------------------------------------------------------------

/// What one borrow cost; the same fields as the macOS report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorrowReport {
    /// The process whose window was in front, given back afterwards.
    pub front: Option<i32>,
    /// Whether the target was on another virtual desktop (cloaked): Windows switches desktops.
    pub other_space: bool,
    pub activate_ms: u64,
    pub step_ms: u64,
    pub restore_ms: u64,
    /// False when the person took over and nothing was given back, or giving back failed.
    pub restored: bool,
    /// Which way the window came forward (see [`bring_forward`]).
    pub how: &'static str,
}

/// How long the window may take to come forward, and how often that is looked at.
const SWITCH_WITHIN: Duration = Duration::from_millis(1500);
const TRY_WITHIN: Duration = Duration::from_millis(150);
/// The longest a window may take to finish coming forward; one that is in front takes none of it.
const READY_WITHIN: Duration = Duration::from_millis(500);
/// Time for the system to handle the move of `become_last_input`.
const INPUT_HANDLED: Duration = Duration::from_millis(20);
/// Wait after a window came forward with the input attached; see `came_forward`.
const ATTACHED_SETTLE: Duration = Duration::from_millis(1000);
const SWITCH_POLL: Duration = Duration::from_millis(10);
/// Pause once the target is in front, for its focus to settle before input.
const SETTLE: Duration = Duration::from_millis(60);
/// How long the step's input may take to clear the hooks, and then to be taken in by the
/// target, before the foreground goes back.
const DELIVER_WITHIN: Duration = Duration::from_millis(1000);
const IDLE_WITHIN: u32 = 500;
/// And after keys, time for the target to take them in: Notepad (XAML) takes typed text in
/// well after the keys reach it and reports itself idle before it has, then drops what is
/// left when it loses the foreground (the last 1 to 7 characters of 13 now and then without
/// this). Its backlog grows with the text, and with a loaded machine, where the step itself
/// takes longer too: the wait follows both.
const KEYS_SETTLE: Duration = Duration::from_millis(100);
const KEYS_SETTLE_PER_EVENT: Duration = Duration::from_millis(6);
const KEYS_SETTLE_MAX: Duration = Duration::from_millis(1000);

fn ms(d: Duration) -> u64 {
    d.as_millis().min(u128::from(u64::MAX)) as u64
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

fn in_front(hwnd: HWND) -> bool {
    let front = unsafe { GetForegroundWindow() };
    front == hwnd
}

/// Brings `hwnd` to the foreground. Windows refuses SetForegroundWindow from a process that
/// did not send the last input, so `become_last_input` goes before this. Only when the plain call
/// fails, it is made with this thread's input attached to the foreground thread: a window that came
/// forward that way is in front by name at once, but lost the front again and with it the first
/// click sent within the next 0.1 to 0.3 s (measured). Returns which one worked, or `None`; stops
/// when `stop`.
fn bring_forward(hwnd: HWND, stop: &dyn Fn() -> bool) -> Option<&'static str> {
    if in_front(hwnd) {
        return Some("already");
    }
    if stop() {
        return None;
    }
    let _ = unsafe { SetForegroundWindow(hwnd) };
    if wait_within(TRY_WITHIN, || in_front(hwnd) || stop()) {
        return in_front(hwnd).then_some("plain");
    }
    if stop() {
        return None;
    }
    // AttachThreadInput needs a message queue on this thread; PeekMessage makes one.
    let mut msg = MSG::default();
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    let me = unsafe { GetCurrentThreadId() };
    let fg = unsafe { GetWindowThreadProcessId(GetForegroundWindow(), None) };
    if fg != 0 && fg != me && !stop() {
        let attached = unsafe { AttachThreadInput(me, fg, true) }.as_bool();
        if !stop() {
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
        if !stop() {
            let _ = unsafe { BringWindowToTop(hwnd) };
        }
        if attached {
            let _ = unsafe { AttachThreadInput(me, fg, false) };
        }
        if wait_within(SWITCH_WITHIN, || in_front(hwnd) || stop()) {
            return in_front(hwnd).then_some("attached");
        }
    }
    None
}

/// Whether the window's thread takes a message within `READY_WITHIN`.
fn answers(hwnd: HWND) -> bool {
    let within = READY_WITHIN.as_millis() as u32;
    let flags = SMTO_ABORTIFHUNG;
    unsafe { SendMessageTimeoutW(hwnd, WM_NULL, WPARAM(0), LPARAM(0), flags, within, None) }.0 != 0
}

/// Moves the pointer to where it already is. Windows lets only the program that sent the last
/// input change the front. Asked before that it refuses, and a window that was refused once loses
/// the first click after a cold start even when a second request brings it forward (measured);
/// with the move first the click arrived.
fn become_last_input() {
    let mut at = POINT::default();
    if !button_held() && unsafe { GetCursorPos(&mut at) }.is_ok() {
        warp(Point {
            x: f64::from(at.x),
            y: f64::from(at.y),
        });
        thread::sleep(INPUT_HANDLED);
    }
}

/// Whether the thread of `hwnd` has finished coming forward: it holds the activation itself, where
/// Windows tells (not for a console), and it answers. In front by name comes before that.
fn came_forward(hwnd: HWND, how: &str, stop: &dyn Fn() -> bool) -> bool {
    if how == "attached" {
        // Nothing tells when such a window can take input; after a second it could (measured).
        let started = Instant::now();
        while !stop() && in_front(hwnd) && started.elapsed() < ATTACHED_SETTLE {
            thread::sleep(SWITCH_POLL);
        }
    }
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    let ready = || {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        in_front(hwnd)
            && (unsafe { GetGUIThreadInfo(thread, &mut info) }.is_err()
                || belongs_to(info.hwndActive, hwnd))
    };
    wait_within(READY_WITHIN, || stop() || ready()) && ready() && answers(hwnd) && ready()
}

/// Moves the pointer to `p` with one tagged absolute move (the guard sees it as ours).
fn warp(p: Point) {
    let (x, y) = absolute(p);
    let input: [INPUT; 1] = [mouse(
        x,
        y,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )];
    let _ = unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) };
}

/// Brings window `window` of app `pid` forward, runs `step`, and gives the foreground and the
/// pointer back unless the person took over (`fuse` tripped on their input). While the window
/// comes forward, the person's input stops every retry: the step then reports the trip without
/// sending anything.
pub fn borrow_foreground<R>(
    pid: i32,
    window: u32,
    fuse: &Fuse,
    step: impl FnOnce() -> R,
) -> Result<(R, BorrowReport)> {
    per_monitor_dpi();
    let started = Instant::now();
    let target = hwnd_of(window);
    if !unsafe { IsWindow(Some(target)) }.as_bool() || window_pid(target) != Some(pid) {
        return Err(Error::InjectionFailed(format!(
            "window {window} of pid {pid} not found"
        )));
    }
    if unsafe { IsIconic(target) }.as_bool() {
        return Err(Error::InjectionFailed(format!(
            "window {window} is minimized"
        )));
    }
    if button_held() {
        return Err(Error::InjectionFailed(
            "a mouse button is held; nothing was sent".to_string(),
        ));
    }
    // While windows change places there may be none in front for a moment.
    wait_within(TRY_WITHIN, || {
        !unsafe { GetForegroundWindow() }.is_invalid()
    });
    let front_window = unsafe { GetForegroundWindow() };
    let front = (!front_window.is_invalid())
        .then(|| window_pid(front_window))
        .flatten();
    let mut home = POINT::default();
    let have_home = unsafe { GetCursorPos(&mut home) }.is_ok();
    let other_space = cloaked(target);
    let taken = || matches!(fuse.state(), FuseState::Tripped(_));
    let took_over = || {
        matches!(
            fuse.state(),
            FuseState::Tripped(crate::input_guard::TripReason::UserInput)
        )
    };
    if !in_front(target) && !taken() {
        become_last_input();
    }
    let mut how = bring_forward(target, &taken);
    let mut ready = how == Some("already") || how.is_some_and(|h| came_forward(target, h, &taken));
    if !ready && !taken() {
        // Once more: nothing has been pressed yet.
        become_last_input();
        how = bring_forward(target, &taken);
        ready = how.is_some_and(|h| came_forward(target, h, &taken));
    }
    if !ready && !taken() {
        // Nothing was sent; the window that was in front goes back there.
        if !front_window.is_invalid() && front_window != target {
            let _ = bring_forward(front_window, &took_over);
        }
        return Err(Error::InjectionFailed(format!(
            "window {window} of pid {pid} did not come forward"
        )));
    }
    if !taken() && how != Some("already") {
        thread::sleep(SETTLE);
    }
    // The window is in front now: a Chromium page that was covered so far can build its tree,
    // for the background steps that follow (not waited for here).
    if let (Ok(a), false) = (uia(), taken()) {
        if let (Ok(w), Ok(root)) = (unsafe { a.ControlViewWalker() }, unsafe {
            a.ElementFromHandle(target)
        }) {
            wake_tree(target, &a, &w, &root, false);
        }
    }
    let activate_ms = ms(started.elapsed());

    let stepped = Instant::now();
    let keys_before = keys_sent();
    let out = step();
    let step_ms = ms(stepped.elapsed());

    let restoring = Instant::now();
    if !took_over() {
        // SendInput returns once the events are queued, not delivered: what has not cleared
        // the hooks yet goes to the window in front when it does. Giving the foreground back
        // at once sent the last characters of a borrowed `type` (7 of 13 on Notepad, measured)
        // to the person's window.
        if wait_hooks_caught_up(DELIVER_WITHIN) {
            wait_input_idle(pid, IDLE_WITHIN);
            let keys = u32::try_from(keys_sent().saturating_sub(keys_before)).unwrap_or(u32::MAX);
            if keys > 0 {
                let settle = (KEYS_SETTLE + KEYS_SETTLE_PER_EVENT * keys)
                    .max(KEYS_SETTLE + stepped.elapsed());
                thread::sleep(settle.min(KEYS_SETTLE_MAX));
            }
        }
    }
    let mut restored = false;
    // Asked again: a person who came during the waits above keeps what they have in front.
    if !took_over() {
        // Without a window that was in front there is none to give it back to.
        let back = front_window == target
            || !front_window.is_invalid() && bring_forward(front_window, &took_over).is_some();
        if have_home && !took_over() {
            warp(Point {
                x: f64::from(home.x),
                y: f64::from(home.y),
            });
        }
        restored = back && have_home && !took_over();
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
            how: how.unwrap_or("none"),
        },
    ))
}
