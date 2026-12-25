//! Background input (Linux, X11 + AT-SPI): acting on one window of an app the person is not
//! using, without activating it or moving the pointer, and borrowing the foreground for one
//! step as a last resort. The macOS counterpart is `macos/background.rs` and `macos/borrow.rs`;
//! the rules are the same, the means are AT-SPI:
//!
//! - A left click becomes the nearest control's action (press, click, activate, jump, check,
//!   toggle, select, open); on a text field it grabs the focus inside the window and remembers
//!   the field for the keys that follow. A selection the host did not make ends there, so that
//!   text never replaces what the app itself selected; when the host does not say, one in the
//!   focused field stays, to be typed over.
//! - A right click becomes a menu action where the element has one (a browser page has none:
//!   refused, for a borrow).
//! - A drag on a slider sets its Value to the point.
//! - A scroll makes an item that many wheel lines past the edge of the nearest container
//!   visible (Component.ScrollTo).
//! - Typed text goes into the remembered field through EditableText at its selection or caret,
//!   and is read back; Backspace and Delete delete through it. A field that keeps its text
//!   (a background Firefox page answers the edit with success and changes nothing) gets the
//!   whole new text once, then the same text as key events sent to its window alone: the first
//!   character must show up in the field before the rest goes out. If it still has its old text
//!   the step needs the foreground.
//! - A browser's other tabs keep their documents in the tree under the same area: documents
//!   that are not showing are skipped when looking for what is at a point.
//!
//! Hovers, double clicks, free drags and shortcuts fail with [`Error::NeedsForeground`] before
//! anything is sent; so does anything the toolkit does not expose. A password field (role
//! `PASSWORD_TEXT`) is refused, never pressed, focused or typed into. The target pid must be
//! granted on every action, and every step checks the background fuse.
//!
//! Positions: AT-SPI is asked in coordinates relative to the window (GTK 4 does not know where
//! its windows are on an X11 screen), and the X client window's place on the root turns them
//! into root coordinates; see `window_space.rs` for how GTK 4 counts. It can name the neighbour
//! of what is at a point, so a click, menu or drag at one goes ahead there only when every place
//! around it that may be meant leads to the same control, or when the host said which element it
//! means.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, Window,
};
use x11rb::rust_connection::RustConnection;
use zbus::zvariant::{OwnedValue, Value};

use super::atspi::{has_state, Atspi, Element, ROLE_PASSWORD_TEXT};
use super::{intern, LinuxInjector, ProbeConn};
use crate::input_guard::background_logic::{edit_range, scroll_mark, slider_value, Rect, LINE};
use crate::input_guard::meant::{Meant, NOT_THE_MEANT, TEXT_CHANGED};
use crate::input_guard::window_space::{places_around, WindowSpace};
use crate::input_guard::{
    Action, Fuse, FuseState, Injector, Modifiers, MouseButton, Point, PolicyHandle, TripReason,
};
use crate::{Error, Result};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const APPLICATION: &str = "org.a11y.atspi.Application";
const VALUE: &str = "org.a11y.atspi.Value";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

const COORD_SCREEN: u32 = 0;
const COORD_WINDOW: u32 = 1;
/// `ATSPI_SCROLL_ANYWHERE`: the least scrolling that shows the element.
const SCROLL_ANYWHERE: u32 = 6;

/// Roles that are there to be pressed: check box, check menu item, combo box, menu item, page tab,
/// push button, radio button, radio menu item, toggle button, link and push button menu.
const CONTROL_ROLES: [u32; 11] = [7, 8, 11, 35, 37, 43, 44, 45, 62, 88, 129];
const ROLE_DIALOG: u32 = 16;
const ROLE_FRAME: u32 = 23;
const ROLE_SLIDER: u32 = 51;
const ROLE_TEXT: u32 = 61;
const ROLE_WINDOW: u32 = 69;
const ROLE_ENTRY: u32 = 79;
const ROLE_DOCUMENT_FRAME: u32 = 82;
const ROLE_DOCUMENT_TEXT: u32 = 94;
const ROLE_DOCUMENT_WEB: u32 = 95;
const ROLE_INTERNAL_FRAME: u32 = 28;
const ROLE_APPLICATION: u32 = 75;
const STATE_EDITABLE: u32 = 7;
const STATE_FOCUSED: u32 = 12;
const STATE_MULTI_LINE: u32 = 17;
const STATE_SHOWING: u32 = 25;

/// Action names that are a click on the element, most specific first.
const CLICK_ACTIONS: [&str; 9] = [
    "press", "click", "activate", "jump", "check", "uncheck", "toggle", "select", "open",
];
/// Action names that open the element's menu.
const MENU_ACTIONS: [&str; 3] = ["showmenu", "menu", "popup"];

/// Bounds of one hit-test or scroll search through a window's tree.
const WALK_NODES: usize = 4000;
const WALK_BUDGET: Duration = Duration::from_millis(800);
/// How long the look for a focus in another field may take before the first key.
const FOCUS_BUDGET: Duration = Duration::from_millis(300);
/// How far up from the hit element a control, menu or text field is looked for.
const ANCESTORS: usize = 6;
/// How often, and how far apart, a press asks again for actions an element listed none of.
const ACTIONS_RETRIES: usize = 3;
const ACTIONS_SETTLE: Duration = Duration::from_millis(100);
/// How often, and how far apart, a hit test that names only the window is asked again.
const HIT_RETRIES: usize = 4;
const HIT_SETTLE: Duration = Duration::from_millis(50);
/// How far up from an element the pages around it are looked for.
const PAGE_DEPTH: usize = 64;
/// How long an effect may take to show.
const VERIFY_WITHIN: Duration = Duration::from_millis(500);
/// How long the first key sent to a window may take to show up in its field. Longer than the other
/// waits: one that comes after the step was given up would stand there beside the next attempt's.
const FIRST_KEY_WITHIN: Duration = Duration::from_millis(1500);
/// The longest wait for sent keys, for a field that changes all the time by itself.
const KEYS_WITHIN: Duration = Duration::from_secs(5);
/// How long a caret put somewhere is left alone before the next key. A browser moves it in another
/// process: a move that arrives after the first key puts the rest of the text elsewhere (measured).
const CARET_SETTLE: Duration = Duration::from_millis(60);
/// How often in a row the caret has to be read in its place.
const CARET_READS: usize = 3;
/// The text is in the field, and the next one could go to a wrong place in it.
const CARET_UNTOLD: &str = "the text is there, but the field does not tell where the caret is";
/// Nothing was written: with a selection nobody knows of, it could replace what is there.
const SELECTION_UNTOLD: &str = "the field does not tell what is selected in it";
/// Nothing was written: the app selected something else as the field got the focus.
const SELECTION_CHANGED: &str = "the app changed what is selected in the field";
/// The text went in, but the field holds something else than expected.
const MISSING_TEXT: &str = "the field does not show the text";
/// The text went in, but the field cannot be read.
const UNREADABLE_TEXT: &str = "the field cannot be read";
/// Nothing was touched: what lies at the point cannot be told from what is beside it.
const MAYBE_NEIGHBOUR: &str = "the app does not tell exactly enough what is at that point";
const VERIFY_POLL: Duration = Duration::from_millis(15);
/// How often a field that changes meanwhile is asked how it counts.
const UNITS_READS: usize = 3;

fn atspi_err(what: &str, e: zbus::Error) -> Error {
    Error::InjectionFailed(format!("{what}: {e}"))
}

fn is_null(e: &Element) -> bool {
    e.0.is_empty() || e.1.as_str().ends_with("/null")
}

/// The X client window's top-left corner on the root window.
fn window_origin(conn: &RustConnection, root: Window, window: Window) -> Option<(f64, f64)> {
    let at = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((f64::from(at.dst_x), f64::from(at.dst_y)))
}

/// The rectangle of a window without the invisible edge (the shadow) that one with a title bar of
/// its own draws around itself; the X window includes it.
fn content_rect(conn: &RustConnection, root: Window, window: Window) -> Option<Rect> {
    let outer = window_rect(conn, root, window)?;
    let edges = shadow_edges(conn, window).unwrap_or_default();
    Some(without_edges(outer, &edges))
}

/// `_GTK_FRAME_EXTENTS`: the shadow's width at the left, right, top and bottom.
fn shadow_edges(conn: &RustConnection, window: Window) -> Option<Vec<u32>> {
    let name = intern(conn, "_GTK_FRAME_EXTENTS").ok()?;
    let reply = conn
        .get_property(false, window, name, AtomEnum::CARDINAL, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    let edges = reply.value32()?.collect();
    Some(edges)
}

fn without_edges(outer: Rect, edges: &[u32]) -> Rect {
    let [left, right, top, bottom] = *edges else {
        return outer;
    };
    let [left, right, top, bottom] = [left, right, top, bottom].map(f64::from);
    Rect {
        x: outer.x + left,
        y: outer.y + top,
        width: outer.width - left - right,
        height: outer.height - top - bottom,
    }
}

fn window_rect(conn: &RustConnection, root: Window, window: Window) -> Option<Rect> {
    let geo = conn.get_geometry(window).ok()?.reply().ok()?;
    let (x, y) = window_origin(conn, root, window)?;
    Some(Rect {
        x,
        y,
        width: f64::from(geo.width),
        height: f64::from(geo.height),
    })
}

fn window_title(x: &ProbeConn, window: Window) -> String {
    let utf8 = intern(&x.conn, "UTF8_STRING").ok();
    let net_name = intern(&x.conn, "_NET_WM_NAME").ok();
    if let (Some(utf8), Some(name)) = (utf8, net_name) {
        if let Some(r) = x
            .conn
            .get_property(false, window, name, utf8, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            if !r.value.is_empty() {
                return String::from_utf8_lossy(&r.value).into_owned();
            }
        }
    }
    x.conn
        .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default()
}

/// The top-level windows of app `pid` with their titles, topmost first.
fn windows_of(x: &ProbeConn, pid: i32) -> Vec<(Window, String)> {
    x.stack()
        .into_iter()
        .filter(|w| x.pid(*w) == Some(pid))
        .map(|w| (w, window_title(x, w)))
        .collect()
}

/// AT-SPI on one app, for one window.
struct Tree {
    bus: Atspi,
}

impl Tree {
    fn connect() -> Result<Self> {
        let bus = Atspi::connect()
            .map_err(|e| Error::NeedsForeground(format!("no accessibility bus: {e}")))?;
        Ok(Self { bus })
    }

    fn get(&self, e: &Element, iface: &str, prop: &str) -> Option<OwnedValue> {
        self.bus.call(e, PROPERTIES, "Get", &(iface, prop)).ok()
    }

    /// `None` when the app does not answer: it may have any name.
    fn name(&self, e: &Element) -> Option<String> {
        String::try_from(self.get(e, ACCESSIBLE, "Name")?).ok()
    }

    fn role(&self, e: &Element) -> u32 {
        self.bus.role(e).unwrap_or(0)
    }

    fn states(&self, e: &Element) -> Vec<u32> {
        self.bus.state(e).unwrap_or_default()
    }

    /// Whether `e` is the document of a page that is not shown: a browser's other tabs keep
    /// their documents in the tree, under the same window area (Firefox's hit test at a point
    /// went into a hidden "New Tab" page, measured). Only documents: elements scrolled out of
    /// a list are not showing either, and a scroll looks for exactly those.
    fn hidden_document(&self, e: &Element) -> bool {
        matches!(self.role(e), ROLE_DOCUMENT_FRAME | ROLE_DOCUMENT_WEB)
            && !has_state(&self.states(e), STATE_SHOWING)
    }

    fn interfaces(&self, e: &Element) -> Vec<String> {
        self.bus
            .call(e, ACCESSIBLE, "GetInterfaces", &())
            .unwrap_or_default()
    }

    fn children(&self, e: &Element) -> Vec<Element> {
        self.bus.children(e).unwrap_or_default()
    }

    /// Extents relative to the window, as (x, y, width, height).
    fn extents(&self, e: &Element) -> Option<Rect> {
        let (x, y, w, h): (i32, i32, i32, i32) = self
            .bus
            .call(e, COMPONENT, "GetExtents", &(COORD_WINDOW,))
            .ok()?;
        (w > 0 && h > 0).then(|| Rect {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(w),
            height: f64::from(h),
        })
    }

    /// The name of what draws the app of `frame`. `None` when the app does not tell it, also when it
    /// answers with an error.
    fn toolkit(&self, frame: &Element) -> Option<String> {
        let app = self.bus.parent(frame).ok()??;
        String::try_from(self.get(&app, APPLICATION, "ToolkitName")?).ok()
    }

    /// Whether GTK 4 or later draws the app of `frame`. `None` when the app does not answer.
    fn is_gtk4(&self, frame: &Element) -> Option<bool> {
        let app = self.bus.parent(frame).ok()??;
        let told = |prop: &str| -> Option<String> {
            let value: zbus::Result<OwnedValue> =
                self.bus.call(&app, PROPERTIES, "Get", &(APPLICATION, prop));
            match value {
                Ok(v) => Some(String::try_from(v).unwrap_or_default()),
                // An answer too: this toolkit has no such property.
                Err(zbus::Error::MethodError(..)) => Some(String::new()),
                Err(_) => None,
            }
        };
        if !told("ToolkitName")?.trim().eq_ignore_ascii_case("gtk") {
            return Some(false);
        }
        Some(from_gtk4(&told("Version")?))
    }

    /// Where the coordinates that `frame`, the accessible of `window`, and all in it tell relative
    /// to the window are on the root window.
    fn space(&self, x: &ProbeConn, window: Window, frame: &Element) -> Result<WindowSpace> {
        let no_position = || Error::InjectionFailed(format!("window {window} has no position"));
        let corner = window_origin(&x.conn, x.root, window).ok_or_else(no_position)?;
        let gtk4 = self.is_gtk4(frame).ok_or_else(|| {
            Error::NeedsForeground("the app does not tell what draws it".to_string())
        })?;
        if !gtk4 {
            return Ok(WindowSpace::from_corner(corner, false));
        }
        let place: zbus::Result<(i32, i32, i32, i32)> =
            self.bus
                .call(frame, COMPONENT, "GetExtents", &(COORD_SCREEN,));
        // The first versions know their place on the screen and count from the X window's corner.
        if matches!(place, Ok((x, y, _, _)) if (x, y) != (0, 0)) {
            return Ok(WindowSpace::from_corner(corner, true));
        }
        let content = content_rect(&x.conn, x.root, window).ok_or_else(no_position)?;
        self.extents(frame)
            .and_then(|told| WindowSpace::of_gtk4(&content, &told))
            .ok_or_else(|| Error::NeedsForeground("the app tells another window size".to_string()))
    }

    /// The rectangles `e` tells on the root window: its place on the screen, where the toolkit
    /// knows one, and its place in the window.
    fn places(&self, e: &Element, space: &WindowSpace) -> Vec<Rect> {
        let screen = self
            .bus
            .call::<_, (i32, i32, i32, i32)>(e, COMPONENT, "GetExtents", &(COORD_SCREEN,))
            .ok()
            .filter(|(x, y, w, h)| (*x, *y) != (0, 0) && *w > 0 && *h > 0)
            .map(|(x, y, w, h)| Rect {
                x: f64::from(x),
                y: f64::from(y),
                width: f64::from(w),
                height: f64::from(h),
            });
        let inside = self.extents(e).map(|r| space.on_screen(&r));
        screen.into_iter().chain(inside).collect()
    }

    /// Whether a text field under `frame` says that it has the focus, other than `field`, what is
    /// around it and what is in it: a combo box and its entry share one keyboard focus. Looks for
    /// [`FOCUS_BUDGET`] at most, so in a large page it can miss one.
    fn focus_elsewhere(&self, frame: &Element, field: &Element) -> bool {
        let started = Instant::now();
        let around = self.lineage(field, 64);
        let mut queue = std::collections::VecDeque::from([frame.clone()]);
        let mut visited = 0;
        while let Some(e) = queue.pop_front() {
            visited += 1;
            if visited > WALK_NODES || started.elapsed() > FOCUS_BUDGET {
                break;
            }
            if e == *field {
                continue;
            }
            if has_state(&self.states(&e), STATE_FOCUSED)
                && self.is_text_field(&e)
                && !around.contains(&e)
            {
                return true;
            }
            if !self.hidden_document(&e) {
                queue.extend(self.children(&e));
            }
        }
        false
    }

    /// The element and up to `depth` of its ancestors, the element first.
    fn lineage(&self, e: &Element, depth: usize) -> Vec<Element> {
        let mut out = vec![e.clone()];
        while out.len() <= depth {
            match self.bus.parent(out.last().expect("not empty")) {
                Ok(Some(p)) => out.push(p),
                _ => break,
            }
        }
        out
    }

    fn near_password(&self, e: &Element) -> bool {
        self.lineage(e, 3)
            .iter()
            .any(|x| self.role(x) == ROLE_PASSWORD_TEXT)
    }

    /// The accessible window of app `pid` that shows `window`, one of its windows `own`. None when
    /// another could be meant, or something about them is not told.
    fn frame_of(&self, pid: i32, window: Window, own: &[(Window, String)]) -> Option<Element> {
        let app = self.bus.app_of(pid).ok()??;
        let tops = self.bus.children(&app).ok()?.into_iter();
        let tops: Option<Vec<_>> = tops.map(|t| self.name(&t).map(|n| (t, n))).collect();
        shown_as(window, own, tops?, |t| self.bus.role(t).ok())
    }

    /// The deepest element under `frame` at `at` (window coordinates): the toolkit's own hit
    /// test level by level, or with none, a walk of the extents.
    fn element_at(&self, frame: &Element, at: (f64, f64)) -> Option<Element> {
        let mut answers = false;
        for attempt in 0..=HIT_RETRIES {
            if attempt > 0 {
                thread::sleep(HIT_SETTLE);
            }
            match self.told_at(frame, at) {
                Some(e) if self.on_shown_page(&e) => return Some(e),
                Some(_) => answers = true,
                None if self.has_hit_test(frame, at) => answers = true,
                None => break,
            }
        }
        // A toolkit with a hit test names the shown page. A page only the walk finds there may be
        // hidden, whatever it says of itself.
        self.walked_at(frame, at).filter(|e| {
            if answers {
                self.outside_pages(e)
            } else {
                self.on_shown_page(e)
            }
        })
    }

    /// Whether every page around `e` is shown. Asked last, since a page may say so late: on the
    /// first ask after a page opened, the walk came out in Firefox's hidden "New Tab" page, which
    /// lies at the same place, and the press went there (measured).
    fn on_shown_page(&self, e: &Element) -> bool {
        self.around(e).is_some_and(|line| {
            pages_shown(line.iter().map(|x| {
                (self.bus.role(x).ok(), || {
                    self.bus
                        .state(x)
                        .is_ok_and(|s| has_state(&s, STATE_SHOWING))
                })
            }))
        })
    }

    /// Whether the toolkit answers what is at a point, be it with the window itself. On a fresh
    /// page Firefox's first answer is the window, and the next one the button there (measured).
    fn has_hit_test(&self, frame: &Element, at: (f64, f64)) -> bool {
        let point = (at.0.round() as i32, at.1.round() as i32, COORD_WINDOW);
        self.bus
            .call::<_, Element>(frame, COMPONENT, "GetAccessibleAtPoint", &point)
            .is_ok()
    }

    /// Whether `e` lies in no page at all, shown or not.
    fn outside_pages(&self, e: &Element) -> bool {
        self.around(e)
            .is_some_and(|line| pages_shown(line.iter().map(|x| (self.bus.role(x).ok(), || false))))
    }

    /// `e` and everything around it up to the top. None when that cannot be told.
    fn around(&self, e: &Element) -> Option<Vec<Element>> {
        to_the_top(e.clone(), |x| self.bus.parent(x))
    }

    /// What the toolkit's own hit test finds at `at`.
    fn told_at(&self, frame: &Element, at: (f64, f64)) -> Option<Element> {
        let (x, y) = (at.0.round() as i32, at.1.round() as i32);
        let mut current = frame.clone();
        let mut asked = false;
        for _ in 0..64 {
            let next: zbus::Result<Element> = self.bus.call(
                &current,
                COMPONENT,
                "GetAccessibleAtPoint",
                &(x, y, COORD_WINDOW),
            );
            match next {
                Ok(n) if !is_null(&n) && n != current => {
                    if self.hidden_document(&n) {
                        // Into a hidden tab's page: on from the page that is shown there.
                        match self.shown_document_at(frame, at) {
                            Some(d) if d != current => {
                                asked = true;
                                current = d;
                                continue;
                            }
                            _ => {
                                asked = false;
                                break;
                            }
                        }
                    }
                    asked = true;
                    current = n;
                }
                // The app has nothing deeper there. Without its answer nobody knows.
                Ok(_) | Err(zbus::Error::MethodError(..)) => break,
                Err(_) => return None,
            }
        }
        asked.then_some(current)
    }

    fn walked_at(&self, frame: &Element, at: (f64, f64)) -> Option<Element> {
        let started = Instant::now();
        let mut best: Option<(usize, Element)> = None;
        let mut stack = vec![(0usize, frame.clone())];
        let mut visited = 0;
        while let Some((depth, e)) = stack.pop() {
            visited += 1;
            if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
                break;
            }
            if self.hidden_document(&e) {
                continue;
            }
            match self.extents(&e) {
                Some(r) if !r.contains(at.0, at.1) => continue,
                Some(_) if best.as_ref().is_none_or(|(d, _)| depth >= *d) => {
                    best = Some((depth, e.clone()));
                }
                _ => {}
            }
            for c in self.children(&e) {
                stack.push((depth + 1, c));
            }
        }
        best.map(|(_, e)| e)
    }

    /// The shown document under `frame` whose extents hold `at`, breadth first; documents are
    /// not looked into, hidden ones are skipped.
    fn shown_document_at(&self, frame: &Element, at: (f64, f64)) -> Option<Element> {
        let started = Instant::now();
        let mut queue = std::collections::VecDeque::from([frame.clone()]);
        let mut visited = 0;
        while let Some(e) = queue.pop_front() {
            visited += 1;
            if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
                break;
            }
            if is_document(self.role(&e)) {
                let holds = self.extents(&e).is_some_and(|r| r.contains(at.0, at.1));
                if !self.hidden_document(&e) && holds {
                    return Some(e);
                }
                continue;
            }
            queue.extend(self.children(&e));
        }
        None
    }

    /// The lineage of `e` that a press or a menu may act on: up to [`ANCESTORS`] levels, and
    /// never a page's document, a window or the app (a frame's "activate" raises the window:
    /// a press that found no control below once brought Firefox to the front, measured).
    fn controls(&self, e: &Element) -> Vec<Element> {
        self.lineage(e, ANCESTORS)
            .into_iter()
            .take_while(|c| {
                let role = self.role(c);
                !is_document(role)
                    && !matches!(
                        role,
                        ROLE_FRAME
                            | ROLE_WINDOW
                            | ROLE_DIALOG
                            | ROLE_INTERNAL_FRAME
                            | ROLE_APPLICATION
                    )
            })
            .collect()
    }

    /// Every descendant of `root` with extents, in tree order within the walk bounds, with
    /// whether it is a leaf.
    fn framed_descendants(&self, root: &Element) -> Vec<(Element, Rect, bool)> {
        let started = Instant::now();
        let mut out = Vec::new();
        let mut stack: Vec<Element> = self.children(root).into_iter().rev().collect();
        while let Some(e) = stack.pop() {
            if out.len() > WALK_NODES || started.elapsed() > WALK_BUDGET {
                break;
            }
            if self.hidden_document(&e) {
                continue;
            }
            let kids = self.children(&e);
            if let Some(r) = self.extents(&e) {
                out.push((e, r, kids.is_empty()));
            }
            stack.extend(kids.into_iter().rev());
        }
        out
    }

    /// The index of the first action of `e` named one of `names` (in the order of `names`).
    /// By the actions' own names (GetName): the list GetActions gives has the localized names,
    /// which Firefox leaves empty (measured).
    fn action(&self, e: &Element, names: &[&str]) -> Option<i32> {
        let listed: Vec<(String, String, String)> =
            self.bus.call(e, ACTION, "GetActions", &()).ok()?;
        let own: Vec<String> = (0..listed.len() as i32)
            .map(|i| {
                self.bus
                    .call(e, ACTION, "GetName", &(i,))
                    .unwrap_or_default()
            })
            .collect();
        names.iter().find_map(|want| {
            own.iter()
                .zip(&listed)
                .position(|(name, (localized, _, _))| {
                    name.eq_ignore_ascii_case(want) || localized.eq_ignore_ascii_case(want)
                })
                .map(|i| i as i32)
        })
    }

    /// What a click on `e` acts on: the text field it lies in, else the nearest control.
    fn pressed(&self, e: &Element) -> Option<Element> {
        self.field_at(e)
            .or_else(|| self.press_on(e).map(|(c, _)| c))
    }

    /// The nearest control of `e` a press acts on, and the action's index. None as well while a
    /// button or the like lists none of the click actions: Firefox lists none on the first ask of
    /// a fresh page, and what lies around the button is not what a click on it means.
    fn press_on(&self, e: &Element) -> Option<(Element, i32)> {
        nearest_to_press(
            self.controls(e),
            |c| self.action(c, &CLICK_ACTIONS),
            |c| self.role(c),
        )
    }

    fn field_at(&self, e: &Element) -> Option<Element> {
        self.lineage(e, ANCESTORS)
            .into_iter()
            .find(|x| self.is_text_field(x))
    }

    /// The nearest control of `e` with one of the actions `names`, and the action's index.
    fn with_action(&self, e: &Element, names: &[&str]) -> Option<(Element, i32)> {
        self.controls(e)
            .into_iter()
            .find_map(|c| self.action(&c, names).map(|i| (c, i)))
    }

    fn slider_at(&self, e: &Element) -> Option<Element> {
        self.lineage(e, 2)
            .into_iter()
            .find(|x| self.role(x) == ROLE_SLIDER || self.interfaces(x).iter().any(|i| i == VALUE))
    }

    fn do_action(&self, e: &Element, index: i32) -> Result<()> {
        let done: bool = self
            .bus
            .call(e, ACTION, "DoAction", &(index,))
            .map_err(|err| atspi_err("DoAction", err))?;
        if done {
            Ok(())
        } else {
            Err(Error::InjectionFailed("the action was refused".to_string()))
        }
    }

    fn is_text_field(&self, e: &Element) -> bool {
        let role = self.role(e);
        if role == ROLE_ENTRY {
            return true;
        }
        // A text element counts only when editable: Firefox gives a button's label that role,
        // and a press on the button then focused it instead (measured).
        let editable = has_state(&self.states(e), STATE_EDITABLE);
        editable
            && (role == ROLE_TEXT
                || (!matches!(role, ROLE_DOCUMENT_WEB | ROLE_DOCUMENT_FRAME)
                    && self.interfaces(e).iter().any(|i| i == EDITABLE_TEXT)))
    }

    fn text(&self, e: &Element) -> Option<String> {
        self.raw_text(e).map(without_fillers)
    }

    fn raw_text(&self, e: &Element) -> Option<String> {
        self.bus.call(e, TEXT, "GetText", &(0i32, -1i32)).ok()
    }

    /// How `e` counts its offsets while it holds `chars`. None when it holds something else by
    /// now: a count of another text could stand for the wrong unit.
    fn units(&self, e: &Element, chars: &[char]) -> Option<Units> {
        if one_unit_each(chars) {
            return Some(Units::Characters);
        }
        let held: String = chars.iter().collect();
        for _ in 0..UNITS_READS {
            let before = self.raw_text(e)?;
            let count = self
                .get(e, TEXT, "CharacterCount")
                .and_then(|v| i32::try_from(v).ok())
                .and_then(|c| usize::try_from(c).ok());
            let after = self.raw_text(e)?;
            if before == after && without_fillers(after.clone()) == held {
                // Fillers are there to make the offsets those of UTF-16.
                return if after != held {
                    Some(Units::Utf16)
                } else {
                    units_of(count?, chars)
                };
            }
            thread::sleep(VERIFY_POLL);
        }
        None
    }

    /// The offset of `e` that stands behind `before`, the start of the `chars` it holds. None when
    /// the field does not tell how it counts what stands there.
    fn offset(&self, e: &Element, chars: &[char], before: &[char]) -> Option<usize> {
        if one_unit_each(before) {
            return Some(before.len());
        }
        self.units(e, chars).map(|u| u.offset(before))
    }

    /// Where the caret is, for a field that says so, in the field's own units.
    fn caret(&self, e: &Element) -> Option<usize> {
        self.get(e, TEXT, "CaretOffset")
            .and_then(|v| i32::try_from(v).ok())
            .and_then(|c| usize::try_from(c).ok())
    }

    /// What is selected, as [`Tree::selection`] says it.
    fn marked(&self, e: &Element) -> Option<(usize, usize)> {
        Some(self.selection(e, 0)).filter(|(_, n)| *n > 0)
    }

    /// The selection, or with none the caret, in the field's own units as (start, length).
    fn selection(&self, e: &Element, length: usize) -> (usize, usize) {
        let n: i32 = self.bus.call(e, TEXT, "GetNSelections", &()).unwrap_or(0);
        if n > 0 {
            if let Ok((a, b)) = self
                .bus
                .call::<_, (i32, i32)>(e, TEXT, "GetSelection", &(0i32,))
            {
                let (a, b) = (a.min(b).max(0) as usize, a.max(b).max(0) as usize);
                if b > a {
                    return (a, b - a);
                }
            }
        }
        let caret = self.caret(e).unwrap_or(length);
        (caret.min(length), 0)
    }
}

/// What becomes of the selection a field shows after it got the focus.
#[derive(Debug, PartialEq, Eq)]
enum Selection {
    Stays,
    Ends,
    Changed,
}

/// `own` was selected before, while the field had the focus; `now` is.
fn selection_after(own: Option<(usize, usize)>, now: Option<(usize, usize)>) -> Selection {
    match (own, now) {
        (_, None) => Selection::Stays,
        (None, Some(_)) => Selection::Ends,
        (Some(own), Some(now)) if own == now => Selection::Stays,
        (Some(_), Some(_)) => Selection::Changed,
    }
}

/// Where `typed` was added when `now` is `before` with that one character more and nothing else
/// changed.
fn added_at(before: &[char], now: Option<&str>, typed: char) -> Option<usize> {
    let now: Vec<char> = now?.chars().collect();
    if now.len() != before.len() + 1 {
        return None;
    }
    (0..now.len())
        .find(|&i| now[i] == typed && now[..i] == before[..i] && now[i + 1..] == before[i..])
}

/// Whether `version`, GTK's own, is 4 or later. One that cannot be read counts as such: then only
/// what is certain is pressed.
fn from_gtk4(version: &str) -> bool {
    let major = version.trim().split('.').next().unwrap_or_default();
    major.parse::<u32>().map_or(true, |major| major >= 4)
}

/// Whether every character is one unit in UTF-16 too: then every toolkit counts them alike.
fn one_unit_each(chars: &[char]) -> bool {
    chars.iter().all(|c| c.len_utf16() == 1)
}

/// `read` without the invisible U+FEFF that Firefox puts behind every character of two UTF-16
/// units, so that its offsets fit its text. Left as it is unless every such character has one.
fn without_fillers(read: String) -> String {
    const FILLER: char = '\u{FEFF}';
    let mut out = String::with_capacity(read.len());
    let mut chars = read.chars();
    let mut wide = false;
    while let Some(c) = chars.next() {
        out.push(c);
        if c.len_utf16() == 2 {
            wide = true;
            if chars.next() != Some(FILLER) {
                return read;
            }
        }
    }
    if wide {
        out
    } else {
        read
    }
}

/// What a field counts its offsets in. Toolkits differ: GTK counts characters, Firefox and Qt
/// UTF-16 units, so an emoji is one there and two here.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Units {
    Characters,
    Utf16,
}

impl Units {
    fn offset(self, chars: &[char]) -> usize {
        match self {
            Units::Characters => chars.len(),
            Units::Utf16 => chars.iter().map(|c| c.len_utf16()).sum(),
        }
    }

    /// How many of `chars` start before `offset`.
    fn index(self, chars: &[char], offset: usize) -> usize {
        let mut at = 0;
        chars
            .iter()
            .take_while(|c| {
                let before = at < offset;
                at += self.offset(std::slice::from_ref(*c));
                before
            })
            .count()
    }
}

/// The units of a field that holds `chars` and says that these are `count`.
fn units_of(count: usize, chars: &[char]) -> Option<Units> {
    [Units::Characters, Units::Utf16]
        .into_iter()
        .find(|u| u.offset(chars) == count)
}

/// The length `InsertText` takes with `text`: bytes, but UTF-16 units in Qt, which filled up a longer
/// one with what lay behind the text (measured). `None` when `toolkit` is not told.
fn insert_length(text: &str, toolkit: Option<&str>) -> Option<usize> {
    Some(if toolkit?.trim().eq_ignore_ascii_case("qt") {
        text.encode_utf16().count()
    } else {
        text.len()
    })
}

/// Whether the caret a field tells is worth putting back: it moved since it read `earlier`, and to
/// another place than `at`. A field whose reading stands still (Firefox after Ctrl+A, behind another
/// window) says nothing about where the next character goes; the text itself does.
fn strayed(earlier: Option<usize>, now: Option<usize>, at: usize) -> bool {
    now.is_some_and(|c| c != at) && now != earlier
}

/// Whether `c` can become one with the character `before` it. Backspace may take both then.
fn joins(before: Option<char>, c: char) -> bool {
    before == Some('\u{200D}')
        || matches!(c,
        '\u{0300}'..='\u{036F}'
        | '\u{200D}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{1F1E6}'..='\u{1F1FF}'
        | '\u{1F3FB}'..='\u{1F3FF}')
}

/// What one key sent to a field did there.
enum Landed {
    /// The field holds the text with the character in its place.
    Right,
    /// The character stood somewhere else and was taken back: the field is as before.
    TakenBack,
    /// Something else, or the person took over.
    Unclear,
}

/// One window of a background app, as [`background_windows`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub frame: Option<Rect>,
    /// Where the window's document (a browser's page) starts on the root window, when it has
    /// one.
    pub content: Option<Rect>,
}

/// Every top-level window of app `pid`, topmost first.
pub fn background_windows(pid: i32) -> Vec<WindowInfo> {
    let Ok(x) = ProbeConn::open() else {
        return Vec::new();
    };
    let tree = Tree::connect().ok();
    let own = windows_of(&x, pid);
    own.iter()
        .map(|(w, title)| {
            let (w, title) = (*w, title.clone());
            let frame = window_rect(&x.conn, x.root, w);
            let content = tree.as_ref().and_then(|t| {
                let f = t.frame_of(pid, w, &own)?;
                let space = t.space(&x, w, &f).ok()?;
                document_of(t, &f).map(|r| space.on_screen(&r))
            });
            WindowInfo {
                id: w,
                title,
                frame,
                content,
            }
        })
        .collect()
}

/// Which of an app's accessible windows `tops`, each with its name, shows `window`, one of the app's
/// windows `own`, each with its title: the one named like the title, when no other window or
/// accessible has it. Its role does not matter: a message box is an alert, a plain Qt widget shown
/// as a window a filler. An app with one window may name it otherwise: its only accessible, or the
/// only one with a window's role. None in every other case: a press in another window than the one
/// meant hits something else.
fn shown_as<E>(
    window: Window,
    own: &[(Window, String)],
    tops: Vec<(E, String)>,
    role: impl Fn(&E) -> Option<u32>,
) -> Option<E> {
    let (_, title) = own.iter().find(|(w, _)| *w == window)?;
    let (named, rest): (Vec<_>, Vec<_>) = tops
        .into_iter()
        .partition(|(_, name)| !title.is_empty() && name == title);
    if !named.is_empty() {
        let alone = own.iter().filter(|(_, t)| t == title).count() == 1;
        return only(named).filter(|_| alone).map(|(e, _)| e);
    }
    if own.len() != 1 {
        return None;
    }
    if rest.len() == 1 {
        return only(rest).map(|(e, _)| e);
    }
    let mut frames = Vec::new();
    for (e, _) in rest {
        if matches!(role(&e)?, ROLE_FRAME | ROLE_WINDOW | ROLE_DIALOG) {
            frames.push(e);
        }
    }
    only(frames)
}

/// The one element of `all`, if it has just one.
fn only<T>(mut all: Vec<T>) -> Option<T> {
    if all.len() == 1 {
        all.pop()
    } else {
        None
    }
}

/// `e` and its parents up to one that has none. None when a parent is not told, or the top is too
/// far up.
fn to_the_top<E, F>(
    e: E,
    parent: impl Fn(&E) -> std::result::Result<Option<E>, F>,
) -> Option<Vec<E>> {
    let mut line = vec![e];
    while line.len() <= PAGE_DEPTH {
        match parent(line.last().expect("not empty")) {
            Ok(Some(p)) => line.push(p),
            Ok(None) => return Some(line),
            Err(_) => return None,
        }
    }
    None
}

/// Whether no page in `line` is hidden: each element's role, and whether it says that it is
/// showing. One without a role may be a page.
fn pages_shown<S: FnOnce() -> bool>(line: impl IntoIterator<Item = (Option<u32>, S)>) -> bool {
    line.into_iter().all(|(role, showing)| {
        let page = role.is_none_or(|r| {
            matches!(
                r,
                ROLE_DOCUMENT_FRAME | ROLE_DOCUMENT_WEB | ROLE_INTERNAL_FRAME
            )
        });
        !page || showing()
    })
}

/// The first of `controls`, nearest first, that lists a click action. The search ends without one
/// at a control made to be pressed that lists none of them, and at one whose role is not told.
fn nearest_to_press<E>(
    controls: Vec<E>,
    action: impl Fn(&E) -> Option<i32>,
    role: impl Fn(&E) -> u32,
) -> Option<(E, i32)> {
    for c in controls {
        if let Some(i) = action(&c) {
            return Some((c, i));
        }
        let role = role(&c);
        if role == 0 || CONTROL_ROLES.contains(&role) {
            return None;
        }
    }
    None
}

/// The extents of the first document under `frame`, breadth first.
fn is_document(role: u32) -> bool {
    matches!(
        role,
        ROLE_DOCUMENT_WEB | ROLE_DOCUMENT_FRAME | ROLE_DOCUMENT_TEXT
    )
}

fn document_of(t: &Tree, frame: &Element) -> Option<Rect> {
    let started = Instant::now();
    let mut queue = std::collections::VecDeque::from([frame.clone()]);
    let mut visited = 0;
    while let Some(e) = queue.pop_front() {
        visited += 1;
        if visited > WALK_NODES || started.elapsed() > WALK_BUDGET {
            break;
        }
        if is_document(t.role(&e)) {
            if t.hidden_document(&e) {
                continue;
            }
            if let Some(r) = t.extents(&e) {
                return Some(r);
            }
        }
        queue.extend(t.children(&e));
    }
    None
}

/// The field the last background click focused, per window (pid, window id, element): each
/// batch has its own injector, and a window that is not active reports no focused element, so
/// the next batch types into the field the last one focused. The element is an AT-SPI address
/// (bus name and path), which stays valid while the field exists; `field` checks it again.
static LAST_FOCUS: std::sync::Mutex<Option<(i32, Window, Element)>> = std::sync::Mutex::new(None);

/// Background injector for one window of one app; see the module doc.
pub struct BackgroundInjector {
    pid: i32,
    window: Window,
    fuse: Fuse,
    policy: PolicyHandle,
    tree: Option<Tree>,
    x: Option<ProbeConn>,
    frame: Option<Element>,
    /// The field the last click focused.
    focus: Option<Element>,
    meant: Option<Meant>,
}

impl std::fmt::Debug for BackgroundInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundInjector")
            .field("pid", &self.pid)
            .field("window", &self.window)
            .finish()
    }
}

impl BackgroundInjector {
    /// An injector for X window `window_id` of app `pid`, stopped by `fuse`, allowed by `policy`.
    pub fn new(pid: i32, window_id: u32, fuse: Fuse, policy: PolicyHandle) -> Self {
        Self {
            pid,
            window: window_id,
            fuse,
            policy,
            tree: None,
            x: None,
            frame: None,
            focus: None,
            meant: None,
        }
    }

    /// Has every click of the batch refused unless it finds this element.
    pub fn meaning(mut self, meant: Option<Meant>) -> Self {
        self.meant = meant;
        self
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    /// The tree, the window's accessible frame, and where the window is on the root.
    fn reach(&mut self) -> Result<(&Tree, Element, WindowSpace)> {
        if self.x.is_none() {
            self.x = Some(ProbeConn::open().map_err(Error::InjectionFailed)?);
        }
        if self.tree.is_none() {
            self.tree = Some(Tree::connect()?);
        }
        let x = self.x.as_ref().expect("opened above");
        if x.pid(self.window) != Some(self.pid) {
            return Err(Error::InjectionFailed(format!(
                "window {} of pid {} not found",
                self.window, self.pid
            )));
        }
        let tree = self.tree.as_ref().expect("connected above");
        if self.frame.is_none() {
            let own = windows_of(x, self.pid);
            self.frame = Some(tree.frame_of(self.pid, self.window, &own).ok_or_else(|| {
                Error::NeedsForeground(format!(
                    "window {} is not reachable through accessibility",
                    self.window
                ))
            })?);
        }
        let frame = self.frame.clone().expect("found above");
        let space = tree.space(x, self.window, &frame)?;
        Ok((tree, frame, space))
    }

    fn hit(&mut self, at: Point) -> Result<(Element, WindowSpace)> {
        let (tree, frame, space) = self.reach()?;
        let e = tree
            .element_at(&frame, space.inside(at))
            .ok_or_else(|| Error::NeedsForeground(format!("no element at ({}, {})", at.x, at.y)))?;
        if tree.near_password(&e) {
            // A password field that only lies where another one was meant says nothing about that.
            self.proven(&e, &space, at, true)?;
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        Ok((e, space))
    }

    /// Refuses `target`, found at `at`, when what is drawn there may be something else: every place
    /// it may be told at has to lead to `target` too. An element the host named was compared with
    /// the place it was told at, and needs none of this.
    fn certain(
        &self,
        target: &Element,
        at: Point,
        space: &WindowSpace,
        acts_on: impl Fn(&Tree, &Element) -> Option<Element>,
    ) -> Result<()> {
        if !space.vague || self.meant.is_some() {
            return Ok(());
        }
        let t = self.tree();
        let Some(frame) = self.frame.as_ref() else {
            return Err(Error::NeedsForeground(MAYBE_NEIGHBOUR.to_string()));
        };
        // All at once: one after the other they would keep a click waiting.
        let told: Vec<Option<Element>> = thread::scope(|s| {
            let asked: Vec<_> = places_around(space.inside(at))
                .map(|place| s.spawn(move || t.told_at(frame, place)))
                .collect();
            asked
                .into_iter()
                .map(|answer| answer.join().ok().flatten())
                .collect()
        });
        let mut agreeing: Vec<Element> = Vec::new();
        let sure = told.into_iter().all(|e| match e {
            None => false,
            Some(e) if agreeing.contains(&e) => true,
            Some(e) => {
                let leads = acts_on(t, &e).as_ref() == Some(target);
                agreeing.push(e);
                leads
            }
        });
        if sure {
            Ok(())
        } else {
            Err(Error::NeedsForeground(MAYBE_NEIGHBOUR.to_string()))
        }
    }

    /// Refuses `e` unless it is or lies in the element the host means, before it is touched.
    fn proven(&self, e: &Element, space: &WindowSpace, at: Point, password: bool) -> Result<()> {
        let Some(meant) = &self.meant else {
            return Ok(());
        };
        if !meant.frame.contains(at.x, at.y) {
            return Err(Error::NeedsForeground(NOT_THE_MEANT.to_string()));
        }
        let t = self.tree();
        let around: Vec<Rect> = t
            .lineage(e, ANCESTORS)
            .iter()
            .flat_map(|x| t.places(x, space))
            .collect();
        meant.check(&around, password)?;
        match &meant.text {
            Some(text) if !password && t.text(e).as_ref() != Some(text) => {
                Err(Error::InjectionFailed(TEXT_CHANGED.to_string()))
            }
            _ => Ok(()),
        }
    }

    fn tree(&self) -> &Tree {
        self.tree.as_ref().expect("reached before")
    }

    /// Gives `field` the focus inside its window. Chromium activates the whole window when a
    /// field is focused through AT-SPI (measured: the page came over the person's window), so
    /// when another window was in front and the target came forward, the front goes straight
    /// back to that window; the background fuse ignores that moment
    /// ([`returning_foreground`]) instead of taking it for the person bringing the app forward.
    fn focusing(&mut self, field: &Element) {
        let grab = |t: &Tree| {
            let _: zbus::Result<bool> = t.bus.call(field, COMPONENT, "GrabFocus", &());
        };
        let before = self.x.as_ref().and_then(|x| x.active());
        let Some(before) = before.filter(|w| *w != self.window) else {
            grab(self.tree());
            return;
        };
        RETURNING_FOREGROUND.store(true, Ordering::Release);
        grab(self.tree());
        let x = self.x.as_ref().expect("reached before");
        if wait_within(ACTIVATION_WITHIN, || x.active() == Some(self.window)) {
            let _ = activate(x, before, self.window);
            wait_within(RETURN_WITHIN, || x.active() == Some(before));
        }
        RETURNING_FOREGROUND.store(false, Ordering::Release);
    }

    /// Leaves the selection `own` in `field`, to be typed over. Any other is nobody's and a real
    /// click would end it: a field that lost the focus keeps what the app selected as the window
    /// opened, and text would replace it. The caret goes to the end then.
    fn end_selection(&self, field: &Element, own: Option<(usize, usize)>) -> Result<()> {
        let t = self.tree();
        match selection_after(own, t.marked(field)) {
            Selection::Stays => return Ok(()),
            Selection::Ends => {}
            Selection::Changed => {
                return Err(Error::NeedsForeground(SELECTION_CHANGED.to_string()));
            }
        }
        let end: i32 = t
            .get(field, TEXT, "CharacterCount")
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| Error::NeedsForeground(SELECTION_UNTOLD.to_string()))?;
        let _: zbus::Result<bool> = t.bus.call(field, TEXT, "RemoveSelection", &(0i32,));
        let _: zbus::Result<bool> = t.bus.call(field, TEXT, "SetCaretOffset", &(end,));
        if wait_within(VERIFY_WITHIN, || t.marked(field).is_none()) {
            return Ok(());
        }
        Err(Error::NeedsForeground(SELECTION_CHANGED.to_string()))
    }

    fn click(&mut self, at: Point) -> Result<()> {
        let (e, space) = self.hit(at)?;
        let field = self.tree().field_at(&e);
        self.proven(field.as_ref().unwrap_or(&e), &space, at, false)?;
        let t = self.tree();
        if let Some(field) = field {
            self.certain(&field, at, &space, Tree::pressed)?;
            if self.tripped() {
                return Ok(());
            }
            // The focus inside the window; whether the toolkit says it took it changes nothing,
            // the keys that follow go to this field either way.
            let replace = self.meant.as_ref().and_then(|m| m.replace);
            // In a window behind, no field says that it has the focus: a click ends it there.
            let stays = replace.unwrap_or_else(|| has_state(&t.states(&field), STATE_FOCUSED));
            let own = t.marked(&field).filter(|_| stays);
            self.focusing(&field);
            self.end_selection(&field, own)?;
            if replace == Some(true) && own.is_some() && self.tree().marked(&field).is_none() {
                // The text would go beside what it is to replace.
                return Err(Error::NeedsForeground(SELECTION_CHANGED.to_string()));
            }
            self.focus = Some(field.clone());
            *LAST_FOCUS.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((self.pid, self.window, field));
            return Ok(());
        }
        for attempt in 0..=ACTIONS_RETRIES {
            if let Some((c, i)) = t.press_on(&e) {
                self.certain(&c, at, &space, Tree::pressed)?;
                if self.tripped() {
                    return Ok(());
                }
                return t.do_action(&c, i);
            }
            if attempt == ACTIONS_RETRIES || self.tripped() {
                break;
            }
            // Firefox fills in an element's actions lazily: a button listed none on the first
            // ask and "press" on the next (measured).
            thread::sleep(ACTIONS_SETTLE);
        }
        Err(Error::NeedsForeground(
            "no control to press there".to_string(),
        ))
    }

    fn menu(&mut self, at: Point) -> Result<()> {
        let (e, space) = self.hit(at)?;
        self.proven(&e, &space, at, false)?;
        let t = self.tree();
        let (c, i) = t
            .with_action(&e, &MENU_ACTIONS)
            .ok_or_else(|| Error::NeedsForeground("no menu there".to_string()))?;
        self.certain(&c, at, &space, |t, e| {
            t.with_action(e, &MENU_ACTIONS).map(|(c, _)| c)
        })?;
        if self.tripped() {
            return Ok(());
        }
        t.do_action(&c, i)
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<()> {
        let (e, space) = self.hit(from)?;
        let t = self.tree();
        let slider = t.slider_at(&e).ok_or_else(|| {
            Error::NeedsForeground("only sliders can be dragged in the background".to_string())
        })?;
        self.certain(&slider, from, &space, Tree::slider_at)?;
        let number = |prop: &str| {
            t.get(&slider, VALUE, prop)
                .and_then(|v| f64::try_from(v).ok())
        };
        let (Some(f), Some(min), Some(max)) = (
            t.extents(&slider),
            number("MinimumValue"),
            number("MaximumValue"),
        ) else {
            return Err(Error::NeedsForeground(
                "the slider has no extents or range".to_string(),
            ));
        };
        let to = space.inside(to);
        let target = slider_value(f, to.0, to.1, min, max);
        if self.tripped() {
            return Ok(());
        }
        t.bus
            .call::<_, ()>(
                &slider,
                PROPERTIES,
                "Set",
                &(VALUE, "CurrentValue", Value::from(target)),
            )
            .map_err(|err| atspi_err("setting the slider", err))?;
        let step = number("MinimumIncrement").unwrap_or(0.0).abs().max(1.0);
        let started = Instant::now();
        loop {
            let value = number("CurrentValue").unwrap_or(f64::NAN);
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

    fn scroll(&mut self, at: Point, dx: i32, dy: i32) -> Result<()> {
        let (e, _) = self.hit(at)?;
        let tripped = self.tripped();
        let t = self.tree();
        let line = t.lineage(&e, 15);
        for (vertical, lines) in [(true, dy), (false, dx)] {
            if lines == 0 || tripped {
                continue;
            }
            let mut moved = false;
            for container in &line {
                let Some(cr) = t.extents(container) else {
                    continue;
                };
                let items = t.framed_descendants(container);
                let frames: Vec<(Rect, bool)> = items.iter().map(|(_, r, l)| (*r, *l)).collect();
                let Some(i) = scroll_mark(cr, &frames, vertical, lines, LINE) else {
                    continue;
                };
                let (mark, before, _) = &items[i];
                let done: bool = t
                    .bus
                    .call(mark, COMPONENT, "ScrollTo", &(SCROLL_ANYWHERE,))
                    .unwrap_or(false);
                if !done {
                    continue;
                }
                let started = Instant::now();
                while started.elapsed() < VERIFY_WITHIN && !moved {
                    moved = t.extents(mark).is_some_and(|r| r != *before);
                    thread::sleep(VERIFY_POLL);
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

    /// The remembered field, which must still be a non-password element of the target window.
    fn field(&mut self) -> Result<Element> {
        let remembered = || {
            LAST_FOCUS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|(pid, window, _)| *pid == self.pid && *window == self.window)
                .map(|(_, _, e)| e)
        };
        let field =
            self.focus.clone().or_else(remembered).ok_or_else(|| {
                Error::NeedsForeground("nothing has the keyboard focus".to_string())
            })?;
        let (tree, frame, _) = self.reach()?;
        if !tree.lineage(&field, 64).contains(&frame) {
            return Err(Error::NeedsForeground(
                "the keyboard focus is not in the target window".to_string(),
            ));
        }
        if tree.near_password(&field) {
            return Err(Error::PolicyDenied("password field".to_string()));
        }
        if !tree.interfaces(&field).iter().any(|i| i == EDITABLE_TEXT) {
            return Err(Error::NeedsForeground(
                "the field takes no text this way".to_string(),
            ));
        }
        Ok(field)
    }

    /// Replaces the field's selection (with none: `back` characters before the caret and
    /// `forward` after it) with `insert`, and reads the field back.
    fn edit(&mut self, insert: &str, back: usize, forward: usize) -> Result<()> {
        let field = self.field()?;
        if self.tripped() {
            return Ok(());
        }
        let t = self.tree();
        let value = t
            .text(&field)
            .ok_or_else(|| Error::NeedsForeground("the field has no text".to_string()))?;
        let chars: Vec<char> = value.chars().collect();
        let length = chars.len();
        // In the wrong unit, text beside the one meant would be deleted.
        let units = t.units(&field, &chars).ok_or_else(|| {
            Error::NeedsForeground("the field does not tell how it counts its text".to_string())
        })?;
        let (from, marked) = t.selection(&field, units.offset(&chars));
        // What is not told may be a selection, and a caret nobody told is a guess: refused before
        // anything is written, so that a step in front still finds the field as it was.
        if marked == 0 && !chars.is_empty() && !self.tells_selection(&field) {
            return Err(Error::NeedsForeground(SELECTION_UNTOLD.to_string()));
        }
        // The app may select only a moment after the field got the focus.
        if marked > 0
            && self
                .meant
                .as_ref()
                .is_some_and(|m| m.replace == Some(false))
        {
            return Err(Error::NeedsForeground(SELECTION_CHANGED.to_string()));
        }
        let first = units.index(&chars, from);
        let selected = (first, units.index(&chars, from + marked) - first);
        let (start, n) = edit_range(selected, length, back, forward);
        let (begin, end) = (
            units.offset(&chars[..start]),
            units.offset(&chars[..start + n]),
        );
        let size = if insert.is_ascii() {
            insert.len()
        } else {
            let toolkit = self.frame.as_ref().and_then(|f| t.toolkit(f));
            insert_length(insert, toolkit.as_deref()).ok_or_else(|| {
                Error::NeedsForeground("the app does not tell what draws it".to_string())
            })?
        };
        if n > 0 {
            let done: bool = t
                .bus
                .call(
                    &field,
                    EDITABLE_TEXT,
                    "DeleteText",
                    &(begin as i32, end as i32),
                )
                .map_err(|e| atspi_err("DeleteText", e))?;
            if !done {
                return Err(Error::InjectionFailed(
                    "the field refused the deletion".to_string(),
                ));
            }
        }
        if !insert.is_empty() {
            let done: bool = t
                .bus
                .call(
                    &field,
                    EDITABLE_TEXT,
                    "InsertText",
                    &(begin as i32, insert, size as i32),
                )
                .map_err(|e| atspi_err("InsertText", e))?;
            if !done {
                return Err(Error::InjectionFailed(
                    "the field refused the text".to_string(),
                ));
            }
        }
        let mut want: String = chars[..start].iter().collect();
        want.push_str(insert);
        want.extend(&chars[start + n..]);
        let sent = want.replace("\r\n", "\n");
        let reads = |t: &Tree| -> Option<String> {
            let started = Instant::now();
            loop {
                let now = t.text(&field);
                if now.as_deref() == Some(want.as_str()) || started.elapsed() > VERIFY_WITHIN {
                    return now;
                }
                thread::sleep(VERIFY_POLL);
            }
        };
        let mut now = reads(t);
        let mut keys_out = false;
        if now.as_deref() == Some(value.as_str()) && !self.tripped() {
            // The edit changed nothing: a background Firefox page answers InsertText with
            // success and keeps its text (measured). The whole new text, once.
            let _: zbus::Result<bool> =
                t.bus
                    .call(&field, EDITABLE_TEXT, "SetTextContents", &(want.as_str(),));
            now = reads(t);
        }
        // Keys replace what is selected, and a page can select its text while its window is behind:
        // Firefox went on telling the caret and no selection then (measured). So keys go only into
        // a field that was empty, where all that can be replaced is ours.
        if now.as_deref() == Some(value.as_str()) && chars.is_empty() && !self.tripped() {
            let (read, out) = self.send_text(&field, insert)?;
            now = read;
            keys_out = out;
            // The person took over: the batch reports that, whatever is in the field by now.
            if self.tripped() {
                return Ok(());
            }
        }
        match now {
            Some(got) if got == want || got == sent => {
                if !insert.is_empty() && !keys_out {
                    // A caret at the very place of the text stays in front of it (GTK 4, measured),
                    // and the next text would stand before this one.
                    let shown = if got == want {
                        insert.to_string()
                    } else {
                        insert.replace("\r\n", "\n")
                    };
                    let added: Vec<char> = shown.chars().collect();
                    // Asked anew: a field without an emoji did not show how it counts one, and one
                    // place too early the next text went between two characters (Qt, measured).
                    let held: Vec<char> = got.chars().collect();
                    let behind = held
                        .get(..start + added.len())
                        .and_then(|before| self.tree().offset(&field, &held, before))
                        .ok_or(Error::Unconfirmed(CARET_UNTOLD))?;
                    let _: zbus::Result<bool> =
                        self.tree()
                            .bus
                            .call(&field, TEXT, "SetCaretOffset", &(behind as i32,));
                }
                Ok(())
            }
            // Still the text it had: nothing happened, so a borrowed step can do it.
            Some(got) if got == value && !keys_out => Err(Error::NeedsForeground(
                "the field takes no text while its window is in the background".to_string(),
            )),
            // Deleting has nothing that could stand there twice.
            _ if insert.is_empty() => Err(Error::InjectionFailed(
                "the field did not take the change".to_string(),
            )),
            Some(_) => Err(Error::Unconfirmed(MISSING_TEXT)),
            None => Err(Error::Unconfirmed(UNREADABLE_TEXT)),
        }
    }

    /// Whether `field` says that nothing is selected in it and where its caret is.
    fn tells_selection(&self, field: &Element) -> bool {
        let t = self.tree();
        let n: zbus::Result<i32> = t.bus.call(field, TEXT, "GetNSelections", &());
        matches!(n, Ok(0)) && t.caret(field).is_some()
    }

    /// Puts the caret of `field` at offset `at` and waits until it is there. False when it
    /// reads elsewhere in the end. A field that does not say where its caret is gets the wait only.
    fn place_caret(&self, field: &Element, at: usize) -> bool {
        let t = self.tree();
        let _: zbus::Result<bool> = t.bus.call(field, TEXT, "SetCaretOffset", &(at as i32,));
        // What is read right away can still be the old place, or the same number from before.
        thread::sleep(CARET_SETTLE);
        self.caret_stays(field, at)
    }

    /// Whether the caret of `field` is read at offset `at` several times in a row.
    fn caret_stays(&self, field: &Element, at: usize) -> bool {
        let mut row = 0;
        let started = Instant::now();
        loop {
            match self.tree().caret(field) {
                None => return true,
                Some(caret) if caret == at => row += 1,
                Some(_) => row = 0,
            }
            if row == CARET_READS {
                return true;
            }
            if self.tripped() || started.elapsed() > VERIFY_WITHIN {
                return false;
            }
            thread::sleep(VERIFY_POLL);
        }
    }

    /// Waits until `field` holds `want`, and returns what it holds in the end. A busy app shows
    /// the keys late: the wait starts anew whenever the field changes.
    fn await_text(&self, field: &Element, want: &str, patience: Duration) -> Option<String> {
        let begun = Instant::now();
        let mut since = begun;
        let mut now = None;
        loop {
            let read = self.tree().text(field);
            if read != now {
                since = Instant::now();
                now = read;
            }
            if now.as_deref() == Some(want)
                || self.tripped()
                || since.elapsed() > patience
                || begun.elapsed() > KEYS_WITHIN
            {
                return now;
            }
            thread::sleep(VERIFY_POLL);
        }
    }

    /// Types `c` at `at` of a field that holds `chars` and looks where it went. One character
    /// at another place is taken back where the field tells its caret (Firefox behind another
    /// window does not; measured).
    fn send_one(
        &self,
        keys: &mut LinuxInjector,
        field: &Element,
        c: char,
        chars: &[char],
        at: usize,
    ) -> Result<(Landed, Option<String>)> {
        keys.inject(&Action::TypeText(c.to_string()))?;
        let mut want: String = chars[..at].iter().collect();
        want.push(c);
        want.extend(&chars[at..]);
        let now = self.await_text(field, &want, FIRST_KEY_WITHIN);
        if now.as_deref() == Some(want.as_str()) {
            return Ok((Landed::Right, now));
        }
        // In a field that was empty there is no other place.
        let Some(i) = added_at(chars, now.as_deref(), c).filter(|_| !chars.is_empty()) else {
            return Ok((Landed::Unclear, now));
        };
        // Backspace takes what stands before the caret, so only where the caret is really read
        // behind our character: one of ours too many is better than one of theirs gone.
        let mut held = chars.to_vec();
        held.insert(i, c);
        let behind = self.tree().offset(field, &held, &held[..=i]);
        let Some(behind) = behind.filter(|_| !joins(i.checked_sub(1).map(|b| held[b]), c)) else {
            return Ok((Landed::Unclear, now));
        };
        if self.tripped()
            || !self.place_caret(field, behind)
            || self.tree().caret(field) != Some(behind)
        {
            return Ok((Landed::Unclear, now));
        }
        let back = keys.inject(&Action::Key {
            key: "Backspace".to_string(),
            modifiers: Modifiers::default(),
        });
        if back.is_err() {
            return Ok((Landed::Unclear, now));
        }
        let before: String = chars.iter().collect();
        let now = self.await_text(field, &before, VERIFY_WITHIN);
        let landed = if now.as_deref() == Some(before.as_str()) {
            Landed::TakenBack
        } else {
            Landed::Unclear
        };
        Ok((landed, now))
    }

    /// Types `insert` into a field that is empty, as key events sent to its window
    /// (Firefox takes these in the background, and no accessibility edit at all; measured).
    /// The first two characters go alone: the first has to show up in this field, so that keys that
    /// end up anywhere else stop there, and the second shows that the caret stayed behind the first.
    /// Where a character went is read from the text; what the field says of its caret stops nothing.
    /// Returns what the field holds afterwards, and whether keys went out that were not seen to be
    /// taken back: then text may be there although the field reads as before.
    fn send_text(&mut self, field: &Element, insert: &str) -> Result<(Option<String>, bool)> {
        let insert = insert.replace("\r\n", "\n");
        let multi_line = has_state(&self.tree().states(field), STATE_MULTI_LINE);
        // Return in a one-line field may submit its form, and Tab leaves the field.
        if insert.is_empty()
            || insert
                .chars()
                .any(|c| c.is_control() && !(c == '\n' && multi_line))
        {
            return Ok((self.tree().text(field), false));
        }
        self.focusing(field);
        // No caret is set: an empty field has one place only, and a caret set late would come
        // between two characters.
        thread::sleep(CARET_SETTLE);
        // The page may fill the field as it gets the focus.
        let read = self.tree().text(field);
        if self.tripped() || read.as_deref() != Some("") {
            return Ok((read, false));
        }
        // Not every app says so behind another window; one that did has to go on saying it.
        let focused = |t: &Tree| has_state(&t.states(field), STATE_FOCUSED);
        let told_focus = focused(self.tree());
        // Without its word the first character is the test, but not when another field has the keys.
        if let Some(frame) = self.frame.as_ref().filter(|_| !told_focus) {
            if self.tree().focus_elsewhere(frame, field) {
                return Err(Error::NeedsForeground(
                    "another field of the window has the keyboard focus".to_string(),
                ));
            }
        }
        let mut keys = LinuxInjector::to_window(self.fuse.clone(), self.window);
        let mut holds = Vec::new();
        let mut at = 0;
        let mut now = None;
        let mut typed = 0;
        for (n, c) in insert.chars().take(2).enumerate() {
            if self.tripped() {
                return Ok((now, n > 0));
            }
            let earlier = self.tree().caret(field);
            let mut again = n > 0;
            loop {
                let (landed, read) = match self.send_one(&mut keys, field, c, &holds, at) {
                    // The first character stands in the field: typed again, it would be there twice.
                    Err(_) if n > 0 => return Err(Error::Unconfirmed(MISSING_TEXT)),
                    other => other?,
                };
                now = read;
                match landed {
                    Landed::Right => break,
                    // The caret was moved after the first key: put back, once.
                    Landed::TakenBack
                        if again
                            && self
                                .tree()
                                .offset(field, &holds, &holds[..at])
                                .is_some_and(|b| self.place_caret(field, b)) =>
                    {
                        again = false;
                    }
                    Landed::TakenBack => return Ok((now, n > 0)),
                    Landed::Unclear => return Ok((now, true)),
                }
            }
            holds.insert(at, c);
            at += 1;
            typed += c.len_utf8();
            if typed < insert.len() {
                // The caret gets time to follow, and is put back where it went elsewhere. A reading
                // that stands still stops nothing: this character stands in its place, and half a
                // text helps nobody.
                if let Some(b) = self.tree().offset(field, &holds, &holds[..at]) {
                    if !self.caret_stays(field, b) && strayed(earlier, self.tree().caret(field), b)
                    {
                        self.place_caret(field, b);
                    }
                }
                // Another field may have the keyboard by now.
                if told_focus && !focused(self.tree()) {
                    return Ok((now, true));
                }
            }
        }
        let rest = &insert[typed..];
        if rest.is_empty() || self.tripped() {
            return Ok((now, true));
        }
        if keys.inject(&Action::TypeText(rest.to_string())).is_err() {
            // Some of it stands in the field: typed again, it would be there twice.
            return Err(Error::Unconfirmed(MISSING_TEXT));
        }
        let mut want: String = holds[..at].iter().collect();
        want.push_str(rest);
        want.extend(&holds[at..]);
        Ok((self.await_text(field, &want, VERIFY_WITHIN), true))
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
                let field = self.field()?;
                let t = self.tree();
                if has_state(&t.states(&field), STATE_MULTI_LINE) {
                    self.edit("\n", 0, 0)
                } else if let Some(i) = t.action(&field, &["activate"]) {
                    t.do_action(&field, i)
                } else {
                    Err(Error::NeedsForeground(
                        "Return in this field needs the foreground".to_string(),
                    ))
                }
            }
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

// ---------------------------------------------------------------------------------------------
// Borrowing the foreground
// ---------------------------------------------------------------------------------------------

/// What one borrow cost; the same fields as the macOS report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorrowReport {
    pub front: Option<i32>,
    /// Always false: X11 desktops are not switched.
    pub other_space: bool,
    pub activate_ms: u64,
    pub step_ms: u64,
    pub restore_ms: u64,
    pub restored: bool,
    /// How the window came forward: `_NET_ACTIVE_WINDOW`, as a pager asks.
    pub how: &'static str,
}

const SWITCH_WITHIN: Duration = Duration::from_millis(1500);
/// How long a focus may take to bring its window forward, for the front to be handed back.
const ACTIVATION_WITHIN: Duration = Duration::from_millis(150);
/// How long the window that was in front gets to come back after a focus raised the target.
const RETURN_WITHIN: Duration = Duration::from_millis(500);

/// Set while a background focus may have raised its window and the front is being handed back
/// (see [`BackgroundInjector::focusing`]).
static RETURNING_FOREGROUND: AtomicBool = AtomicBool::new(false);

/// Whether a background focus is handing the front back right now: the background fuse must not
/// take its target coming forward then for the person bringing it to the front.
pub fn returning_foreground() -> bool {
    RETURNING_FOREGROUND.load(Ordering::Acquire)
}
const SWITCH_POLL: Duration = Duration::from_millis(10);
const SETTLE: Duration = Duration::from_millis(60);
/// `_NET_ACTIVE_WINDOW` source indication of a pager: window managers apply no focus-stealing
/// prevention to it.
const SOURCE_PAGER: u32 = 2;

fn ms(d: Duration) -> u64 {
    d.as_millis().min(u128::from(u64::MAX)) as u64
}

/// Asks the window manager to activate `window` (raise and focus it).
fn activate(x: &ProbeConn, window: Window, current: Window) -> Result<()> {
    let event = ClientMessageEvent::new(
        32,
        window,
        x.atoms.active_window,
        [SOURCE_PAGER, x11rb::CURRENT_TIME, current, 0, 0],
    );
    x.conn
        .send_event(
            false,
            x.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .map_err(|e| Error::InjectionFailed(format!("activating window {window}: {e}")))?;
    x.conn
        .flush()
        .map_err(|e| Error::InjectionFailed(format!("activating window {window}: {e}")))?;
    Ok(())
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

/// Brings X window `window` of app `pid` forward, runs `step`, and gives the foreground and
/// the pointer back unless the person took over (`fuse` tripped on their input). Refused under
/// Wayland, where a client cannot activate another's window.
pub fn borrow_foreground<R>(
    pid: i32,
    window: u32,
    fuse: &Fuse,
    step: impl FnOnce() -> R,
) -> Result<(R, BorrowReport)> {
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland")) {
        return Err(Error::Unsupported("borrowing the foreground under Wayland"));
    }
    let started = Instant::now();
    let x = ProbeConn::open().map_err(Error::InjectionFailed)?;
    if x.pid(window) != Some(pid) {
        return Err(Error::InjectionFailed(format!(
            "window {window} of pid {pid} not found"
        )));
    }
    let front_window = x.active();
    let front = front_window.and_then(|w| x.pid(w));
    let home = x
        .conn
        .query_pointer(x.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| Point {
            x: f64::from(r.root_x),
            y: f64::from(r.root_y),
        });
    let taken = || matches!(fuse.state(), FuseState::Tripped(_));
    activate(&x, window, front_window.unwrap_or(0))?;
    let forward = wait_within(SWITCH_WITHIN, || x.active() == Some(window) || taken());
    if !forward || (!taken() && x.active() != Some(window)) {
        return Err(Error::InjectionFailed(format!(
            "window {window} of pid {pid} did not come forward"
        )));
    }
    if !taken() {
        thread::sleep(SETTLE);
    }
    let activate_ms = ms(started.elapsed());

    let stepped = Instant::now();
    let out = step();
    let step_ms = ms(stepped.elapsed());

    let restoring = Instant::now();
    let took_over = matches!(fuse.state(), FuseState::Tripped(TripReason::UserInput));
    let mut restored = false;
    if !took_over {
        let back = match front_window {
            Some(f) if f != window => {
                activate(&x, f, window).is_ok()
                    && wait_within(SWITCH_WITHIN, || x.active() == Some(f))
            }
            _ => true,
        };
        // An XTEST move registered as ours, so the guard does not take it for the person.
        let warped = home.is_some_and(|p| {
            let mut mover = LinuxInjector::new(Fuse::new());
            mover.move_to(p).is_ok()
        });
        restored = back && warped;
    }
    Ok((
        out,
        BorrowReport {
            front,
            other_space: false,
            activate_ms,
            step_ms,
            restore_ms: ms(restoring.elapsed()),
            restored,
            how: "_NET_ACTIVE_WINDOW",
        },
    ))
}

// ---------------------------------------------------------------------------------------------
// The person's clicks, for the background fuse
// ---------------------------------------------------------------------------------------------

/// Which window the person last pressed a mouse button in. The listener only counts presses
/// (raw events carry no position); the window under the pointer is looked up when the count
/// changes.
#[derive(Clone)]
pub struct ClickWatch {
    clicks: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// The listener's clock and its stamp of the last human input (milliseconds plus one).
    started: Instant,
    last_human_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    seen: std::sync::Arc<std::sync::Mutex<(u32, u32, Option<ProbeConn>)>>,
}

impl std::fmt::Debug for ClickWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickWatch").finish_non_exhaustive()
    }
}

impl ClickWatch {
    pub(crate) fn new(
        clicks: std::sync::Arc<std::sync::atomic::AtomicU32>,
        started: Instant,
        last_human_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            clicks,
            started,
            last_human_ms,
            seen: std::sync::Arc::new(std::sync::Mutex::new((0, 0, None))),
        }
    }

    /// Time since the last human input; `None` when there was none.
    pub fn human_idle(&self) -> Option<Duration> {
        match self
            .last_human_ms
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            stamp => Some(
                self.started
                    .elapsed()
                    .saturating_sub(Duration::from_millis(stamp - 1)),
            ),
        }
    }

    /// The number of human presses so far and the client window under the pointer at the last
    /// one; 0 when none.
    pub fn last(&self) -> (u32, u32) {
        let count = self.clicks.load(std::sync::atomic::Ordering::Acquire);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if count == 0 || count == seen.0 {
            return (count, seen.1);
        }
        if seen.2.is_none() {
            seen.2 = ProbeConn::open().ok();
        }
        let window = seen.2.as_ref().and_then(|x| {
            let p = x.conn.query_pointer(x.root).ok()?.reply().ok()?;
            x.stack()
                .into_iter()
                .find(|w| x.viewable(*w) && !x.hidden(*w) && x.contains(*w, p.root_x, p.root_y))
        });
        seen.0 = count;
        seen.1 = window.unwrap_or(0);
        (seen.0, seen.1)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        added_at, from_gtk4, insert_length, joins, nearest_to_press, pages_shown, selection_after,
        shown_as, strayed, to_the_top, units_of, without_edges, without_fillers, Rect, Selection,
        Units,
    };

    #[test]
    fn only_a_selection_made_on_purpose_is_typed_over() {
        let all = Some((0, 8));
        assert_eq!(selection_after(None, None), Selection::Stays);
        assert_eq!(selection_after(all, all), Selection::Stays);
        // Left from when the window opened, or made by the app as the field got the focus.
        assert_eq!(selection_after(None, all), Selection::Ends);
        // Another part than the one chosen must not be replaced.
        assert_eq!(selection_after(Some((2, 3)), all), Selection::Changed);
        assert_eq!(selection_after(all, None), Selection::Stays);
    }

    #[test]
    fn nothing_on_a_hidden_page_is_taken() {
        const SECTION: u32 = 85;
        let shown = |line: &[(Option<u32>, bool)]| {
            pages_shown(line.iter().map(|&(role, showing)| (role, move || showing)))
        };
        let page = |showing| (Some(super::ROLE_DOCUMENT_WEB), showing);
        let frame = |showing| (Some(super::ROLE_INTERNAL_FRAME), showing);
        let window = (Some(super::ROLE_FRAME), true);
        assert!(shown(&[
            (Some(SECTION), true),
            page(true),
            frame(true),
            window
        ]));
        assert!(!shown(&[(Some(SECTION), true), page(false), window]));
        assert!(!shown(&[
            (Some(SECTION), true),
            page(true),
            frame(false),
            window
        ]));
        // What is no page may leave that out.
        assert!(shown(&[(Some(SECTION), false), window]));
        // Found by the walk alone: in no page, or in one that only says it is shown.
        let outside = |line: &[(Option<u32>, bool)]| {
            pages_shown(line.iter().map(|&(role, _)| (role, || false)))
        };
        assert!(outside(&[(Some(SECTION), true), window]));
        assert!(!outside(&[(Some(SECTION), true), page(true), window]));
        // No answer.
        assert!(!shown(&[(Some(SECTION), true), (None, false), window]));
    }

    #[test]
    fn the_length_of_a_text_is_counted_as_the_toolkit_does() {
        assert_eq!(insert_length("你好", Some("Qt")), Some(2));
        assert_eq!(insert_length("a🙂b", Some("qt")), Some(4));
        assert_eq!(insert_length("你好", Some("gtk")), Some(6));
        assert_eq!(insert_length("你好", Some("")), Some(6));
        assert_eq!(insert_length("你好", None), None);
    }

    #[test]
    fn a_window_is_taken_only_when_no_other_can_be_meant() {
        const ALERT: u32 = 2;
        const FILLER: u32 = 20;
        const MENU: u32 = 33;
        let frame = super::ROLE_FRAME;
        // The accessible taken for the first of the X windows titled `own`.
        let find = |own: &[&str], tops: &[(&str, u32)]| {
            let own: Vec<_> = (1u32..).zip(own.iter().map(|t| t.to_string())).collect();
            let named = tops.iter().enumerate();
            let named = named.map(|(i, (n, _))| (i, n.to_string())).collect();
            shown_as(1, &own, named, |i| Some(tops[*i].1).filter(|r| *r != 0))
        };
        // By its title, whatever its role.
        let both = [("Editor", frame), ("Save as", ALERT)];
        assert_eq!(find(&["Save as", "Editor"], &both), Some(1));
        assert_eq!(find(&["Editor", "Save as"], &both), Some(0));
        let qt = [("Tool", FILLER), ("Ask", super::ROLE_DIALOG)];
        assert_eq!(find(&["Tool", "Ask"], &qt), Some(0));
        assert_eq!(find(&["Tool"], &[("Tool", FILLER)]), Some(0));
        // A box without a title, or one the app does not tell of, is not the window beside it.
        let untitled_box = [("Editor", frame), ("", ALERT)];
        assert_eq!(find(&["", "Editor"], &untitled_box), None);
        assert_eq!(find(&["Editor", "Editor"], &untitled_box), None);
        assert_eq!(find(&["Save as", "Editor"], &both[..1]), None);
        assert_eq!(find(&["save as", "Editor"], &both), None);
        // Two of one title, on either side.
        let twins = [("Untitled", frame), ("Untitled", frame)];
        assert_eq!(find(&["Untitled", "Untitled"], &twins), None);
        assert_eq!(find(&["Untitled"], &twins), None);
        assert_eq!(find(&["Untitled", "Untitled"], &twins[..1]), None);
        // The app's only window may have another name, with a menu beside it too.
        assert_eq!(find(&["a.txt"], &both[..1]), Some(0));
        assert_eq!(find(&[""], &[("", frame)]), Some(0));
        let menu = [("", MENU), ("Page - Work", frame)];
        assert_eq!(find(&["Page"], &menu), Some(1));
        assert_eq!(find(&["Page"], &twins), None);
        // Something is not told.
        assert_eq!(find(&["Page"], &[("", 0), menu[1]]), None);
        assert_eq!(find(&["Page"], &[]), None);
        assert_eq!(find(&[], &both[..1]), None);
    }

    #[test]
    fn a_way_to_the_top_with_a_gap_is_none() {
        let up = |x: &usize| Ok::<_, ()>(x.checked_sub(1));
        assert_eq!(to_the_top(2, up), Some(vec![2, 1, 0]));
        assert_eq!(
            to_the_top(2, |x| if *x == 1 { Err(()) } else { up(x) }),
            None
        );
        assert!(to_the_top(super::PAGE_DEPTH - 1, up).is_some());
        assert_eq!(to_the_top(super::PAGE_DEPTH + 1, up), None);
    }

    #[test]
    fn a_button_that_lists_no_action_yet_is_not_climbed_past() {
        const LABEL: u32 = 29;
        const BUTTON: u32 = 43;
        const BOX: u32 = 39;
        let press = |line: &[(u32, Option<i32>)]| {
            nearest_to_press(line.to_vec(), |c| c.1, |c| c.0).map(|((role, _), i)| (role, i))
        };
        let label = (LABEL, None);
        assert_eq!(press(&[label, (BUTTON, None), (BOX, Some(0))]), None);
        assert_eq!(
            press(&[label, (BUTTON, Some(1)), (BOX, Some(0))]),
            Some((BUTTON, 1))
        );
        assert_eq!(press(&[label, (0, None), (BOX, Some(0))]), None);
        // Nothing to press by itself lies in between.
        assert_eq!(press(&[label, (BOX, Some(0))]), Some((BOX, 0)));
        assert_eq!(press(&[label, (BOX, None)]), None);
    }

    #[test]
    fn added_at_finds_one_added_character_only() {
        let field: Vec<char> = "ab张".chars().collect();
        assert_eq!(added_at(&field, Some("ab张c"), 'c'), Some(3));
        assert_eq!(added_at(&field, Some("cab张"), 'c'), Some(0));
        // Beside an equal one either place is the same text.
        assert_eq!(added_at(&field, Some("abb张"), 'b'), Some(1));
        assert_eq!(added_at(&field, Some("ab张"), 'c'), None);
        assert_eq!(added_at(&field, Some("abc"), 'c'), None);
        assert_eq!(added_at(&field, Some("xb张c"), 'c'), None);
        assert_eq!(added_at(&field, None, 'c'), None);
    }

    #[test]
    fn the_shadow_is_taken_off_on_all_four_sides() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let outer = rect(100.0, 100.0, 721.0, 422.0);
        assert_eq!(
            without_edges(outer, &[61, 60, 55, 67]),
            rect(161.0, 155.0, 600.0, 300.0)
        );
        assert_eq!(without_edges(outer, &[]), outer);
        assert_eq!(without_edges(outer, &[61, 60]), outer);
    }

    #[test]
    fn only_a_known_older_version_is_not_gtk4() {
        assert!(from_gtk4("4.22.4") && from_gtk4("5.0") && from_gtk4(""));
        assert!(!from_gtk4("3.24.49") && !from_gtk4("2.24"));
    }

    #[test]
    fn a_caret_that_stands_still_or_is_not_told_did_not_stray() {
        // Behind the character, not told at all, and the same reading as before the key.
        assert!(!strayed(Some(0), Some(1), 1));
        assert!(!strayed(None, None, 1));
        assert!(!strayed(Some(0), Some(0), 1));
        // It followed, but to somewhere else.
        assert!(strayed(Some(3), Some(0), 4));
        assert!(strayed(None, Some(0), 1));
    }

    #[test]
    fn a_field_tells_its_units_by_how_many_it_counts() {
        let chars: Vec<char> = "a😀𠮷b".chars().collect();
        assert_eq!(units_of(4, &chars), Some(Units::Characters));
        assert_eq!(units_of(6, &chars), Some(Units::Utf16));
        assert_eq!(units_of(5, &chars), None);
        assert_eq!(units_of(3, &['a', '张', 'é']), Some(Units::Characters));
    }

    #[test]
    fn units_turn_offsets_into_places_and_back() {
        let chars: Vec<char> = "a😀𠮷b".chars().collect();
        for (i, offset) in [0, 1, 3, 5, 6].into_iter().enumerate() {
            assert_eq!(Units::Utf16.offset(&chars[..i]), offset);
            assert_eq!(Units::Utf16.index(&chars, offset), i);
            assert_eq!(Units::Characters.index(&chars, i), i);
        }
        // Past the end is the end.
        assert_eq!(Units::Utf16.index(&chars, 9), 4);
    }

    #[test]
    fn fillers_go_only_when_every_wide_character_has_one() {
        let plain = |s: &str| without_fillers(s.to_string());
        assert_eq!(plain("😀\u{FEFF} 你好𠮷\u{FEFF}"), "😀 你好𠮷");
        assert_eq!(plain("😀 𠮷\u{FEFF}"), "😀 𠮷\u{FEFF}");
        assert_eq!(plain("😀"), "😀");
        assert_eq!(plain("a\u{FEFF}b"), "a\u{FEFF}b");
        // One that stood in the text already stays.
        assert_eq!(plain("😀\u{FEFF}\u{FEFF}"), "😀\u{FEFF}");
    }

    #[test]
    fn joining_characters_are_known() {
        for c in ['\u{200D}', '\u{FE0F}', '\u{1F1E8}', '\u{1F3FD}', '\u{0301}'] {
            assert!(joins(Some('a'), c));
        }
        for c in ['a', '张', '😀', '𠮷'] {
            assert!(!joins(Some('😀'), c));
            assert!(!joins(None, c));
            // In the middle of a family.
            assert!(joins(Some('\u{200D}'), c));
        }
    }
}
