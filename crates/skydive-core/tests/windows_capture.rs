//! Windows.Graphics.Capture of one window on a real
//! desktop. Run in the VM's interactive session:
//! `windows_capture-*.exe --include-ignored --test-threads=1 --nocapture`.
#![cfg(windows)]

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use skydive_core::capture::{
    capture_supported, DiffConfig, FrameEvent, Snapshot, WindowCaptureOptions, WindowCaptureSession,
};
use skydive_core::Error;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, InvalidateRect, UpdateWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, SetClassLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, GCLP_HBRBACKGROUND, HWND_TOPMOST, MSG, SWP_NOMOVE, SWP_NOSIZE, SW_MINIMIZE,
    SW_RESTORE, WINDOW_EX_STYLE, WM_APP, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

const SET_COLOR: u32 = WM_APP + 1;
const MINIMIZE: u32 = WM_APP + 2;
const RESTORE: u32 = WM_APP + 3;
const DESTROY: u32 = WM_APP + 4;
const COVER: u32 = WM_APP + 5;

fn per_monitor_dpi() {
    use windows::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// A solid-colour window driven from its own UI thread through thread messages.
struct TestWindow {
    hwnd: isize,
    thread_id: u32,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    fn open(rgb: u32) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || unsafe {
            per_monitor_dpi();
            let instance = GetModuleHandleW(None).unwrap();
            let class = w!("SkydiveCaptureTest");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                hbrBackground: CreateSolidBrush(COLORREF(rgb)),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0x0000_0008), // WS_EX_TOPMOST
                class,
                w!("skydive capture test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                480,
                320,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let _ = UpdateWindow(hwnd);
            tx.send((
                hwnd.0 as isize,
                windows::Win32::System::Threading::GetCurrentThreadId(),
            ))
            .unwrap();
            let mut cover: Option<HWND> = None;
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                match msg.message {
                    SET_COLOR => {
                        let brush = CreateSolidBrush(COLORREF(msg.wParam.0 as u32));
                        SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, brush.0 as isize);
                        let _ = InvalidateRect(Some(hwnd), None, true);
                        let _ = UpdateWindow(hwnd);
                    }
                    MINIMIZE => {
                        let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    }
                    RESTORE => {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE,
                        );
                    }
                    COVER => {
                        // Another topmost window of a different colour right over ours.
                        let c = CreateWindowExW(
                            WINDOW_EX_STYLE(0x0000_0008),
                            w!("STATIC"),
                            w!(""),
                            WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WS_POPUP,
                            100,
                            100,
                            480,
                            320,
                            None,
                            None,
                            Some(instance.into()),
                            None,
                        )
                        .unwrap();
                        cover = Some(c);
                    }
                    DESTROY => {
                        if let Some(c) = cover.take() {
                            let _ = DestroyWindow(c);
                        }
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        });
        let (hwnd, thread_id) = rx.recv().unwrap();
        thread::sleep(Duration::from_millis(500));
        Self {
            hwnd,
            thread_id,
            handle: Some(handle),
        }
    }

    fn post(&self, msg: u32, w: usize) {
        unsafe { PostThreadMessageW(self.thread_id, msg, WPARAM(w), LPARAM(0)) }.unwrap();
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// BGRA of the snapshot's centre pixel.
fn centre(s: &Snapshot) -> [u8; 4] {
    let (x, y) = (s.width / 2, s.height / 2);
    let i = ((y * s.width + x) * 4) as usize;
    s.bgra[i..i + 4].try_into().unwrap()
}

/// Waits until a snapshot's centre has the given RGB (COLORREF is 0x00BBGGRR).
fn wait_colour(session: &WindowCaptureSession, rgb: u32) -> Snapshot {
    let want = [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(s) = session.snapshot(Duration::from_secs(1)) {
            let c = centre(&s);
            if [c[0], c[1], c[2]] == want {
                return s;
            }
        }
        assert!(
            Instant::now() < deadline,
            "colour {rgb:06x} never showed up"
        );
    }
}

fn start(hwnd: isize) -> (WindowCaptureSession, mpsc::Receiver<FrameEvent>) {
    let (tx, rx) = mpsc::channel();
    let session = WindowCaptureSession::start(
        &WindowCaptureOptions {
            window: hwnd,
            fps: 10,
            diff: DiffConfig::default(),
        },
        move |e| tx.send(e).is_ok(),
    )
    .expect("start capture");
    (session, rx)
}

const RED: u32 = 0x0000_00FF; // COLORREF: 0x00BBGGRR
const BLUE: u32 = 0x00FF_0000;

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
#[ignore = "needs an interactive desktop session"]
fn captures_one_window_follows_changes_and_heartbeats_when_still() {
    per_monitor_dpi();
    let win = TestWindow::open(RED);
    let (session, events) = start(win.hwnd);
    let red = wait_colour(&session, RED);
    assert!(
        red.width >= 300 && red.height >= 200,
        "{}x{}",
        red.width,
        red.height
    );
    assert!(
        events
            .try_iter()
            .any(|e| matches!(e, FrameEvent::Key { .. })),
        "a key frame reached on_event"
    );

    // Still window: every snapshot is served by the heartbeat within a few intervals.
    for _ in 0..5 {
        let t = Instant::now();
        let s = session
            .snapshot(Duration::from_secs(2))
            .expect("still snapshot");
        assert_eq!(centre(&s)[..3], centre(&red)[..3]);
        assert!(
            t.elapsed() < Duration::from_millis(600),
            "waited {:?}",
            t.elapsed()
        );
    }

    win.post(SET_COLOR, BLUE as usize);
    wait_colour(&session, BLUE);

    // Covered by another window: WGC still reads our own surface.
    win.post(COVER, 0);
    thread::sleep(Duration::from_millis(500));
    win.post(SET_COLOR, RED as usize);
    wait_colour(&session, RED);

    session.stop().unwrap();
    win.post(DESTROY, 0);
}

#[test]
#[ignore = "needs an interactive desktop session"]
fn minimised_or_closed_windows_pause_and_stop_releases_waiters() {
    per_monitor_dpi();
    let win = TestWindow::open(RED);
    let (session, _events) = start(win.hwnd);
    wait_colour(&session, RED);

    win.post(MINIMIZE, 0);
    thread::sleep(Duration::from_millis(800));
    let err = session.snapshot(Duration::from_secs(1)).unwrap_err();
    assert!(
        matches!(err, Error::Capture(ref m) if m == "paused"),
        "{err:?}"
    );

    win.post(RESTORE, 0);
    wait_colour(&session, RED);

    win.post(DESTROY, 0);
    thread::sleep(Duration::from_millis(800));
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
