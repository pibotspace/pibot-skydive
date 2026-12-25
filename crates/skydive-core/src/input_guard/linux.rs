//! Linux (X11) physical-input listener, XTEST injector and safety probe.
//! Pi Bot only operates the computer in X11 sessions (Cua sees no windows of
//! ordinary apps under Wayland), so this backend is X11-only, through the pure-Rust `x11rb`.
//!
//! X11 events carry no field a tag could live in, so "ours" is decided by origin and timing:
//! - Every XTEST event this process sends is registered as pending before it goes out. A raw
//!   event from an XTEST virtual device is ours when it settles a pending entry, or arrives
//!   within [`OWN_GRACE`] of our last injection (one fake event can produce several raw events,
//!   e.g. smooth-scroll valuators for a wheel button).
//! - Everything else is a person: physical devices, and XTEST input from other programs
//!   (xdotool, remote-desktop servers) while we are not injecting.
//!
//! Coordinates are root-window pixels.

use std::collections::{HashSet, VecDeque};
use std::os::fd::AsRawFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
    EventMask, KeyButMask, KeyPressEvent, Keycode, Keysym, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::arbiter::{Arbiter, RawEvent, RawKind, Verdict};
use super::fuse::TripReason;
use super::{
    Action, Fuse, Injector, KeyboardBlock, Modifiers, MouseButton, OwnInput, Point, SafetyProbe,
    INJECT_MAGIC,
};
use crate::{Error, Result};

#[path = "linux_background.rs"]
pub mod background;
pub use background::{
    background_windows, borrow_foreground, returning_foreground, BackgroundInjector, BorrowReport,
    ClickWatch, WindowInfo,
};

/// How long [`InputListener::start`] waits for the listener thread to come up.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounds stop latency of the listener thread.
const POLL_SLICE_MS: i32 = 100;
/// XTEST raw events this soon after our last injection are ours.
const OWN_GRACE: Duration = Duration::from_millis(100);
/// Pending entries older than this are dropped (a fake event that produced no raw event).
const PENDING_TTL: Duration = Duration::from_millis(500);

/// Our XTEST injections not yet seen by the listener, plus the time of the last one. Process
/// wide: the injector and the listener are separate objects on separate connections.
struct Pending {
    queue: VecDeque<Instant>,
    last: Option<Instant>,
}

fn pending() -> &'static Mutex<Pending> {
    static PENDING: OnceLock<Mutex<Pending>> = OnceLock::new();
    PENDING.get_or_init(|| {
        Mutex::new(Pending {
            queue: VecDeque::new(),
            last: None,
        })
    })
}

fn mark_injected() {
    let now = Instant::now();
    let mut p = pending().lock().unwrap_or_else(|e| e.into_inner());
    while p.queue.front().is_some_and(|t| now - *t > PENDING_TTL) {
        p.queue.pop_front();
    }
    if p.queue.len() < 4096 {
        p.queue.push_back(now);
    }
    p.last = Some(now);
}

/// Whether a raw event from an XTEST device is one of ours; settles one pending entry.
pub(crate) fn settle_xtest_event(now: Instant) -> bool {
    let mut p = pending().lock().unwrap_or_else(|e| e.into_inner());
    while p.queue.front().is_some_and(|t| now - *t > PENDING_TTL) {
        p.queue.pop_front();
    }
    if p.queue.pop_front().is_some() {
        return true;
    }
    p.last
        .is_some_and(|t| now.saturating_duration_since(t) <= OWN_GRACE)
}

/// No permission gates XInput2 or XTEST on X11; true when an X display is reachable.
pub fn listen_permission_granted() -> bool {
    x11rb::connect(None).is_ok()
}

/// See [`listen_permission_granted`].
pub fn post_permission_granted() -> bool {
    listen_permission_granted()
}

fn x_err(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

// ---------------------------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Counters {
    started: Instant,
    events: AtomicU64,
    self_injected: AtomicU64,
    /// XTEST input from other programs; it still counts as human.
    foreign_injected: AtomicU64,
    /// Milliseconds after `started` of the last human input, plus one; 0 means none yet. Shared
    /// with [`ClickWatch`].
    last_human_ms: Arc<AtomicU64>,
    /// Human button presses (not the wheel), for [`ClickWatch`].
    clicks: Arc<AtomicU32>,
}

/// XInput2 raw-event listener feeding an [`Arbiter`]; stopping it trips the fuse.
#[derive(Debug)]
pub struct InputListener {
    stop: Arc<AtomicBool>,
    counters: Arc<Counters>,
    own_input: OwnInput,
    thread: Option<JoinHandle<()>>,
}

impl InputListener {
    pub fn start(arbiter: Arbiter) -> Result<Self> {
        let counters = Arc::new(Counters {
            started: Instant::now(),
            events: AtomicU64::new(0),
            self_injected: AtomicU64::new(0),
            foreign_injected: AtomicU64::new(0),
            last_human_ms: Arc::new(AtomicU64::new(0)),
            clicks: Arc::new(AtomicU32::new(0)),
        });
        let own_input = arbiter.own_input().clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let thread = thread::Builder::new()
            .name("skydive-xinput".into())
            .spawn({
                let counters = Arc::clone(&counters);
                let stop = Arc::clone(&stop);
                move || run_listener(arbiter, counters, stop, ready_tx)
            })
            .map_err(|e| Error::ListenerFailed(format!("spawn listener thread: {e}")))?;
        let mut listener = Self {
            stop,
            counters,
            own_input,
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
                    "listener thread did not start".into(),
                ))
            }
        }
    }

    /// The host's steps that another program carries out (see [`OwnInput`]).
    pub fn own_input(&self) -> OwnInput {
        self.own_input.clone()
    }

    pub fn events_seen(&self) -> u64 {
        self.counters.events.load(Ordering::Relaxed)
    }

    /// Which window the person last clicked (see [`ClickWatch`]).
    pub fn click_watch(&self) -> ClickWatch {
        ClickWatch::new(
            Arc::clone(&self.counters.clicks),
            self.counters.started,
            Arc::clone(&self.counters.last_human_ms),
        )
    }

    pub fn self_injected_seen(&self) -> u64 {
        self.counters.self_injected.load(Ordering::Relaxed)
    }

    /// XTEST input from other programs; it was treated as human input.
    pub fn foreign_injected_seen(&self) -> u64 {
        self.counters.foreign_injected.load(Ordering::Relaxed)
    }

    pub fn human_idle(&self) -> Option<Duration> {
        match self.counters.last_human_ms.load(Ordering::Relaxed) {
            0 => None,
            stamp => {
                let at = Duration::from_millis(stamp - 1);
                Some(self.counters.started.elapsed().saturating_sub(at))
            }
        }
    }

    /// Always 0: XInput2 selections are not disabled behind the client's back.
    pub fn reenable_count(&self) -> u64 {
        0
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for InputListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Device ids of the XTEST virtual devices ("Virtual core XTEST pointer/keyboard").
fn xtest_devices(conn: &RustConnection) -> std::result::Result<HashSet<u16>, String> {
    let reply = conn
        .xinput_xi_query_device(0u16)
        .map_err(|e| x_err("XIQueryDevice", e))?
        .reply()
        .map_err(|e| x_err("XIQueryDevice", e))?;
    Ok(reply
        .infos
        .iter()
        .filter(|d| String::from_utf8_lossy(&d.name).contains("XTEST"))
        .map(|d| d.deviceid)
        .collect())
}

fn connect_listener() -> std::result::Result<(RustConnection, HashSet<u16>), String> {
    let (conn, screen) = x11rb::connect(None).map_err(|e| x_err("connect to X", e))?;
    let root = conn.setup().roots[screen].root;
    let version = conn
        .xinput_xi_query_version(2, 2)
        .map_err(|e| x_err("XIQueryVersion", e))?
        .reply()
        .map_err(|e| x_err("XInput2 unavailable", e))?;
    if (version.major_version, version.minor_version) < (2, 0) {
        return Err("XInput 2 required".into());
    }
    let xtest = xtest_devices(&conn)?;
    let mask = xinput::XIEventMask::RAW_MOTION
        | xinput::XIEventMask::RAW_BUTTON_PRESS
        | xinput::XIEventMask::RAW_BUTTON_RELEASE
        | xinput::XIEventMask::RAW_KEY_PRESS
        | xinput::XIEventMask::RAW_KEY_RELEASE;
    // All master devices: one raw event per input, with `sourceid` naming the slave device.
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            deviceid: 1,
            mask: vec![mask],
        }],
    )
    .map_err(|e| x_err("XISelectEvents", e))?
    .check()
    .map_err(|e| x_err("XISelectEvents", e))?;
    Ok((conn, xtest))
}

fn fp(v: &xinput::Fp3232) -> f64 {
    f64::from(v.integral) + f64::from(v.frac) / 4_294_967_296.0
}

/// Pointer delta from the first two valuators present in a raw motion event.
pub(crate) fn motion_delta(mask: &[u32], values: &[f64]) -> (f64, f64) {
    let mut it = values.iter();
    let mut take = |axis: u32| -> f64 {
        let word = mask.get((axis / 32) as usize).copied().unwrap_or(0);
        if word & (1 << (axis % 32)) == 0 {
            return 0.0;
        }
        it.next().copied().unwrap_or(0.0)
    };
    let dx = take(0);
    let dy = take(1);
    (dx, dy)
}

fn run_listener(
    mut arbiter: Arbiter,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<()>>,
) {
    let fuse = arbiter.fuse().clone();
    let (conn, xtest) = match connect_listener() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(Error::ListenerFailed(e)));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let fd = conn.stream().as_raw_fd();
    while !stop.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut pfd, 1, POLL_SLICE_MS) };
        loop {
            let event = match conn.poll_for_event() {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(_) => {
                    // The X server went away: nothing guards injection any more.
                    fuse.trip(TripReason::HostStop);
                    return;
                }
            };
            let mut press = false;
            let (kind, source) = match &event {
                Event::XinputRawMotion(e) => {
                    let values: Vec<f64> = e.axisvalues_raw.iter().map(fp).collect();
                    let (dx, dy) = motion_delta(&e.valuator_mask, &values);
                    (RawKind::MouseMove { dx, dy }, e.sourceid)
                }
                Event::XinputRawButtonPress(e) | Event::XinputRawButtonRelease(e) => {
                    // Buttons 4-7 are the wheel.
                    let kind = if (4..=7).contains(&e.detail) {
                        RawKind::Scroll
                    } else {
                        press = matches!(event, Event::XinputRawButtonPress(_));
                        RawKind::Button
                    };
                    (kind, e.sourceid)
                }
                Event::XinputRawKeyPress(e) | Event::XinputRawKeyRelease(e) => {
                    (RawKind::Key, e.sourceid)
                }
                _ => continue,
            };
            counters.events.fetch_add(1, Ordering::Relaxed);
            let from_xtest = xtest.contains(&source);
            let now = Instant::now();
            // Settled first, so that our own entries never stay behind.
            let ours = (from_xtest && settle_xtest_event(now))
                || arbiter.tag_of(0, from_xtest, now) == INJECT_MAGIC;
            if from_xtest && !ours {
                counters.foreign_injected.fetch_add(1, Ordering::Relaxed);
            }
            if press && !ours {
                counters.clicks.fetch_add(1, Ordering::AcqRel);
            }
            let raw = RawEvent {
                kind,
                tag: if ours { INJECT_MAGIC } else { 0 },
                at: counters.started.elapsed(),
            };
            match catch_unwind(AssertUnwindSafe(|| arbiter.on_event(&raw))) {
                Ok(Verdict::SelfInjected) => {
                    counters.self_injected.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Verdict::Takeover) => {
                    let ms = u64::try_from(raw.at.as_millis()).unwrap_or(u64::MAX - 1);
                    counters.last_human_ms.store(ms + 1, Ordering::Relaxed);
                }
                Ok(Verdict::BelowJitter) => {}
                Err(_) => {
                    fuse.trip(TripReason::HostStop);
                }
            }
        }
    }
    // No guard is running any more: never let injection continue unguarded.
    fuse.trip(TripReason::HostStop);
}

// ---------------------------------------------------------------------------------------------
// Injector
// ---------------------------------------------------------------------------------------------

/// Timing of injected events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    pub between_events: Duration,
    pub between_clicks: Duration,
    pub drag_steps: u32,
    /// Pause with the button still held at a drag's end, before the release (see the macOS
    /// injector: Chromium left a range thumb short when the release came right behind the
    /// last move).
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

struct Keyboard {
    min: Keycode,
    per: usize,
    /// keysyms[(keycode - min) * per + level]
    syms: Vec<Keysym>,
    /// Keycodes without any keysym, borrowed for characters the layout lacks (highest first).
    spares: Vec<Keycode>,
}

/// At most this many characters outside the layout are mapped at once.
const MAX_SPARES: usize = 32;
/// Time for clients to refresh their keymap after a mapping change (MappingNotify), before the keys
/// that use it.
const MAPPING_SETTLE: Duration = Duration::from_millis(20);
/// How long an app may take to say that it has read the keys sent to it. After that nothing more
/// is typed, and the borrowed keycodes change back.
const READ_WITHIN: Duration = Duration::from_secs(3);
/// Time for the app to look up the keys it has read, before their keycodes change back.
const LOOKUP_SETTLE: Duration = Duration::from_millis(50);

/// Property on the root window that lists the borrowed keycodes as (process, keycode, keysym).
/// The server keeps a changed mapping after the client is gone, so a process that was killed while
/// it typed leaves its characters on keys the next one would take for part of the layout.
const BORROWED: &[u8] = b"_SKYDIVE_BORROWED_KEYS";

fn borrowed_atom(conn: &RustConnection) -> Option<Atom> {
    Some(conn.intern_atom(false, BORROWED).ok()?.reply().ok()?.atom)
}

fn borrowed_list(conn: &RustConnection, root: Window, atom: Atom) -> Vec<[u32; 3]> {
    conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 4096)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|p| p.value32().map(Iterator::collect::<Vec<u32>>))
        .map(|v| v.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect())
        .unwrap_or_default()
}

fn write_borrowed(conn: &RustConnection, root: Window, atom: Atom, list: &[[u32; 3]]) {
    use x11rb::wrapper::ConnectionExt as _;
    if list.is_empty() {
        let _ = conn.delete_property(root, atom);
    } else {
        let _ = conn.change_property32(
            xproto::PropMode::REPLACE,
            root,
            atom,
            AtomEnum::CARDINAL,
            &list.concat(),
        );
    }
}

/// Whether a key holds `sym` and nothing else.
fn only_borrowed(syms: &[Keysym], sym: Keysym) -> bool {
    sym != 0 && syms.contains(&sym) && syms.iter().all(|s| *s == 0 || *s == sym)
}

/// The server answers no one else until the guard is dropped, so that a key found empty is still
/// empty when it is mapped, and a list read is still the list when it is written.
struct Grab<'a>(&'a RustConnection);

impl<'a> Grab<'a> {
    fn new(conn: &'a RustConnection) -> Self {
        let _ = conn.grab_server();
        Self(conn)
    }
}

impl Drop for Grab<'_> {
    fn drop(&mut self) {
        let _ = self.0.ungrab_server();
        let _ = self.0.sync();
    }
}

/// Empties a key that still holds just `sym`. Any other key was set by someone else since.
fn empty_key(conn: &RustConnection, code: Keycode, sym: Keysym) -> Result<()> {
    let map = conn
        .get_keyboard_mapping(code, 1)
        .map_err(|e| Error::InjectionFailed(x_err("GetKeyboardMapping", e)))?
        .reply()
        .map_err(|e| Error::InjectionFailed(x_err("GetKeyboardMapping", e)))?;
    if only_borrowed(&map.keysyms, sym) {
        conn.change_keyboard_mapping(1, code, 2, &[0, 0])
            .map_err(|e| Error::InjectionFailed(x_err("ChangeKeyboardMapping", e)))?;
    }
    Ok(())
}

/// Gives back what a process that no longer runs had borrowed.
fn return_leftovers(conn: &RustConnection, root: Window) {
    let Some(atom) = borrowed_atom(conn) else {
        return;
    };
    let _grab = Grab::new(conn);
    let (gone, live): (Vec<_>, Vec<_>) = borrowed_list(conn, root, atom)
        .into_iter()
        .partition(|[pid, ..]| !std::path::Path::new(&format!("/proc/{pid}")).exists());
    for [_, code, sym] in &gone {
        let Ok(code) = Keycode::try_from(*code) else {
            continue;
        };
        let _ = empty_key(conn, code, *sym);
    }
    if !gone.is_empty() {
        write_borrowed(conn, root, atom, &live);
    }
}

impl Keyboard {
    fn load(conn: &RustConnection) -> std::result::Result<Self, String> {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| x_err("GetKeyboardMapping", e))?
            .reply()
            .map_err(|e| x_err("GetKeyboardMapping", e))?;
        let per = usize::from(map.keysyms_per_keycode);
        let syms = map.keysyms;
        let spares = (0..=usize::from(max - min))
            .rev()
            .filter(|i| syms[i * per..(i + 1) * per].iter().all(|s| *s == 0))
            .map(|i| min + i as u8)
            .take(MAX_SPARES)
            .collect();
        Ok(Self {
            min,
            per,
            syms,
            spares,
        })
    }

    /// Keycode and whether Shift is needed, for a keysym of the current layout.
    fn find(&self, sym: Keysym) -> Option<(Keycode, bool)> {
        let count = self.syms.len() / self.per.max(1);
        for level in 0..self.per.min(2) {
            for i in 0..count {
                if self.syms[i * self.per + level] == sym {
                    return Some((self.min + i as u8, level == 1));
                }
            }
        }
        None
    }
}

/// The window that has the keyboard, by the window manager's word or the server's.
fn in_front(conn: &RustConnection, root: Window) -> Option<Window> {
    let active = intern(conn, "_NET_ACTIVE_WINDOW").ok()?;
    let reply = conn
        .get_property(false, root, active, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let window = reply.value32().and_then(|mut v| v.next());
    window.filter(|w| *w != 0).or_else(|| {
        let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
        (focus > 1).then_some(focus)
    })
}

/// Asks the app of `window` to answer once it has read everything sent to it so far (the
/// `_NET_WM_PING` a window manager sends), and waits while `go_on` allows it. `None` when the
/// window does not take part, else whether the answer came.
fn read_so_far(
    conn: &RustConnection,
    root: Window,
    window: Window,
    go_on: impl Fn(Duration) -> bool,
) -> Option<bool> {
    static ASKED: AtomicU32 = AtomicU32::new(1);
    let protocols = intern(conn, "WM_PROTOCOLS").ok()?;
    let ping = intern(conn, "_NET_WM_PING").ok()?;
    let known = conn
        .get_property(false, window, protocols, AtomEnum::ATOM, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    if !known.value32()?.any(|atom| atom == ping) {
        return None;
    }
    // A number of ours, so that no answer to the window manager is taken for this one.
    let token = (std::process::id() << 12) ^ ASKED.fetch_add(1, Ordering::Relaxed);
    let listen = |mask| {
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))
            .is_ok()
    };
    // The answer is sent to the root window, for those who watch its children.
    if !listen(EventMask::SUBSTRUCTURE_NOTIFY) {
        return None;
    }
    let ask = ClientMessageEvent::new(32, window, protocols, [ping, token, window, 0, 0]);
    let sent = conn
        .send_event(false, window, EventMask::NO_EVENT, ask)
        .is_ok()
        && conn.flush().is_ok();
    let started = Instant::now();
    let mut answered = false;
    while sent && !answered {
        match conn.poll_for_event() {
            Ok(Some(Event::ClientMessage(m))) if m.type_ == protocols && m.format == 32 => {
                let data = m.data.as_data32();
                answered = data[0] == ping && data[1] == token;
            }
            // The window is gone.
            Ok(Some(Event::Error(e)))
                if e.error_kind == ErrorKind::Window && e.bad_value == window =>
            {
                listen(EventMask::NO_EVENT);
                return None;
            }
            Ok(Some(_)) => {}
            Ok(None) if go_on(started.elapsed()) => thread::sleep(Duration::from_millis(1)),
            _ => break,
        }
    }
    listen(EventMask::NO_EVENT);
    Some(answered)
}

struct Xconn {
    conn: RustConnection,
    root: Window,
    keyboard: Keyboard,
}

/// Injects actions through XTEST, registering each event as ours before it is sent.
pub struct LinuxInjector {
    fuse: Fuse,
    pacing: Pacing,
    x: Option<Xconn>,
    /// Keys go straight to this window instead of through XTEST.
    to: Option<Window>,
    /// Whether a key of the step that runs went out.
    typed: bool,
}

impl std::fmt::Debug for LinuxInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxInjector")
            .field("pacing", &self.pacing)
            .field("connected", &self.x.is_some())
            .finish()
    }
}

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

const XK_SHIFT_L: Keysym = 0xffe1;
const XK_CONTROL_L: Keysym = 0xffe3;
const XK_ALT_L: Keysym = 0xffe9;
const XK_SUPER_L: Keysym = 0xffeb;
const XK_RETURN: Keysym = 0xff0d;
const XK_TAB: Keysym = 0xff09;

impl LinuxInjector {
    /// The X connection is opened on first use, so construction never fails.
    pub fn new(fuse: Fuse) -> Self {
        Self::with_pacing(fuse, Pacing::default())
    }

    pub fn with_pacing(fuse: Fuse, pacing: Pacing) -> Self {
        Self {
            fuse,
            pacing,
            x: None,
            to: None,
            typed: false,
        }
    }

    /// An injector whose keys are events sent to `window` alone: the keyboard focus of the
    /// screen and the person's own keys are not involved. Pointer actions are not affected.
    pub(super) fn to_window(fuse: Fuse, window: Window) -> Self {
        Self {
            to: Some(window),
            ..Self::new(fuse)
        }
    }

    /// One key press and release sent to `window`.
    fn send_key(&mut self, window: Window, code: Keycode, shift: bool) -> Result<()> {
        let between = self.pacing.between_events;
        let xc = self.x()?;
        for (kind, mask) in [
            (KEY_PRESS, EventMask::KEY_PRESS),
            (KEY_RELEASE, EventMask::KEY_RELEASE),
        ] {
            let event = KeyPressEvent {
                response_type: kind,
                detail: code,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                root: xc.root,
                event: window,
                child: x11rb::NONE,
                root_x: 1,
                root_y: 1,
                event_x: 1,
                event_y: 1,
                state: if shift {
                    KeyButMask::SHIFT
                } else {
                    KeyButMask::default()
                },
                same_screen: true,
            };
            xc.conn
                .send_event(true, window, mask, event)
                .map_err(|e| Error::InjectionFailed(x_err("SendEvent", e)))?;
            xc.conn
                .flush()
                .map_err(|e| Error::InjectionFailed(x_err("flush", e)))?;
            thread::sleep(between);
        }
        Ok(())
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    fn x(&mut self) -> Result<&Xconn> {
        if self.x.is_none() {
            let (conn, screen) = x11rb::connect(None)
                .map_err(|e| Error::InjectionFailed(x_err("connect to X", e)))?;
            let root = conn.setup().roots[screen].root;
            return_leftovers(&conn, root);
            let keyboard = Keyboard::load(&conn).map_err(Error::InjectionFailed)?;
            self.x = Some(Xconn {
                conn,
                root,
                keyboard,
            });
        }
        Ok(self.x.as_ref().expect("connected above"))
    }

    fn fake(&mut self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        let between = self.pacing.between_events;
        let xc = self.x()?;
        mark_injected();
        xc.conn
            .xtest_fake_input(kind, detail, 0, xc.root, x, y, 0)
            .map_err(|e| Error::InjectionFailed(x_err("XTestFakeInput", e)))?;
        xc.conn
            .flush()
            .map_err(|e| Error::InjectionFailed(x_err("flush", e)))?;
        thread::sleep(between);
        Ok(())
    }

    fn move_to(&mut self, at: Point) -> Result<()> {
        let (x, y) = root_xy(at);
        self.fake(MOTION_NOTIFY, 0, x, y)
    }

    fn click(&mut self, at: Point, button: MouseButton, count: u8) -> Result<()> {
        self.move_to(at)?;
        let b = button_number(button);
        let count = count.max(1);
        for n in 1..=count {
            if self.tripped() {
                return Ok(());
            }
            self.press_button(b)?;
            if n < count {
                thread::sleep(self.pacing.between_clicks);
            }
        }
        Ok(())
    }

    fn drag(&mut self, from: Point, to: Point, button: MouseButton) -> Result<()> {
        if self.tripped() {
            return Ok(());
        }
        self.move_to(from)?;
        let b = button_number(button);
        let pressed = self.fake(BUTTON_PRESS, b, 0, 0);
        let moved = pressed.and_then(|()| self.drag_path(from, to));
        // Never leave the button held down: not when the person takes over, and not when a move
        // fails half way (the press may have gone out even when it reported an error).
        let released = self.fake(BUTTON_RELEASE, b, 0, 0);
        moved.and(released)
    }

    /// The moves of a drag with the button down; stops early, without error, on takeover.
    fn drag_path(&mut self, from: Point, to: Point) -> Result<()> {
        let steps = self.pacing.drag_steps;
        for i in 1..=steps {
            if self.tripped() {
                return Ok(());
            }
            self.move_to(drag_point(from, to, i, steps))?;
        }
        self.move_to(to)?;
        thread::sleep(self.pacing.before_release);
        Ok(())
    }

    /// One press and release of `button`. The release is sent even when the press reported an
    /// error, which may come after the event already went out: a button left down by XTEST
    /// would turn the person's next pointer moves into a drag.
    fn press_button(&mut self, button: u8) -> Result<()> {
        let pressed = self.fake(BUTTON_PRESS, button, 0, 0);
        let released = self.fake(BUTTON_RELEASE, button, 0, 0);
        pressed.and(released)
    }

    fn scroll(&mut self, at: Point, dx: i32, dy: i32) -> Result<()> {
        self.move_to(at)?;
        for (button, n) in scroll_buttons(dx, dy) {
            for _ in 0..n {
                if self.tripped() {
                    return Ok(());
                }
                self.press_button(button)?;
            }
        }
        Ok(())
    }

    fn keycode_for(&mut self, sym: Keysym) -> Result<Option<(Keycode, bool)>> {
        Ok(self.x()?.keyboard.find(sym))
    }

    fn press_sym(&mut self, sym: Keysym, held: &[Keysym]) -> Result<()> {
        match self.keycode_for(sym)? {
            Some((code, shift)) => self.press_code(code, shift, held),
            None => {
                let codes = self.borrow_spares(&[sym])?;
                let pressed = self.press_code(codes[0], false, held);
                self.return_spares(&codes, &[sym])?;
                pressed
            }
        }
    }

    fn press_code(&mut self, code: Keycode, shift: bool, held: &[Keysym]) -> Result<()> {
        if let Some(window) = self.to {
            if !held.is_empty() {
                return Err(Error::NeedsForeground(
                    "shortcuts cannot be sent to a window".to_string(),
                ));
            }
            self.typed = true;
            return self.send_key(window, code, shift);
        }
        let mut mods: Vec<Keycode> = Vec::new();
        for m in held {
            let (code, _) = self
                .keycode_for(*m)?
                .ok_or_else(|| Error::InjectionFailed(format!("no keycode for modifier {m:#x}")))?;
            mods.push(code);
        }
        if shift && !held.contains(&XK_SHIFT_L) {
            if let Some((s, _)) = self.keycode_for(XK_SHIFT_L)? {
                mods.push(s);
            }
        }
        self.typed = true;
        press_with_modifiers(code, &mods, |kind, key| self.fake(kind, key, 0, 0))
    }

    /// Maps spare keycodes to `syms` (one each, in order), what xdotool does for characters the
    /// layout lacks, but for a whole group at once: clients refresh their keymap once per group
    /// instead of twice per character (CJK text went at 19 characters a second).
    fn borrow_spares(&mut self, syms: &[Keysym]) -> Result<Vec<Keycode>> {
        // Asked before the first key as well: an app that hangs already gets none.
        self.await_read()?;
        let xc = self.x()?;
        let (conn, root) = (&xc.conn, xc.root);
        let atom = borrowed_atom(conn);
        let grab = Grab::new(conn);
        // Read now: another program may be holding keys that were empty at the start.
        let free = Keyboard::load(conn).map_err(Error::InjectionFailed)?.spares;
        if syms.len() > free.len() {
            return Err(Error::InjectionFailed(
                "no spare keycode for a character outside the layout".into(),
            ));
        }
        let codes: Vec<Keycode> = free[..syms.len()].to_vec();
        // Listed before the first key changes: a process killed in between leaves a trace.
        if let Some(atom) = atom {
            let mut list = borrowed_list(conn, root, atom);
            let own = std::process::id();
            list.extend(
                codes
                    .iter()
                    .zip(syms)
                    .map(|(code, sym)| [own, u32::from(*code), *sym]),
            );
            write_borrowed(conn, root, atom, &list);
        }
        let mut mapped = Ok(());
        for (code, sym) in codes.iter().zip(syms) {
            if let Err(e) = conn.change_keyboard_mapping(1, *code, 2, &[*sym, *sym]) {
                mapped = Err(Error::InjectionFailed(x_err("ChangeKeyboardMapping", e)));
                break;
            }
        }
        drop(grab);
        let mapped = mapped.and_then(|()| {
            conn.sync()
                .map_err(|e| Error::InjectionFailed(x_err("sync", e)))
        });
        if let Err(error) = mapped {
            // Some may be mapped already.
            let _ = self.return_spares(&codes, syms);
            return Err(error);
        }
        thread::sleep(MAPPING_SETTLE);
        Ok(codes)
    }

    /// Waits until the app has read the keys sent so far. It looks up a key's character when it
    /// reads the event, on the keyboard as it is then: a busy app that comes to the last keys after
    /// their keycodes were emptied again loses those characters, and with the next group on the
    /// same keycodes they become others. An error when a window that takes part does not answer:
    /// its keys may be lost, and more of them would only add to that.
    fn await_read(&mut self) -> Result<()> {
        let (fuse, to) = (self.fuse.clone(), self.to);
        let xc = self.x()?;
        let Some(window) = to.or_else(|| in_front(&xc.conn, xc.root)) else {
            return Ok(());
        };
        // Once the person took over, the keyboard goes back to them soon.
        let answer = read_so_far(&xc.conn, xc.root, window, |waited| {
            waited
                < if fuse.is_armed() {
                    READ_WITHIN
                } else {
                    MAPPING_SETTLE
                }
        });
        if answer == Some(false) && fuse.is_armed() {
            return Err(Error::InjectionFailed(
                "the window is not responding".to_string(),
            ));
        }
        Ok(())
    }

    /// Empties the borrowed keycodes again, each only while it still holds our character. An error
    /// on one does not keep the others mapped.
    fn return_spares(&mut self, codes: &[Keycode], syms: &[Keysym]) -> Result<()> {
        let read = self.await_read();
        let xc = self.x()?;
        let (conn, root) = (&xc.conn, xc.root);
        let mut result = conn
            .sync()
            .map_err(|e| Error::InjectionFailed(x_err("sync", e)));
        // Read is not yet looked up.
        thread::sleep(LOOKUP_SETTLE);
        let atom = borrowed_atom(conn);
        let _grab = Grab::new(conn);
        for (code, sym) in codes.iter().zip(syms) {
            result = result.and(empty_key(conn, *code, *sym));
        }
        result = result.and(
            conn.sync()
                .map_err(|e| Error::InjectionFailed(x_err("sync", e))),
        );
        // Off the list only once they are back; otherwise the next start looks after them.
        if result.is_ok() {
            if let Some(atom) = atom {
                let own = std::process::id();
                let mut list = borrowed_list(conn, root, atom);
                list.retain(|[pid, code, _]| {
                    *pid != own || !codes.iter().any(|c| u32::from(*c) == *code)
                });
                write_borrowed(conn, root, atom, &list);
            }
        }
        result.and(read)
    }

    fn key(&mut self, key: &str, modifiers: Modifiers) -> Result<()> {
        let sym =
            key_sym(key).ok_or_else(|| Error::InjectionFailed(format!("unknown key: {key}")))?;
        self.press_sym(sym, &held_syms(modifiers))
    }

    /// Runs `step`; when it fails after a key went out, that key may have done its work: not a
    /// step that did nothing.
    fn keys_out(&mut self, step: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        self.typed = false;
        match step(self) {
            Err(_) if self.typed => Err(Error::Unconfirmed("typing stopped on the way")),
            done => done,
        }
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        let text = text.replace("\r\n", "\n");
        let syms: Vec<Keysym> = text
            .chars()
            .map(|c| match c {
                '\n' | '\r' => XK_RETURN,
                '\t' => XK_TAB,
                c => char_sym(c),
            })
            .collect();
        let capacity = self.x()?.keyboard.spares.len().max(1);
        let mut start = 0;
        while start < syms.len() {
            // The longest run from `start` whose characters outside the layout fit the spares.
            let mut missing: Vec<Keysym> = Vec::new();
            let mut end = start;
            while end < syms.len() {
                let sym = syms[end];
                if self.keycode_for(sym)?.is_none() && !missing.contains(&sym) {
                    if missing.len() == capacity {
                        break;
                    }
                    missing.push(sym);
                }
                end += 1;
            }
            let borrowed = if missing.is_empty() {
                Vec::new()
            } else {
                self.borrow_spares(&missing)?
            };
            let typed = self.type_run(&syms[start..end], &missing, &borrowed);
            if !borrowed.is_empty() {
                self.return_spares(&borrowed, &missing)?;
            }
            if !typed? {
                return Ok(());
            }
            start = end;
        }
        Ok(())
    }

    /// Presses `run`, where `missing[i]` is mapped on `borrowed[i]`. False when the fuse tripped.
    fn type_run(
        &mut self,
        run: &[Keysym],
        missing: &[Keysym],
        borrowed: &[Keycode],
    ) -> Result<bool> {
        for sym in run {
            if self.tripped() {
                return Ok(false);
            }
            match missing.iter().position(|m| m == sym) {
                Some(i) => self.press_code(borrowed[i], false, &[])?,
                None => self.press_sym(*sym, &[])?,
            }
        }
        Ok(true)
    }
}

impl Injector for LinuxInjector {
    fn inject(&mut self, action: &Action) -> Result<()> {
        match action {
            Action::MoveTo(p) => self.move_to(*p),
            Action::Click { at, button, count } => self.click(*at, *button, *count),
            Action::Drag { from, to, button } => self.drag(*from, *to, *button),
            Action::Scroll { at, dx, dy } => self.scroll(*at, *dx, *dy),
            Action::Key { key, modifiers } => self.keys_out(|x| x.key(key, *modifiers)),
            Action::TypeText(text) => self.keys_out(|x| x.type_text(text)),
            // run_batch never hands Wait to an injector; nothing to send.
            Action::Wait(_) => Ok(()),
        }
    }
}

/// Presses `code` with `mods` held: the modifiers go down in order, the key down and up, the
/// modifiers up in reverse. Whatever fails on the way, every modifier that went down and the
/// key itself are released before the error is returned: a Control left held by XTEST would
/// turn the person's next keys into shortcuts.
fn press_with_modifiers(
    code: Keycode,
    mods: &[Keycode],
    mut fake: impl FnMut(u8, Keycode) -> Result<()>,
) -> Result<()> {
    let mut down: Vec<Keycode> = Vec::with_capacity(mods.len());
    let mut result = Ok(());
    for m in mods {
        match fake(KEY_PRESS, *m) {
            Ok(()) => down.push(*m),
            Err(e) => {
                // It may have gone out before the error: release it too.
                down.push(*m);
                result = Err(e);
                break;
            }
        }
    }
    if result.is_ok() {
        result = fake(KEY_PRESS, code);
        let released = fake(KEY_RELEASE, code);
        result = result.and(released);
    }
    for m in down.iter().rev() {
        let released = fake(KEY_RELEASE, *m);
        result = result.and(released);
    }
    result
}

fn root_xy(p: Point) -> (i16, i16) {
    let clamp = |v: f64| v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    (clamp(p.x), clamp(p.y))
}

fn button_number(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

/// Wheel buttons and repeat counts: positive dy scrolls toward the end (button 5), positive
/// dx toward the right (button 7).
pub(crate) fn scroll_buttons(dx: i32, dy: i32) -> Vec<(u8, u32)> {
    let mut out = Vec::new();
    if dy != 0 {
        out.push((if dy > 0 { 5 } else { 4 }, dy.unsigned_abs()));
    }
    if dx != 0 {
        out.push((if dx > 0 { 7 } else { 6 }, dx.unsigned_abs()));
    }
    out
}

pub(crate) fn key_sym(key: &str) -> Option<Keysym> {
    let named = match key {
        "Enter" => 0xff0d,
        "Tab" => 0xff09,
        "Space" | " " => 0x20,
        "Backspace" => 0xff08,
        "Escape" => 0xff1b,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "Shift" => XK_SHIFT_L,
        "Control" => XK_CONTROL_L,
        "Alt" => XK_ALT_L,
        "Meta" => XK_SUPER_L,
        _ => {
            if let Some(n) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
                return (1..=24).contains(&n).then(|| 0xffbe + n - 1);
            }
            let mut chars = key.chars();
            return match (chars.next(), chars.next()) {
                (Some(c), None) => Some(char_sym(c)),
                _ => None,
            };
        }
    };
    Some(named)
}

/// Keysym of a character: Latin-1 keysyms equal the code point, others use the Unicode range.
pub(crate) fn char_sym(c: char) -> Keysym {
    let cp = c as u32;
    if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) {
        cp
    } else {
        0x0100_0000 | cp
    }
}

fn held_syms(m: Modifiers) -> Vec<Keysym> {
    let mut v = Vec::new();
    if m.control {
        v.push(XK_CONTROL_L);
    }
    if m.alt {
        v.push(XK_ALT_L);
    }
    if m.shift {
        v.push(XK_SHIFT_L);
    }
    if m.meta {
        v.push(XK_SUPER_L);
    }
    v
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

// ---------------------------------------------------------------------------------------------
// Safety probe
// ---------------------------------------------------------------------------------------------

#[path = "linux_atspi.rs"]
mod atspi;
use atspi::{Atspi, Focus};

/// Window classes of dedicated password prompts (they may not publish accessibility). Password
/// fields inside ordinary apps are found through AT-SPI (`linux_atspi.rs`).
const PASSWORD_PROMPTS: &[&str] = &[
    "pinentry",
    "gcr-prompter",
    "polkit",
    "ssh-askpass",
    "ksshaskpass",
    "kwalletd",
    "keyring",
];

struct ProbeConn {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
}

struct Atoms {
    client_list_stacking: Atom,
    wm_pid: Atom,
    active_window: Atom,
    wm_state: Atom,
    state_hidden: Atom,
    window_type: Atom,
    dialog: Atom,
    /// Window types that are part of the window they belong to: menus, lists and tooltips.
    parts: [Atom; 5],
}

fn intern(conn: &RustConnection, name: &str) -> std::result::Result<Atom, String> {
    Ok(conn
        .intern_atom(false, name.as_bytes())
        .map_err(|e| x_err("InternAtom", e))?
        .reply()
        .map_err(|e| x_err("InternAtom", e))?
        .atom)
}

impl ProbeConn {
    fn open() -> std::result::Result<Self, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| x_err("connect to X", e))?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms {
            client_list_stacking: intern(&conn, "_NET_CLIENT_LIST_STACKING")?,
            wm_pid: intern(&conn, "_NET_WM_PID")?,
            active_window: intern(&conn, "_NET_ACTIVE_WINDOW")?,
            wm_state: intern(&conn, "_NET_WM_STATE")?,
            state_hidden: intern(&conn, "_NET_WM_STATE_HIDDEN")?,
            window_type: intern(&conn, "_NET_WM_WINDOW_TYPE")?,
            dialog: intern(&conn, "_NET_WM_WINDOW_TYPE_DIALOG")?,
            parts: [
                intern(&conn, "_NET_WM_WINDOW_TYPE_MENU")?,
                intern(&conn, "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
                intern(&conn, "_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
                intern(&conn, "_NET_WM_WINDOW_TYPE_COMBO")?,
                intern(&conn, "_NET_WM_WINDOW_TYPE_TOOLTIP")?,
            ],
        };
        Ok(Self { conn, root, atoms })
    }

    fn cardinals(&self, window: Window, prop: Atom, kind: AtomEnum) -> Vec<u32> {
        self.conn
            .get_property(false, window, prop, kind, 0, 4096)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn pid(&self, window: Window) -> Option<i32> {
        if let Some(pid) = self
            .cardinals(window, self.atoms.wm_pid, AtomEnum::CARDINAL)
            .first()
        {
            return Some(*pid as i32);
        }
        // Without a window manager the property sits on the client, one level down.
        let tree = self.conn.query_tree(window).ok()?.reply().ok()?;
        tree.children.iter().rev().find_map(|c| {
            self.cardinals(*c, self.atoms.wm_pid, AtomEnum::CARDINAL)
                .first()
                .map(|p| *p as i32)
        })
    }

    fn hidden(&self, window: Window) -> bool {
        self.cardinals(window, self.atoms.wm_state, AtomEnum::ATOM)
            .contains(&self.atoms.state_hidden)
    }

    fn viewable(&self, window: Window) -> bool {
        self.conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == xproto::MapState::VIEWABLE)
    }

    fn contains(&self, window: Window, x: i16, y: i16) -> bool {
        let Some(geo) = self
            .conn
            .get_geometry(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        let Some(at) = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        let (x0, y0) = (i32::from(at.dst_x), i32::from(at.dst_y));
        let (x, y) = (i32::from(x), i32::from(y));
        x >= x0 && y >= y0 && x < x0 + i32::from(geo.width) && y < y0 + i32::from(geo.height)
    }

    /// Top-level windows, topmost first: the window manager's stacking list when there is
    /// one, the root's children otherwise.
    fn stack(&self) -> Vec<Window> {
        let mut list = self.cardinals(self.root, self.atoms.client_list_stacking, AtomEnum::WINDOW);
        if list.is_empty() {
            list = self
                .conn
                .query_tree(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|t| t.children)
                .unwrap_or_default();
        }
        list.reverse();
        list
    }

    /// The child of the root window that takes a click at (`x`, `y`): a window, or the frame the
    /// window manager put around one. The server leaves out what lets the pointer through.
    fn hit(&self, x: i16, y: i16) -> Option<Window> {
        let reply = self
            .conn
            .translate_coordinates(self.root, self.root, x, y)
            .ok()?
            .reply()
            .ok()?;
        (reply.child != 0).then_some(reply.child)
    }

    /// The child of the root window that `window` is in: itself, or its frame.
    fn outermost(&self, window: Window) -> Option<Window> {
        let mut at = window;
        for _ in 0..16 {
            let parent = self.conn.query_tree(at).ok()?.reply().ok()?.parent;
            if parent == self.root {
                return Some(at);
            }
            if parent == 0 {
                return None;
            }
            at = parent;
        }
        None
    }

    /// The window `window` belongs to, that one's, and so on. A chain is short; the limit is for
    /// one that goes in a circle.
    fn owners_of(&self, window: Window) -> Vec<Window> {
        let next = |w: &Window| {
            self.cardinals(*w, AtomEnum::WM_TRANSIENT_FOR.into(), AtomEnum::WINDOW)
                .first()
                .copied()
                .filter(|owner| *owner != 0 && *owner != self.root)
        };
        std::iter::successors(next(&window), next)
            .take(16)
            .collect()
    }

    /// Whether both windows come from one app: one connection to the server, or one process.
    fn same_app(&self, a: Window, b: Window) -> bool {
        let ids = self.conn.setup().resource_id_mask;
        a & !ids == b & !ids || self.pid(a).is_some_and(|pid| self.pid(b) == Some(pid))
    }

    fn unmanaged(&self, window: Window) -> bool {
        self.conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.override_redirect)
    }

    fn active(&self) -> Option<Window> {
        let active = self
            .cardinals(self.root, self.atoms.active_window, AtomEnum::WINDOW)
            .first()
            .copied()
            .filter(|w| *w != 0);
        active.or_else(|| {
            let focus = self.conn.get_input_focus().ok()?.reply().ok()?.focus;
            (focus > 1).then_some(focus)
        })
    }

    fn class(&self, window: Window) -> String {
        self.conn
            .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).to_lowercase())
            .unwrap_or_default()
    }
}

/// Whether a window of the types `kinds`, belonging to `owners`, stands on its own over the window
/// `meant`: a dialog, or something that belongs to it and is no menu, list or tooltip.
fn stands_over(
    kinds: &[Atom],
    owners: &[Window],
    meant: Window,
    dialog: Atom,
    parts: &[Atom],
) -> bool {
    !kinds.iter().any(|k| parts.contains(k)) && (kinds.contains(&dialog) || owners.contains(&meant))
}

/// Hit-testing and focus checks for [`GuardedInjector`](super::GuardedInjector).
pub struct LinuxSafetyProbe {
    overlay_pids: HashSet<i32>,
    /// See [`Self::for_window`].
    meant: Option<Window>,
    conn: OnceLock<std::result::Result<ProbeConn, String>>,
    /// Reconnected after any error.
    atspi: Mutex<Option<Atspi>>,
}

impl std::fmt::Debug for LinuxSafetyProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinuxSafetyProbe")
            .field("overlay_pids", &self.overlay_pids)
            .finish()
    }
}

impl LinuxSafetyProbe {
    pub fn new(overlay_pids: impl IntoIterator<Item = i32>) -> Self {
        Self {
            overlay_pids: overlay_pids.into_iter().collect(),
            meant: None,
            conn: OnceLock::new(),
            atspi: Mutex::new(None),
        }
    }

    /// Pointer input is meant for `window`, a top-level window: a point where a dialog of its app
    /// lies is refused. Its menus and lists are parts of it and stay allowed.
    pub fn for_window(mut self, window: u32) -> Self {
        self.meant = Some(window);
        self
    }

    /// The window of the window manager's list that takes a click at `at`, when `hit` is it or its
    /// frame. What only lies there because one of our overlays takes the pointer is looked up by
    /// its place.
    fn managed_at(&self, x: &ProbeConn, hit: Window, at: Point) -> Option<Window> {
        let ours = |w: Window| x.pid(w).is_some_and(|p| self.overlay_pids.contains(&p));
        let stack = x.stack();
        if ours(hit) {
            let (px, py) = root_xy(at);
            return stack
                .into_iter()
                .find(|w| x.viewable(*w) && !x.hidden(*w) && x.contains(*w, px, py) && !ours(*w));
        }
        stack.into_iter().find(|w| x.outermost(*w) == Some(hit))
    }

    fn x(&self) -> Option<&ProbeConn> {
        self.conn.get_or_init(ProbeConn::open).as_ref().ok()
    }

    /// Where process `pid`'s keyboard focus is, through AT-SPI.
    fn focus_of(&self, pid: i32) -> Focus {
        let mut slot = self.atspi.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Atspi::connect().ok();
        }
        let Some(bus) = slot.as_ref() else {
            return Focus::Unknown;
        };
        let focus = bus.focus_of(pid);
        if focus == Focus::Unknown {
            // Maybe the bus went away: connect again next time.
            *slot = None;
        }
        focus
    }
}

impl SafetyProbe for LinuxSafetyProbe {
    fn window_owner_at(&self, at: Point) -> Option<i32> {
        let x = self.x()?;
        let (px, py) = root_xy(at);
        for w in x.stack() {
            if !x.viewable(w) || x.hidden(w) || !x.contains(w, px, py) {
                continue;
            }
            let pid = x.pid(w)?;
            if !self.overlay_pids.contains(&pid) {
                return Some(pid);
            }
        }
        None
    }

    fn other_window_at(&self, at: Point) -> Option<String> {
        let meant = self.meant?;
        let unknown = || Some("the window at that point cannot be told".to_string());
        let Some(x) = self.x() else {
            return unknown();
        };
        let (px, py) = root_xy(at);
        let (Some(hit), Some(own)) = (x.hit(px, py), x.outermost(meant)) else {
            return unknown();
        };
        if hit == own {
            return None;
        }
        let Some(top) = self.managed_at(x, hit, at) else {
            // The window manager leaves menus and lists alone, so they are not in its list.
            if x.unmanaged(hit) && x.same_app(hit, meant) {
                return None;
            }
            return unknown();
        };
        if top == meant {
            return None;
        }
        // Its title bar can lie there while the place below is the granted app's.
        if !x.same_app(top, meant) {
            return Some("a window of another app lies over that point".to_string());
        }
        let kinds = x.cardinals(top, x.atoms.window_type, AtomEnum::ATOM);
        stands_over(
            &kinds,
            &x.owners_of(top),
            meant,
            x.atoms.dialog,
            &x.atoms.parts,
        )
        .then(|| format!("a dialog lies over window {meant} at that point"))
    }

    fn frontmost_pid(&self) -> Option<i32> {
        let x = self.x()?;
        x.pid(x.active()?)
    }

    /// A focused password prompt window, or a password field focused in the frontmost app
    /// (AT-SPI). Fails closed: no display, no accessibility answer, an app that publishes
    /// nothing.
    fn secure_input_active(&self) -> bool {
        self.keyboard_block().is_some()
    }

    /// Tells a password field from a focus nothing can read: both refuse keys, but only the
    /// second is fixed by turning accessibility on (or by an app that publishes its tree).
    fn keyboard_block(&self) -> Option<KeyboardBlock> {
        let Some(x) = self.x() else {
            return Some(KeyboardBlock::FocusUnreadable);
        };
        let active = x.active()?;
        let class = x.class(active);
        if PASSWORD_PROMPTS.iter().any(|p| class.contains(p)) {
            return Some(KeyboardBlock::SecureInput);
        }
        let Some(pid) = x.pid(active) else {
            return Some(KeyboardBlock::FocusUnreadable);
        };
        match self.focus_of(pid) {
            Focus::NotSecure => None,
            Focus::Secure => Some(KeyboardBlock::SecureInput),
            Focus::Unknown => Some(KeyboardBlock::FocusUnreadable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_stands_over_its_window_and_a_menu_does_not() {
        const DIALOG: Atom = 1;
        const MENU: Atom = 2;
        const NORMAL: Atom = 3;
        let over =
            |kinds: &[Atom], owners: &[Window]| stands_over(kinds, owners, 7, DIALOG, &[MENU]);
        assert!(over(&[DIALOG, NORMAL], &[7]));
        assert!(over(&[DIALOG], &[]), "a dialog that names no owner");
        assert!(over(&[DIALOG], &[9]), "a dialog of another window");
        assert!(
            over(&[NORMAL], &[8, 7]),
            "it belongs to a dialog of the window"
        );
        assert!(over(&[], &[7]));
        assert!(!over(&[MENU, NORMAL], &[7]));
        assert!(!over(&[NORMAL], &[]), "another window of the app");
        assert!(!over(&[], &[]));
    }

    #[test]
    fn keysyms_for_named_keys_and_characters() {
        assert_eq!(key_sym("Enter"), Some(0xff0d));
        assert_eq!(key_sym("F1"), Some(0xffbe));
        assert_eq!(key_sym("F12"), Some(0xffc9));
        assert_eq!(key_sym("F25"), None);
        assert_eq!(key_sym("a"), Some(0x61));
        assert_eq!(key_sym("é"), Some(0xe9));
        assert_eq!(key_sym("测"), Some(0x0100_6d4b));
        assert_eq!(key_sym("ab"), None);
        assert_eq!(char_sym('😀'), 0x0101_f600);
    }

    #[test]
    fn a_borrowed_key_is_emptied_only_while_it_holds_our_character() {
        assert!(only_borrowed(&[0x0100_6d4b, 0x0100_6d4b], 0x0100_6d4b));
        assert!(only_borrowed(&[0x0100_6d4b, 0, 0, 0], 0x0100_6d4b));
        // Given back already, or set by someone else since.
        assert!(!only_borrowed(&[0, 0], 0x0100_6d4b));
        assert!(!only_borrowed(&[0x0100_6d4b, 0x61], 0x0100_6d4b));
        assert!(!only_borrowed(&[0x61, 0x41], 0x0100_6d4b));
        assert!(!only_borrowed(&[0, 0], 0));
    }

    #[test]
    fn shortcuts_press_and_release_their_modifiers() {
        let mut sent = Vec::new();
        press_with_modifiers(38, &[37, 50], |kind, key| {
            sent.push((kind, key));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            sent,
            vec![
                (KEY_PRESS, 37),
                (KEY_PRESS, 50),
                (KEY_PRESS, 38),
                (KEY_RELEASE, 38),
                (KEY_RELEASE, 50),
                (KEY_RELEASE, 37),
            ]
        );
        // The key fails: it and both modifiers are still released, and the error comes back.
        let mut sent = Vec::new();
        let r = press_with_modifiers(38, &[37, 50], |kind, key| {
            sent.push((kind, key));
            if kind == KEY_PRESS && key == 38 {
                Err(Error::InjectionFailed("lost".into()))
            } else {
                Ok(())
            }
        });
        assert!(r.is_err());
        assert_eq!(
            &sent[2..],
            &[
                (KEY_PRESS, 38),
                (KEY_RELEASE, 38),
                (KEY_RELEASE, 50),
                (KEY_RELEASE, 37)
            ]
        );
        // The second modifier fails: the key is never pressed, both modifiers are released.
        let mut sent = Vec::new();
        let r = press_with_modifiers(38, &[37, 50], |kind, key| {
            sent.push((kind, key));
            if kind == KEY_PRESS && key == 50 {
                Err(Error::InjectionFailed("lost".into()))
            } else {
                Ok(())
            }
        });
        assert!(r.is_err());
        assert_eq!(
            sent,
            vec![
                (KEY_PRESS, 37),
                (KEY_PRESS, 50),
                (KEY_RELEASE, 50),
                (KEY_RELEASE, 37)
            ]
        );
    }

    #[test]
    fn wheel_buttons_follow_the_scroll_direction() {
        assert_eq!(scroll_buttons(0, 3), vec![(5, 3)]);
        assert_eq!(scroll_buttons(0, -2), vec![(4, 2)]);
        assert_eq!(scroll_buttons(-1, 1), vec![(5, 1), (6, 1)]);
        assert!(scroll_buttons(0, 0).is_empty());
    }

    #[test]
    fn motion_delta_reads_the_first_two_axes_present() {
        assert_eq!(motion_delta(&[0b11], &[3.0, -4.0]), (3.0, -4.0));
        assert_eq!(motion_delta(&[0b10], &[5.0]), (0.0, 5.0));
        assert_eq!(motion_delta(&[0b101], &[1.0, 9.0]), (1.0, 0.0));
        assert_eq!(motion_delta(&[], &[]), (0.0, 0.0));
    }

    #[test]
    fn pending_injections_are_settled_once_then_expire() {
        // Shares the process-wide queue with nothing else in this unit test binary.
        let t0 = Instant::now();
        mark_injected();
        mark_injected();
        assert!(settle_xtest_event(Instant::now()));
        assert!(settle_xtest_event(Instant::now()));
        // Queue empty but inside the grace period of the last injection.
        assert!(settle_xtest_event(Instant::now()));
        // Long after: neither pending nor within grace.
        assert!(!settle_xtest_event(t0 + Duration::from_secs(5)));
    }
}
