//! Per-window capture with XComposite + XDamage on a real
//! X server. Run with DISPLAY set (the VM uses Xvfb + openbox):
//! `linux_capture-* --include-ignored --test-threads=1 --nocapture`.
#![cfg(target_os = "linux")]

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use skydive_core::capture::{
    capture_supported, DiffConfig, FrameEvent, Snapshot, WindowCaptureOptions, WindowCaptureSession,
};
use skydive_core::Error;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const RED: u32 = 0x00FF_0000; // 0xRRGGBB pixel of a depth-24 TrueColor visual
const BLUE: u32 = 0x0000_00FF;
const GREEN: u32 = 0x0000_FF00;

struct TestWindow {
    conn: RustConnection,
    root: Window,
    window: Window,
}

impl TestWindow {
    fn open(rgb: u32) -> Self {
        let (conn, screen) = x11rb::connect(None).expect("DISPLAY must point to an X server");
        let root = conn.setup().roots[screen].root;
        let window = Self::create(&conn, root, 120, 120, rgb);
        Self { conn, root, window }
    }

    fn create(conn: &RustConnection, root: Window, x: i16, y: i16, rgb: u32) -> Window {
        let window = conn.generate_id().unwrap();
        conn.create_window(
            0,
            window,
            root,
            x,
            y,
            320,
            220,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(rgb),
        )
        .unwrap();
        conn.map_window(window).unwrap();
        conn.sync().unwrap();
        thread::sleep(Duration::from_millis(300));
        window
    }

    fn set_colour(&self, rgb: u32) {
        self.conn
            .change_window_attributes(
                self.window,
                &ChangeWindowAttributesAux::new().background_pixel(rgb),
            )
            .unwrap();
        self.conn
            .clear_area(false, self.window, 0, 0, 0, 0)
            .unwrap();
        self.conn.sync().unwrap();
    }

    /// Another window on top of ours, covering its centre.
    fn cover(&self) -> Window {
        Self::create(&self.conn, self.root, 140, 140, GREEN)
    }

    fn unmap(&self) {
        self.conn.unmap_window(self.window).unwrap();
        self.conn.sync().unwrap();
    }

    fn map(&self) {
        self.conn.map_window(self.window).unwrap();
        self.conn.sync().unwrap();
    }

    fn destroy(&self) {
        self.conn.destroy_window(self.window).unwrap();
        self.conn.sync().unwrap();
    }
}

/// BGRA of the snapshot's centre pixel.
fn centre(s: &Snapshot) -> [u8; 4] {
    let (x, y) = (s.width / 2, s.height / 2);
    let i = ((y * s.width + x) * 4) as usize;
    s.bgra[i..i + 4].try_into().unwrap()
}

fn bgra(rgb: u32) -> [u8; 4] {
    [rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8, 0xff]
}

fn wait_colour(session: &WindowCaptureSession, rgb: u32) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = session.snapshot(Duration::from_secs(1)) {
            if centre(&s) == bgra(rgb) {
                return s;
            }
        }
        assert!(
            Instant::now() < deadline,
            "colour {rgb:06x} never showed up"
        );
    }
}

/// The image is updated just before `on_event` runs, so a snapshot can be ahead of the
/// channel: wait up to a second for a matching event instead of polling once.
fn wait_event(events: &mpsc::Receiver<FrameEvent>, want: impl Fn(&FrameEvent) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(e) if want(&e) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

fn start(window: u32) -> (WindowCaptureSession, mpsc::Receiver<FrameEvent>) {
    let (tx, rx) = mpsc::channel();
    let session = WindowCaptureSession::start(
        &WindowCaptureOptions {
            window,
            fps: 10,
            diff: DiffConfig::default(),
        },
        move |e| tx.send(e).is_ok(),
    )
    .expect("start capture");
    (session, rx)
}

#[test]
fn unknown_window_is_rejected() {
    assert!(capture_supported());
    let err = WindowCaptureSession::start(
        &WindowCaptureOptions {
            window: 0x7FFF_FFF0,
            fps: 10,
            diff: DiffConfig::default(),
        },
        |_| true,
    )
    .err()
    .expect("no such window");
    assert!(
        matches!(err, Error::Capture(ref m) if m == "window not found"),
        "{err:?}"
    );
}

#[test]
#[ignore = "needs an X server"]
fn captures_one_window_follows_changes_and_heartbeats_when_still() {
    let win = TestWindow::open(RED);
    let (session, events) = start(win.window);
    let red = wait_colour(&session, RED);
    assert_eq!((red.width, red.height), (320, 220));
    assert!(
        wait_event(&events, |e| matches!(e, FrameEvent::Key { .. })),
        "a key frame reached on_event"
    );

    // Still window: every snapshot is served by the heartbeat within a few intervals.
    for _ in 0..5 {
        let t = Instant::now();
        let s = session
            .snapshot(Duration::from_secs(2))
            .expect("still snapshot");
        assert_eq!(centre(&s), bgra(RED));
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "waited {:?}",
            t.elapsed()
        );
    }

    win.set_colour(BLUE);
    wait_colour(&session, BLUE);
    assert!(
        wait_event(&events, |e| matches!(
            e,
            FrameEvent::Delta { .. } | FrameEvent::Key { .. }
        )),
        "the change reached on_event"
    );

    // Covered by another window: still our own pixmap.
    let cover = win.cover();
    thread::sleep(Duration::from_millis(300));
    win.set_colour(RED);
    wait_colour(&session, RED);
    win.conn.destroy_window(cover).unwrap();

    session.stop().unwrap();
    win.destroy();
}

#[test]
#[ignore = "needs an X server"]
fn unmapped_or_destroyed_windows_pause_and_stop_releases_waiters() {
    let win = TestWindow::open(RED);
    let (session, _events) = start(win.window);
    wait_colour(&session, RED);

    win.unmap();
    thread::sleep(Duration::from_millis(400));
    let err = session.snapshot(Duration::from_secs(1)).unwrap_err();
    assert!(
        matches!(err, Error::Capture(ref m) if m == "paused"),
        "{err:?}"
    );

    win.map();
    wait_colour(&session, RED);

    win.destroy();
    thread::sleep(Duration::from_millis(400));
    let err = session.snapshot(Duration::from_secs(1)).unwrap_err();
    assert!(
        matches!(err, Error::Capture(ref m) if m == "paused"),
        "{err:?}"
    );

    let latest = session.latest();
    session.stop().unwrap();
    let err = latest
        .wait_newer(0, Duration::from_millis(100))
        .unwrap_err();
    assert!(matches!(err, Error::Capture(ref m) if m == "stopped"));
}
