//! macOS synthetic input: every posted event carries `INJECT_MAGIC` so the
//! listener can tell our injections from the user's input.
//!
//! Text goes in as key events carrying the characters, unless the current keyboard input
//! source is an input method (Pinyin, Rime, Kotoeri...). An input method takes those events
//! into its composition and nothing reaches the field (measured with Rime: Safari got no text,
//! VS Code only the part typed before it switched to Chinese). Switching the input source is
//! not an option when no plain keyboard layout is enabled, so the text is pasted instead: the
//! pasteboard is saved, the text is put there marked transient and concealed (clipboard
//! managers skip it), Cmd+V is posted, and the old contents come back once the pasted line
//! stands before the caret. A caret that merely moved is no sign of that: the app may still be
//! busy with the key before the paste (Cmd+A, Return), and with the old contents back too early
//! it pastes those instead of the line. A line that is not seen to arrive ends the batch as
//! "not confirmed". Line breaks are still Return key presses, so a typed "\n" keeps its
//! meaning. Nothing is pasted while the focused element is known to take no text (Cmd+V is a
//! command there). Text of
//! digits only is pressed key by key instead, which input methods let through.

use std::cell::Cell;
use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::sel;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardAccessBehavior, NSPasteboardItem, NSPasteboardTypeString,
};
use objc2_foundation::{NSArray, NSData, NSString};

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton,
    CGPreflightPostEventAccess, CGRequestPostEventAccess, CGScrollEventUnit,
};

use super::probe::{focus_takes_text, focus_text, FocusText};
use crate::input_guard::{Action, Fuse, Injector, Modifiers, MouseButton, Point, INJECT_MAGIC};
use crate::{Error, Result};

/// Timing between synthetic events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    /// Pause after every posted event.
    pub between_events: Duration,
    /// Pause between the clicks of a multi-click.
    pub between_clicks: Duration,
    /// Number of intermediate points in a drag.
    pub drag_steps: u32,
    /// Pause with the button still held at a drag's end, before the release. Chromium merges
    /// pointer moves into one per frame; a release right behind the last move left a range
    /// thumb at 89 of 100 (Electron on macOS, every run). A hand rests there too.
    pub before_release: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            between_events: Duration::from_millis(4),
            between_clicks: Duration::from_millis(40),
            drag_steps: 12,
            before_release: Duration::from_millis(40),
        }
    }
}

/// Returns whether this process may post synthetic events. On macOS 27.3 this
/// is granted under "System & App Protection Override" and cannot be requested
/// from code.
pub fn post_permission_granted() -> bool {
    CGPreflightPostEventAccess()
}

/// Asks macOS for permission to post synthetic events and returns the current
/// state. Older systems show a prompt; macOS 27.3 shows none (the user must add
/// the app under "System & App Protection Override").
pub fn request_post_permission() -> bool {
    CGRequestPostEventAccess()
}

/// Posts magic-tagged CoreGraphics events. Multi-step actions check the fuse
/// between steps and stop early (returning `Ok`) once it has tripped; a press
/// is always followed by its release.
#[derive(Debug)]
pub struct MacInjector {
    fuse: Fuse,
    pacing: Pacing,
    /// The longest a pasted line took to appear so far.
    slowest_paste: Cell<Duration>,
}

impl MacInjector {
    /// Creates an injector with default pacing.
    pub fn new(fuse: Fuse) -> Self {
        Self::with_pacing(fuse, Pacing::default())
    }

    /// Creates an injector with custom pacing.
    pub fn with_pacing(fuse: Fuse, pacing: Pacing) -> Self {
        Self {
            fuse,
            pacing,
            slowest_paste: Cell::new(Duration::ZERO),
        }
    }

    fn post(&self, ev: &CFRetained<CGEvent>) {
        let ev: &CGEvent = ev;
        CGEvent::set_integer_value_field(Some(ev), CGEventField::EventSourceUserData, INJECT_MAGIC);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(ev));
        thread::sleep(self.pacing.between_events);
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    fn move_to(&self, at: Point) -> Result<()> {
        self.post(&mouse_event(
            CGEventType::MouseMoved,
            at,
            CGMouseButton::Left,
        )?);
        Ok(())
    }

    fn click(&self, at: Point, button: MouseButton, count: u8) -> Result<()> {
        self.move_to(at)?;
        let (down, up, _, b) = button_events(button);
        let count = count.max(1);
        for n in 1..=count {
            if self.tripped() {
                return Ok(());
            }
            for ty in [down, up] {
                let ev = mouse_event(ty, at, b)?;
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::MouseEventClickState,
                    i64::from(n),
                );
                self.post(&ev);
            }
            if n < count {
                thread::sleep(self.pacing.between_clicks);
            }
        }
        Ok(())
    }

    fn drag(&self, from: Point, to: Point, button: MouseButton) -> Result<()> {
        if self.tripped() {
            return Ok(());
        }
        self.move_to(from)?;
        let (down, up, dragged, b) = button_events(button);
        self.post(&mouse_event(down, from, b)?);
        let mut last = from;
        let steps = self.pacing.drag_steps;
        for i in 1..=steps {
            if self.tripped() {
                // Never leave the button held down.
                self.post(&mouse_event(up, last, b)?);
                return Ok(());
            }
            last = drag_point(from, to, i, steps);
            self.post(&mouse_event(dragged, last, b)?);
        }
        thread::sleep(self.pacing.before_release);
        // One more move at the end after the pause, so the app's last move is `to` itself.
        self.post(&mouse_event(dragged, to, b)?);
        self.post(&mouse_event(up, to, b)?);
        Ok(())
    }

    fn scroll(&self, at: Point, dx: i32, dy: i32) -> Result<()> {
        self.move_to(at)?;
        // One event per line, as a wheel sends its notches. Chromium scrolls at most about a
        // viewport per wheel event: 40 lines in one event moved an inner list 260 px in
        // Electron, the same as 5 (Safari took the single event whole). Real input between
        // lines stops the rest.
        let (w1, w2) = scroll_wheels(dx, dy);
        for (vertical, n) in [(true, w1), (false, w2)] {
            for _ in 0..n.unsigned_abs() {
                if self.tripped() {
                    return Ok(());
                }
                let (a, b) = if vertical {
                    (n.signum(), 0)
                } else {
                    (0, n.signum())
                };
                let ev =
                    CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 2, a, b, 0)
                        .ok_or_else(|| Error::InjectionFailed("create scroll event".to_string()))?;
                self.post(&ev);
            }
        }
        Ok(())
    }

    fn key(&self, key: &str, modifiers: Modifiers) -> Result<()> {
        let (code, implicit_shift) =
            key_code(key).ok_or_else(|| Error::InjectionFailed(format!("unknown key: {key}")))?;
        for (code, down, flags) in key_sequence(code, flags_for(modifiers, implicit_shift)) {
            let ev = key_event(code, down)?;
            CGEvent::set_flags(Some(&ev), flags);
            self.post(&ev);
        }
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<()> {
        if !keyboard_layout_active() {
            // Digits go in as key presses: input methods pass them through when nothing is
            // being composed, and a field that takes no paste takes them (a date field's
            // segments). Punctuation does not: Chinese input methods turn it full width.
            if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
                for c in text.chars() {
                    if self.tripped() {
                        return Ok(());
                    }
                    self.key(c.encode_utf8(&mut [0; 4]), Modifiers::default())?;
                }
                return Ok(());
            }
            return self.paste_text(text);
        }
        for chunk in utf16_chunks(text, 20) {
            if self.tripped() {
                return Ok(());
            }
            for down in [true, false] {
                let ev = key_event(0, down)?;
                // SAFETY: `chunk` outlives the call and its length matches the pointer.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(
                        Some(&ev),
                        chunk.len() as _,
                        chunk.as_ptr(),
                    )
                };
                self.post(&ev);
            }
        }
        Ok(())
    }
}

impl MacInjector {
    /// Pastes `text` line by line, pressing Return between lines (see the module doc). A line
    /// that a readable field does not show ends it there; where the field cannot tell,
    /// the rest still goes in, and the action as a whole counts as not confirmed.
    fn paste_text(&self, text: &str) -> Result<()> {
        let text = text.replace("\r\n", "\n");
        let mut unseen = false;
        // One loan for the whole text: a line pasted late then finds a line of ours, not what
        // the person had copied.
        let mut board = BorrowedPasteboard::new()?;
        for (i, line) in text.split('\n').enumerate() {
            if self.tripped() {
                return Ok(());
            }
            if i > 0 {
                self.key("Enter", Modifiers::default())?;
            }
            if !line.is_empty() {
                match autoreleasepool(|_| self.paste(&mut board, line))? {
                    Pasted::Seen => {}
                    Pasted::Missing => return Err(Error::Unconfirmed(MISSING_TEXT)),
                    Pasted::Unknown => unseen = true,
                }
            }
        }
        if unseen {
            // The field cannot say when it is done with the last line.
            let last = Instant::now();
            while last.elapsed() < PASTE_UNREADABLE && !self.tripped() {
                thread::sleep(PASTE_POLL);
            }
        }
        if unseen && !self.tripped() {
            return Err(Error::Unconfirmed(UNREADABLE_TEXT));
        }
        Ok(())
    }

    fn paste(&self, board: &mut BorrowedPasteboard, text: &str) -> Result<Pasted> {
        // Typed characters that miss a text field go nowhere much; a paste that misses one is
        // whatever the app does with Cmd+V (Finder adds the text to the folder as a file).
        if focus_takes_text() == Some(false) {
            return Err(Error::InjectionFailed(
                "the focused element takes no text: nothing pasted".into(),
            ));
        }
        board.put(text)?;
        let before = focus_text(text);
        self.key(
            "v",
            Modifiers {
                meta: true,
                ..Modifiers::default()
            },
        )?;
        let posted = Instant::now();
        // Only a field that can show the line is worth more than the fixed time.
        let limit = match before {
            Some(field) if field.holds_line.is_some() => {
                // An app that was slow with one line is slower still with a line that waits
                // behind other keys.
                (self.slowest_paste.get() * 4).clamp(PASTE_LIMIT, PASTE_LIMIT_SLOW)
            }
            _ => PASTE_SETTLE,
        };
        let mut now = before;
        let mut seen = false;
        // A person who takes over gets their own clipboard back after the shorter time.
        while !seen
            && posted.elapsed() < limit
            && !(self.tripped() && posted.elapsed() >= PASTE_SETTLE)
        {
            thread::sleep(PASTE_POLL);
            now = focus_text(text);
            seen = line_arrived(before, now);
        }
        if seen {
            self.slowest_paste
                .set(self.slowest_paste.get().max(posted.elapsed()));
            thread::sleep(PASTE_AFTER_CHANGE);
        }
        Ok(match now {
            _ if seen => Pasted::Seen,
            Some(field) if field.holds_line == Some(false) => Pasted::Missing,
            _ => Pasted::Unknown,
        })
    }
}

/// The pasteboard while it holds lines of ours. Dropping it brings the old contents back,
/// whichever way the paste ends.
struct BorrowedPasteboard {
    board: Retained<NSPasteboard>,
    saved: Vec<Vec<(Retained<NSString>, Retained<NSData>)>>,
    ours: isize,
}

impl BorrowedPasteboard {
    /// Saves what the person has there. Refused where reading it could bring up the system's
    /// permission prompt in the middle of a task: the host has other ways to type.
    fn new() -> Result<Self> {
        let board = NSPasteboard::generalPasteboard();
        // Older systems have no such setting and never ask.
        if board.respondsToSelector(sel!(accessBehavior))
            && board.accessBehavior() != NSPasteboardAccessBehavior::AlwaysAllow
        {
            return Err(Error::InjectionFailed(
                "the clipboard cannot be read without asking: nothing pasted".into(),
            ));
        }
        let saved = save_pasteboard(&board);
        let ours = board.changeCount();
        Ok(Self { board, saved, ours })
    }

    fn put(&mut self, text: &str) -> Result<()> {
        // The person copied something between two lines: that is what they get back.
        if self.board.changeCount() != self.ours {
            self.saved = save_pasteboard(&self.board);
        }
        self.board.clearContents();
        let item = NSPasteboardItem::new();
        // SAFETY: a static NSString provided by AppKit.
        let string_type = unsafe { NSPasteboardTypeString };
        item.setString_forType(&NSString::from_str(text), string_type);
        for marker in PASTEBOARD_MARKERS {
            item.setString_forType(&NSString::new(), &NSString::from_str(marker));
        }
        let written = self.board.writeObjects(&NSArray::from_retained_slice(&[
            ProtocolObject::from_retained(item),
        ]));
        self.ours = self.board.changeCount();
        if !written {
            return Err(Error::InjectionFailed(
                "could not write the pasteboard".into(),
            ));
        }
        Ok(())
    }
}

impl Drop for BorrowedPasteboard {
    fn drop(&mut self) {
        // Someone else wrote the pasteboard meanwhile (the user copied): theirs wins.
        if self.board.changeCount() == self.ours {
            restore_pasteboard(&self.board, std::mem::take(&mut self.saved));
        }
    }
}

/// What became of a pasted line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pasted {
    /// It stands before the caret.
    Seen,
    /// The field shows other text there.
    Missing,
    /// The field does not say.
    Unknown,
}

/// Whether `now` shows that the line has been pasted since `before`. Text that already stood
/// there (the same line typed again) proves nothing until the caret has moved.
fn line_arrived(before: Option<FocusText>, now: Option<FocusText>) -> bool {
    let (Some(before), Some(now)) = (before, now) else {
        return false;
    };
    now.holds_line == Some(true)
        && match before.holds_line {
            Some(false) => true,
            Some(true) => now.mark != before.mark,
            None => false,
        }
}

const MISSING_TEXT: &str = "the field does not show the typed text";
const UNREADABLE_TEXT: &str = "the field does not say whether the typed text arrived";

/// How long an app gets to read the pasteboard after Cmd+V before the next key, when its
/// focused field cannot show that the paste has landed.
const PASTE_SETTLE: Duration = Duration::from_millis(250);
/// The same when it can, but has not yet: the app is slow, and with the old contents back too
/// early they would be pasted late in place of the line.
const PASTE_LIMIT: Duration = Duration::from_millis(2000);
/// The most it is stretched to in an app that has already shown itself slow.
const PASTE_LIMIT_SLOW: Duration = Duration::from_millis(8000);
/// Where the field cannot show it: how much longer the last line stays before the old contents
/// return. An app that stalled for 300 ms still pasted those instead of the line.
const PASTE_UNREADABLE: Duration = Duration::from_millis(750);
const PASTE_POLL: Duration = Duration::from_millis(5);
/// Margin after the line is there, for apps that update the field before their paste handler
/// has returned.
const PASTE_AFTER_CHANGE: Duration = Duration::from_millis(15);

/// Types that tell clipboard managers not to record or show an entry (nspasteboard.org).
const PASTEBOARD_MARKERS: [&str; 3] = [
    "org.nspasteboard.TransientType",
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.AutoGeneratedType",
];

/// Every item on the pasteboard as (type, data) pairs.
fn save_pasteboard(board: &NSPasteboard) -> Vec<Vec<(Retained<NSString>, Retained<NSData>)>> {
    let Some(items) = board.pasteboardItems() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| {
            item.types()
                .iter()
                .filter_map(|t| item.dataForType(&t).map(|d| (t, d)))
                .collect()
        })
        .collect()
}

fn restore_pasteboard(
    board: &NSPasteboard,
    saved: Vec<Vec<(Retained<NSString>, Retained<NSData>)>>,
) {
    board.clearContents();
    if saved.is_empty() {
        return;
    }
    let items: Vec<_> = saved
        .into_iter()
        .map(|pairs| {
            let item = NSPasteboardItem::new();
            for (t, d) in pairs {
                item.setData_forType(&d, &t);
            }
            ProtocolObject::from_retained(item)
        })
        .collect();
    board.writeObjects(&NSArray::from_retained_slice(&items));
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardInputSource() -> *mut c_void;
    fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
    static kTISPropertyInputSourceIsASCIICapable: *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
}

/// Whether the current keyboard input source is a plain layout that types what its keys show
/// (ABC, US, German...), rather than an input method. Unknown counts as an input method: pasting
/// works under a layout too, typing does not under an input method.
fn keyboard_layout_active() -> bool {
    // SAFETY: TIS returns a retained source (released below) or null; the property is a
    // CFBoolean owned by the source, read before the release.
    unsafe {
        let source = TISCopyCurrentKeyboardInputSource();
        if source.is_null() {
            return false;
        }
        let ascii = TISGetInputSourceProperty(source, kTISPropertyInputSourceIsASCIICapable);
        let result = !ascii.is_null() && CFBooleanGetValue(ascii) != 0;
        CFRelease(source);
        result
    }
}

impl Injector for MacInjector {
    fn inject(&mut self, action: &Action) -> Result<()> {
        if !post_permission_granted() {
            return Err(Error::PermissionDenied("post events"));
        }
        match action {
            Action::MoveTo(p) => self.move_to(*p),
            Action::Click { at, button, count } => self.click(*at, *button, *count),
            Action::Drag { from, to, button } => self.drag(*from, *to, *button),
            Action::Scroll { at, dx, dy } => self.scroll(*at, *dx, *dy),
            Action::Key { key, modifiers } => self.key(key, *modifiers),
            Action::TypeText(text) => self.type_text(text),
            // run_batch never hands Wait to an injector; nothing to post.
            Action::Wait(_) => Ok(()),
        }
    }
}

/// Virtual key code for a W3C `KeyboardEvent.key` value, plus whether Shift is
/// implied (uppercase letters). Single characters use the ANSI layout.
pub(crate) fn key_code(key: &str) -> Option<(CGKeyCode, bool)> {
    let named = match key {
        "Enter" => Some(36),
        "Tab" => Some(48),
        "Space" | " " => Some(49),
        "Backspace" => Some(51),
        "Escape" => Some(53),
        "Delete" => Some(117),
        "Home" => Some(115),
        "End" => Some(119),
        "PageUp" => Some(116),
        "PageDown" => Some(121),
        "ArrowLeft" => Some(123),
        "ArrowRight" => Some(124),
        "ArrowDown" => Some(125),
        "ArrowUp" => Some(126),
        "Shift" => Some(56),
        "Control" => Some(59),
        "Alt" => Some(58),
        "Meta" => Some(55),
        "F1" => Some(122),
        "F2" => Some(120),
        "F3" => Some(99),
        "F4" => Some(118),
        "F5" => Some(96),
        "F6" => Some(97),
        "F7" => Some(98),
        "F8" => Some(100),
        "F9" => Some(101),
        "F10" => Some(109),
        "F11" => Some(103),
        "F12" => Some(111),
        _ => None,
    };
    if let Some(code) = named {
        return Some((code, false));
    }
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if c.is_ascii_uppercase() {
        return ansi_code(c.to_ascii_lowercase()).map(|code| (code, true));
    }
    ansi_code(c).map(|code| (code, false))
}

fn ansi_code(c: char) -> Option<CGKeyCode> {
    let code = match c {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '=' => 24,
        '9' => 25,
        '7' => 26,
        '-' => 27,
        '8' => 28,
        '0' => 29,
        ']' => 30,
        'o' => 31,
        'u' => 32,
        '[' => 33,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        '\'' => 39,
        'k' => 40,
        ';' => 41,
        '\\' => 42,
        ',' => 43,
        '/' => 44,
        'n' => 45,
        'm' => 46,
        '.' => 47,
        '`' => 50,
        _ => return None,
    };
    Some(code)
}

/// Modifier keys (left-hand codes) in the order they go down; they come up in reverse.
const MODIFIER_KEYS: [(CGKeyCode, CGEventFlags); 4] = [
    (59, CGEventFlags::MaskControl),
    (58, CGEventFlags::MaskAlternate),
    (56, CGEventFlags::MaskShift),
    (55, CGEventFlags::MaskCommand),
];

/// The events of one key press with `flags` held: each modifier key down, the key down and
/// up, each modifier key up, every event carrying the modifiers held at that moment.
///
/// The modifier keys themselves must go down and come up: the system keeps the flags of the
/// last event it was given as the keyboard's state, so a shortcut whose last event still
/// carried Command left Command "held" for everything after it, real mouse input included,
/// until the person touched a modifier key. Every drag then became a Command-drag, which
/// Chromium's drag source refuses: an HTML5 drop never happened (measured: dragover on the
/// zone, then dragleave and dropEffect "none" at release; with the state clear it dropped).
pub(crate) fn key_sequence(
    code: CGKeyCode,
    flags: CGEventFlags,
) -> Vec<(CGKeyCode, bool, CGEventFlags)> {
    let mods: Vec<(CGKeyCode, CGEventFlags)> = MODIFIER_KEYS
        .into_iter()
        .filter(|(_, f)| flags.0 & f.0 != 0)
        .collect();
    let mut out = Vec::new();
    let mut held = CGEventFlags(0);
    for (c, f) in &mods {
        held = CGEventFlags(held.0 | f.0);
        out.push((*c, true, held));
    }
    out.push((code, true, held));
    out.push((code, false, held));
    for (c, f) in mods.iter().rev() {
        held = CGEventFlags(held.0 & !f.0);
        out.push((*c, false, held));
    }
    out
}

pub(crate) fn flags_for(m: Modifiers, implicit_shift: bool) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    if m.shift || implicit_shift {
        flags |= CGEventFlags::MaskShift;
    }
    if m.control {
        flags |= CGEventFlags::MaskControl;
    }
    if m.alt {
        flags |= CGEventFlags::MaskAlternate;
    }
    if m.meta {
        flags |= CGEventFlags::MaskCommand;
    }
    flags
}

/// macOS wheel1 is positive upward and wheel2 positive leftward; our actions
/// use positive = toward the end (down / right).
pub(crate) fn scroll_wheels(dx: i32, dy: i32) -> (i32, i32) {
    (-dy, -dx)
}

pub(crate) fn drag_point(from: Point, to: Point, i: u32, steps: u32) -> Point {
    if steps == 0 {
        return to;
    }
    let t = f64::from(i) / f64::from(steps);
    Point {
        x: from.x + (to.x - from.x) * t,
        y: from.y + (to.y - from.y) * t,
    }
}

/// Splits text into UTF-16 chunks of at most `max` units without splitting a
/// surrogate pair.
pub(crate) fn utf16_chunks(text: &str, max: usize) -> Vec<Vec<u16>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let max = max.max(2);
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let mut end = (start + max).min(units.len());
        if end < units.len() && (0xD800..=0xDBFF).contains(&units[end - 1]) {
            end -= 1;
        }
        chunks.push(units[start..end].to_vec());
        start = end;
    }
    chunks
}

fn button_events(b: MouseButton) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
    match b {
        MouseButton::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
            CGMouseButton::Left,
        ),
        MouseButton::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
            CGMouseButton::Right,
        ),
        MouseButton::Middle => (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
            CGMouseButton::Center,
        ),
    }
}

fn cg(p: Point) -> CGPoint {
    CGPoint { x: p.x, y: p.y }
}

fn mouse_event(ty: CGEventType, at: Point, button: CGMouseButton) -> Result<CFRetained<CGEvent>> {
    CGEvent::new_mouse_event(None, ty, cg(at), button)
        .ok_or_else(|| Error::InjectionFailed("create mouse event".to_string()))
}

fn key_event(code: CGKeyCode, down: bool) -> Result<CFRetained<CGEvent>> {
    CGEvent::new_keyboard_event(None, code, down)
        .ok_or_else(|| Error::InjectionFailed("create keyboard event".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(range: (isize, isize), count: i64, holds_line: Option<bool>) -> Option<FocusText> {
        Some(FocusText {
            mark: crate::input_guard::macos::probe::FocusMark {
                range: Some(range),
                count: Some(count),
            },
            holds_line,
        })
    }

    #[test]
    fn a_caret_moved_by_the_key_before_is_no_paste() {
        let before = field((5, 0), 5, Some(false));
        // Cmd+A, then Return, handled late.
        assert!(!line_arrived(before, field((0, 5), 5, Some(false))));
        assert!(!line_arrived(before, field((6, 0), 6, Some(false))));
        assert!(line_arrived(before, field((17, 0), 17, Some(true))));
    }

    #[test]
    fn the_same_line_again_counts_once_the_caret_moved() {
        let before = field((5, 0), 5, Some(true));
        assert!(!line_arrived(before, before));
        assert!(line_arrived(before, field((10, 0), 10, Some(true))));
    }

    #[test]
    fn a_field_that_cannot_say_never_confirms() {
        assert!(!line_arrived(None, field((5, 0), 5, Some(true))));
        assert!(!line_arrived(
            field((0, 0), 0, None),
            field((5, 0), 5, Some(true))
        ));
        assert!(!line_arrived(field((0, 0), 0, Some(false)), None));
    }

    #[test]
    fn shortcuts_press_and_release_their_modifiers() {
        let cmd_shift = CGEventFlags(CGEventFlags::MaskCommand.0 | CGEventFlags::MaskShift.0);
        let seq = key_sequence(1, cmd_shift);
        let shown: Vec<(CGKeyCode, bool, u64)> =
            seq.iter().map(|(c, d, f)| (*c, *d, f.0)).collect();
        let (shift, cmd) = (CGEventFlags::MaskShift.0, CGEventFlags::MaskCommand.0);
        assert_eq!(
            shown,
            vec![
                (56, true, shift),
                (55, true, shift | cmd),
                (1, true, shift | cmd),
                (1, false, shift | cmd),
                (55, false, shift),
                (56, false, 0),
            ]
        );
        // A plain key is just down and up, and leaves no flag behind.
        let plain: Vec<u64> = key_sequence(36, CGEventFlags(0))
            .iter()
            .map(|e| e.2 .0)
            .collect();
        assert_eq!(plain, vec![0, 0]);
    }

    #[test]
    fn key_codes() {
        assert_eq!(key_code("Enter"), Some((36, false)));
        assert_eq!(key_code("a"), Some((0, false)));
        assert_eq!(key_code("A"), Some((0, true)));
        assert_eq!(key_code("ArrowUp"), Some((126, false)));
        assert_eq!(key_code("F5"), Some((96, false)));
        assert_eq!(key_code("1"), Some((18, false)));
        assert_eq!(key_code(" "), Some((49, false)));
        assert_eq!(key_code("Shift"), Some((56, false)));
        assert_eq!(key_code("NoSuchKey"), None);
        assert_eq!(key_code("!"), None);
        assert_eq!(key_code(""), None);
    }

    #[test]
    fn modifier_flags() {
        let m = Modifiers {
            meta: true,
            ..Modifiers::default()
        };
        assert_eq!(
            flags_for(m, true),
            CGEventFlags::MaskCommand | CGEventFlags::MaskShift
        );
        assert_eq!(
            flags_for(Modifiers::default(), false),
            CGEventFlags::empty()
        );
    }

    #[test]
    fn scroll_direction() {
        assert_eq!(scroll_wheels(0, 3), (-3, 0));
        assert_eq!(scroll_wheels(2, -1), (1, -2));
    }

    #[test]
    fn drag_interpolation() {
        let from = Point { x: 0.0, y: 0.0 };
        let to = Point { x: 10.0, y: 20.0 };
        assert_eq!(drag_point(from, to, 0, 4), from);
        assert_eq!(drag_point(from, to, 2, 4), Point { x: 5.0, y: 10.0 });
        assert_eq!(drag_point(from, to, 4, 4), to);
        assert_eq!(drag_point(from, to, 0, 0), to);
    }

    #[test]
    fn utf16_chunking_keeps_surrogate_pairs() {
        assert!(utf16_chunks("", 20).is_empty());
        let a21 = "a".repeat(21);
        let sizes: Vec<usize> = utf16_chunks(&a21, 20).iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![20, 1]);
        // 19 个 'a' + 1 个表情（2 个 UTF-16 单元）：表情不能被拆开
        let text = format!("{}😀", "a".repeat(19));
        let chunks = utf16_chunks(&text, 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(String::from_utf16(&chunks[1]).unwrap(), "😀");
    }
}
