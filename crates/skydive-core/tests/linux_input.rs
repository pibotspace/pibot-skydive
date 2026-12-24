//! X11 listener, XTEST injector and probe on a real X
//! server. Run with DISPLAY set to an X server with a window manager (the VM uses Xvfb +
//! openbox): `linux_input-* --include-ignored --test-threads=1 --nocapture`.
#![cfg(target_os = "linux")]

use std::thread;
use std::time::{Duration, Instant};

use skydive_core::input_guard::linux::{InputListener, LinuxInjector, LinuxSafetyProbe};
use skydive_core::input_guard::{
    run_batch, Action, Arbiter, BatchOutcome, Fuse, FuseState, Injector, Modifiers, MouseButton,
    Point, SafetyProbe, TripReason,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Window,
    WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

struct TestWindow {
    conn: RustConnection,
    root: Window,
    window: Window,
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom
}

impl TestWindow {
    /// A mapped, focused 300x200 window at (100, 100) carrying our pid and `class`.
    fn open(class: &str) -> Self {
        let (conn, screen) = x11rb::connect(None).expect("DISPLAY must point to an X server");
        let s = &conn.setup().roots[screen];
        let (root, white) = (s.root, s.white_pixel);
        let window = conn.generate_id().unwrap();
        conn.create_window(
            0,
            window,
            root,
            100,
            100,
            300,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(white).event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE,
            ),
        )
        .unwrap();
        let pid = atom(&conn, "_NET_WM_PID");
        conn.change_property32(
            PropMode::REPLACE,
            window,
            pid,
            AtomEnum::CARDINAL,
            &[std::process::id()],
        )
        .unwrap();
        let wm_class = format!("{class}\0{class}\0");
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            wm_class.as_bytes(),
        )
        .unwrap();
        conn.map_window(window).unwrap();
        conn.flush().unwrap();
        let w = Self { conn, root, window };
        w.wait_for(Duration::from_secs(3), |e| matches!(e, Event::MapNotify(_)));
        w.activate();
        w
    }

    /// Asks the window manager to raise and focus the window (EWMH), as a pager would.
    fn activate(&self) {
        let active = atom(&self.conn, "_NET_ACTIVE_WINDOW");
        let msg = ClientMessageEvent::new(32, self.window, active, [2, 0, 0, 0, 0]);
        self.conn
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                msg,
            )
            .unwrap();
        self.conn.sync().unwrap();
        thread::sleep(Duration::from_millis(400));
    }

    fn centre(&self) -> Point {
        let at = self
            .conn
            .translate_coordinates(self.window, self.root, 150, 100)
            .unwrap()
            .reply()
            .unwrap();
        Point {
            x: f64::from(at.dst_x),
            y: f64::from(at.dst_y),
        }
    }

    fn wait_for(&self, timeout: Duration, mut want: impl FnMut(&Event) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            while let Some(e) = self.conn.poll_for_event().unwrap() {
                let done = want(&e);
                seen.push(e);
                if done {
                    return seen;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        seen
    }

    fn drain(&self, for_: Duration) -> Vec<Event> {
        self.wait_for(for_, |_| false)
    }
}

/// XTEST input from a different connection: what xdotool or a remote desktop would send.
fn foreign_shift() {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    let shift = (0..(max - min + 1) as usize)
        .find(|i| map.keysyms[i * per] == 0xffe1)
        .map(|i| min + i as u8)
        .expect("Shift_L in the keymap");
    conn.xtest_fake_input(2, shift, 0, root, 0, 0, 0).unwrap();
    conn.xtest_fake_input(3, shift, 0, root, 0, 0, 0).unwrap();
    conn.sync().unwrap();
}

#[test]
fn stop_trips_the_fuse() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("XInput2 listener");
    assert!(fuse.is_armed());
    listener.stop();
    assert!(matches!(
        fuse.state(),
        FuseState::Tripped(TripReason::HostStop | TripReason::UserInput)
    ));
}

#[test]
#[ignore = "needs an X server with a window manager"]
fn our_xtest_input_is_ours_and_foreign_xtest_input_trips_fast() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("listener");
    let mut injector = LinuxInjector::new(fuse.clone());
    injector
        .inject(&Action::MoveTo(Point { x: 20.0, y: 20.0 }))
        .unwrap();
    injector
        .inject(&Action::Key {
            key: "Shift".into(),
            modifiers: Modifiers::default(),
        })
        .unwrap();
    thread::sleep(Duration::from_millis(300));
    assert!(
        listener.events_seen() >= 2,
        "saw {}",
        listener.events_seen()
    );
    assert_eq!(listener.self_injected_seen(), listener.events_seen());
    assert!(fuse.is_armed(), "our own XTEST input must not trip");

    let mut latencies = Vec::new();
    for _ in 0..3 {
        fuse.reset();
        let start = Instant::now();
        foreign_shift();
        assert_eq!(
            fuse.wait_for_trip(Duration::from_millis(500)),
            Some(TripReason::UserInput)
        );
        latencies.push(start.elapsed());
    }
    println!("foreign XTEST -> trip (incl. connect): {latencies:?}");
    assert!(latencies.iter().all(|l| *l < Duration::from_millis(100)));
    // The last key-up arrives after the trip it follows.
    thread::sleep(Duration::from_millis(200));
    assert!(listener.foreign_injected_seen() >= 6);
    listener.stop();
}

#[test]
#[ignore = "needs an X server"]
fn xtest_input_sent_for_the_host_is_not_the_persons() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("listener");
    let own = listener.own_input();
    let mut late = Vec::new();
    for _ in 0..20 {
        let seen = listener.events_seen();
        own.begin(Instant::now(), Duration::from_secs(5));
        foreign_shift();
        let sent = Instant::now();
        own.end(sent);
        while listener.events_seen() < seen + 2 && sent.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_micros(200));
        }
        late.push(sent.elapsed());
        thread::sleep(Duration::from_millis(20));
    }
    late.sort();
    println!("last event after the end of the step: {late:?}");
    assert!(fuse.is_armed());
    assert_eq!(listener.human_idle(), None);

    thread::sleep(Duration::from_millis(200));
    foreign_shift();
    assert_eq!(
        fuse.wait_for_trip(Duration::from_millis(500)),
        Some(TripReason::UserInput)
    );
    listener.stop();
}

#[test]
#[ignore = "needs an X server with a window manager"]
fn typing_and_clicks_reach_the_focused_window() {
    let win = TestWindow::open("skydive-t16");
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("listener");
    win.drain(Duration::from_millis(200));

    let centre = win.centre();
    let report = run_batch(
        &fuse,
        &mut LinuxInjector::new(fuse.clone()),
        &[
            Action::Click {
                at: centre,
                button: MouseButton::Left,
                count: 1,
            },
            Action::TypeText("aZ测\n".into()),
            Action::Key {
                key: "a".into(),
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
            },
        ],
    );
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    let events = win.drain(Duration::from_millis(500));
    assert!(fuse.is_armed(), "our own input never trips the fuse");
    listener.stop();

    let click = events
        .iter()
        .find_map(|e| match e {
            Event::ButtonPress(b) => Some(*b),
            _ => None,
        })
        .expect("a button press");
    assert_eq!((click.detail, click.event_x, click.event_y), (1, 150, 100));

    let keys: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::KeyPress(k) => Some(*k),
            _ => None,
        })
        .collect();
    let setup = win.conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = win
        .conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    let sym = |code: u8, level: usize| map.keysyms[(code - min) as usize * per + level];
    // Modifier presses are key presses too; keep the ones that are not modifiers.
    let is_modifier = |code: u8| (0xffe1..=0xffee).contains(&sym(code, 0));
    let typed: Vec<_> = keys.iter().filter(|k| !is_modifier(k.detail)).collect();
    assert_eq!(typed.len(), 5, "a, Z, 测, Return, a: {typed:?}");
    const SHIFT: u16 = 1;
    const CONTROL: u16 = 4;
    assert_eq!(sym(typed[0].detail, 0), 0x61);
    assert_eq!(u16::from(typed[0].state) & SHIFT, 0);
    assert_eq!(sym(typed[1].detail, 1), 0x5a, "Z is the shifted level");
    assert_ne!(u16::from(typed[1].state) & SHIFT, 0, "Shift held for Z");
    // 测 went through the borrowed spare keycode, which is blank again afterwards.
    assert_eq!(sym(typed[2].detail, 0), 0, "spare keycode restored");
    assert_eq!(sym(typed[3].detail, 0), 0xff0d);
    assert_eq!(sym(typed[4].detail, 0), 0x61);
    assert_ne!(
        u16::from(typed[4].state) & CONTROL,
        0,
        "Control held for Ctrl+A"
    );
}

#[test]
#[ignore = "needs an X server with a window manager"]
fn probe_finds_the_window_owner_the_active_window_and_password_prompts() {
    let win = TestWindow::open("skydive-t16");
    let me = std::process::id() as i32;
    let probe = LinuxSafetyProbe::new([]);
    assert_eq!(probe.window_owner_at(win.centre()), Some(me));
    assert_eq!(probe.frontmost_pid(), Some(me));
    // A bare X window publishes no accessibility: where its focus is cannot be known.
    assert!(
        probe.secure_input_active(),
        "an app without AT-SPI fails closed"
    );
    assert_ne!(
        LinuxSafetyProbe::new([me]).window_owner_at(win.centre()),
        Some(me),
        "our own pid as an overlay is looked through"
    );

    let prompt = TestWindow::open("pinentry-gnome3");
    assert_eq!(probe.frontmost_pid(), Some(me));
    assert!(
        probe.secure_input_active(),
        "a focused pinentry is a password prompt"
    );
    drop(prompt);
}

/// Starts the GTK helper (scripts/vm/gtk-focus.py, path in SKYDIVE_GTK_HELPER) focusing
/// `mode`, and waits until it is the frontmost app.
fn gtk_window(probe: &LinuxSafetyProbe, mode: &str) -> std::process::Child {
    let helper = std::env::var("SKYDIVE_GTK_HELPER")
        .expect("SKYDIVE_GTK_HELPER: path of scripts/vm/gtk-focus.py");
    let child = std::process::Command::new("python3")
        .args([helper.as_str(), mode])
        .spawn()
        .expect("start the GTK helper");
    let pid = child.id() as i32;
    let deadline = Instant::now() + Duration::from_secs(10);
    while probe.frontmost_pid() != Some(pid) {
        assert!(
            Instant::now() < deadline,
            "GTK helper ({mode}) never came to the front"
        );
        thread::sleep(Duration::from_millis(100));
    }
    child
}

/// Waits until the probe gives `want` (the app registers on the accessibility bus a moment
/// after its window appears).
fn secure_becomes(probe: &LinuxSafetyProbe, want: bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if probe.secure_input_active() == want {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
#[ignore = "needs an X server with a window manager, a D-Bus session with AT-SPI and GTK 3"]
fn a_focused_password_field_in_an_ordinary_app_blocks_typing() {
    use skydive_core::input_guard::{check_action, Policy};
    use skydive_core::Error;
    let probe = LinuxSafetyProbe::new([]);

    let mut plain = gtk_window(&probe, "plain");
    assert!(
        secure_becomes(&probe, false),
        "a plain GTK entry is not a password field"
    );
    let pid = plain.id() as i32;
    check_action(&Policy::new([pid]), &probe, &Action::TypeText("x".into()))
        .expect("typing into a plain entry of a granted app");
    let _ = plain.kill();
    let _ = plain.wait();

    let mut secret = gtk_window(&probe, "password");
    assert!(
        secure_becomes(&probe, true),
        "a focused GTK password entry is secure input"
    );
    let pid = secret.id() as i32;
    let err = check_action(&Policy::new([pid]), &probe, &Action::TypeText("x".into())).unwrap_err();
    assert!(
        matches!(err, Error::PolicyDenied(ref m) if m == "secure input active"),
        "{err:?}"
    );
    let _ = secret.kill();
    let _ = secret.wait();
}
