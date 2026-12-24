//! Windows low-level hooks, tagged SendInput and the
//! safety probe, on a real desktop session. Run inside the interactive session of the VM:
//! `windows_input-*.exe --include-ignored --test-threads=1 --nocapture`.
//! Every window these tests click or type text into is one they open themselves: they start,
//! close and read no other app. Only taps of Shift and F24 go to whatever is in front.
#![cfg(windows)]

use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use skydive_core::input_guard::windows::{InputListener, WinInjector, WinSafetyProbe};
use skydive_core::input_guard::{
    run_batch, Action, Arbiter, BatchOutcome, Fuse, FuseState, Modifiers, MouseButton, Point,
    SafetyProbe, TripReason, INJECT_MAGIC,
};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowRect,
    PostThreadMessageW, SetForegroundWindow, TranslateMessage, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CHAR, WM_QUIT, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

fn per_monitor_dpi() {
    use windows::Win32::UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

fn shift(tag: usize) {
    let key = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_SHIFT,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: tag,
            },
        },
    };
    let sent = unsafe {
        SendInput(
            &[key(false), key(true)],
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    assert_eq!(
        sent, 2,
        "SendInput must run in the interactive desktop session"
    );
}

#[test]
fn stop_trips_the_fuse() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    assert!(fuse.is_armed());
    listener.stop();
    assert!(matches!(
        fuse.state(),
        FuseState::Tripped(TripReason::HostStop | TripReason::UserInput)
    ));
}

#[test]
#[ignore = "needs an interactive desktop session"]
fn tagged_input_is_ours_and_untagged_input_trips_fast() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    shift(INJECT_MAGIC as usize);
    thread::sleep(Duration::from_millis(200));
    assert!(
        listener.events_seen() >= 2,
        "hooks saw {}",
        listener.events_seen()
    );
    assert_eq!(listener.self_injected_seen(), listener.events_seen());
    assert!(fuse.is_armed(), "tagged input must not trip");

    let mut latencies = Vec::new();
    for _ in 0..3 {
        fuse.reset();
        let start = Instant::now();
        shift(0);
        let reason = fuse.wait_for_trip(Duration::from_millis(500));
        latencies.push(start.elapsed());
        assert_eq!(reason, Some(TripReason::UserInput));
    }
    println!("untagged SendInput -> trip: {latencies:?}");
    assert!(latencies.iter().all(|l| *l < Duration::from_millis(50)));
    assert!(
        listener.foreign_injected_seen() >= 6,
        "untagged SendInput is flagged injected and still counts as human"
    );
    listener.stop();
}

/// A tagged Shift press makes this process the last one to send input, which lifts the
/// foreground lock for `SetForegroundWindow`. (Alt would put a window with a menu into
/// access-key mode, turning the next Ctrl+C into a typed "c".)
fn give_focus(window: HWND) {
    let key = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_SHIFT,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: INJECT_MAGIC as usize,
            },
        },
    };
    unsafe {
        SendInput(
            &[key(false), key(true)],
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    let _ = unsafe { SetForegroundWindow(window) };
    thread::sleep(Duration::from_millis(500));
}

#[test]
#[ignore = "needs an interactive desktop session"]
fn injected_typing_and_shortcuts_reach_an_editor() {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    per_monitor_dpi();
    // RichEdit is the control Notepad's editor is made of; the window is this test's own.
    let window = TestWindow::editor();
    let editor = window.hwnd();
    give_focus(editor);

    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    let probe = WinSafetyProbe::new([]);

    let ctrl = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    let text = "skydive 测试 😀\nline2";
    // The click gives the editor the keyboard focus. It and the keys go to the window that is
    // there: send none unless that is ours.
    let focus = [
        Action::Click {
            at: window.centre(),
            button: MouseButton::Left,
            count: 1,
        },
        Action::Wait(Duration::from_millis(300)),
    ];
    assert_eq!(
        probe.window_owner_at(window.centre()),
        Some(std::process::id() as i32),
        "our editor is under the click"
    );
    let report = run_batch(&fuse, &mut WinInjector::new(fuse.clone()), &focus);
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    assert_eq!(
        unsafe { GetForegroundWindow() },
        editor,
        "our editor is in front"
    );
    assert!(
        !probe.secure_input_active(),
        "a text editor is no password field"
    );

    let actions = [
        // Ctrl+A must select the draft so the text replaces it: one check for both.
        Action::TypeText("draft".into()),
        Action::Key {
            key: "a".into(),
            modifiers: ctrl,
        },
        Action::TypeText(text.into()),
        Action::Wait(Duration::from_millis(300)),
    ];
    // A Chinese user's IME is in native mode; it must neither scramble the keys nor stay
    // switched off afterwards (no-op on a machine without such an IME).
    let mode = ime_conversion(editor);
    let native = set_ime_native(editor);
    let report = run_batch(&fuse, &mut WinInjector::new(fuse.clone()), &actions);
    let after = ime_conversion(editor);
    // The mode can be shared by every window: leave it as it was, before any check can fail.
    if let Some(mode) = mode {
        set_ime_conversion(editor, mode);
    }
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    assert!(fuse.is_armed(), "our own input never trips the fuse");
    assert!(listener.self_injected_seen() > 20);
    if native {
        assert_eq!(
            after.map(|m| m & 1),
            Some(1),
            "the IME is back in native mode"
        );
    }
    // Text that goes on in one window: not a character for another one, and ours takes it.
    let more = [Action::TypeText("!".into())];
    let other = window.hwnd as u32 ^ 1;
    let mut elsewhere = WinInjector::new(fuse.clone()).typing_into(other);
    let report = run_batch(&fuse, &mut elsewhere, &more);
    assert!(
        matches!(report.outcome, BatchOutcome::Failed { index: 0, .. }) && report.executed == 0,
        "{report:?}"
    );
    let mut here = WinInjector::new(fuse.clone()).typing_into(window.hwnd as u32);
    let report = run_batch(&fuse, &mut here, &more);
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    let text = format!("{text}!");
    listener.stop();

    // Read the editor itself, not the clipboard, which belongs to the person. RichEdit gives
    // line breaks as CRLF and may report a final paragraph break. Give it a moment to catch up.
    let normal = |t: String| t.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut held = normal(window_text(editor));
    while held != text && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        held = normal(window_text(editor));
    }
    assert_eq!(held, text);
}

/// A window that the app opens for one of our characters gets none of those after it, however long
/// the app takes to open it.
#[test]
#[ignore = "needs an interactive desktop session"]
fn text_that_goes_on_stops_before_a_window_the_app_opens() {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    per_monitor_dpi();
    for opening_takes in [0, 30, 200] {
        let window = TestWindow::opening_another(opening_takes);
        give_focus(window.hwnd());
        assert_eq!(unsafe { GetForegroundWindow() }, window.hwnd());
        let fuse = Fuse::new();
        let mut keys = WinInjector::new(fuse.clone()).typing_into(window.hwnd as u32);
        let start = Instant::now();
        let whole = [Action::TypeText("abcdefghij".repeat(10))];
        let report = run_batch(&fuse, &mut keys, &whole);
        println!("100 characters: {:?}", start.elapsed());
        assert!(
            matches!(report.outcome, BatchOutcome::Completed),
            "{report:?}"
        );
        let report = run_batch(&fuse, &mut keys, &[Action::TypeText("12#34567".into())]);
        assert!(
            matches!(report.outcome, BatchOutcome::Failed { index: 0, .. }),
            "{report:?}"
        );
        thread::sleep(Duration::from_millis(500));
        let other = window.another.lock().unwrap().expect("it was opened");
        assert_eq!(
            window_text(HWND(other as _)),
            "",
            "after {opening_takes} ms"
        );
        assert!(window_text(window.hwnd()).ends_with("j12#"));
    }
    // One that does not answer for longer than we wait: the text goes on, and the report says so.
    let window = TestWindow::opening_another(3000);
    give_focus(window.hwnd());
    let fuse = Fuse::new();
    let mut keys = WinInjector::new(fuse.clone()).typing_into(window.hwnd as u32);
    let report = run_batch(&fuse, &mut keys, &[Action::TypeText("12#34".into())]);
    assert!(report.note.is_some(), "{report:?}");
    thread::sleep(Duration::from_millis(2000));
}

/// A slow app gets its text whole and in the time that the host allows for it.
#[test]
#[ignore = "needs an interactive desktop session"]
fn text_that_goes_on_is_whole_in_a_slow_app() {
    per_monitor_dpi();
    let window = TestWindow::slow(40);
    give_focus(window.hwnd());
    let fuse = Fuse::new();
    let mut keys = WinInjector::new(fuse.clone()).typing_into(window.hwnd as u32);
    let text = "abcdefghij".repeat(30);
    let start = Instant::now();
    let report = run_batch(&fuse, &mut keys, &[Action::TypeText(text.clone())]);
    let took = start.elapsed();
    println!("300 characters: {took:?}");
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    assert!(report.note.is_some(), "{report:?}");
    assert!(took < Duration::from_millis(15_000 + 8 * 300), "{took:?}");
    // What was sent without waiting is still being read.
    let deadline = Instant::now() + Duration::from_secs(20);
    while window_text(window.hwnd()) != text && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(window_text(window.hwnd()), text);
}

/// A top-level edit control on its own thread with a message loop; dropping it closes it.
struct TestWindow {
    hwnd: isize,
    thread_id: u32,
    /// The window of [`Self::opening_another`], once it is open.
    another: Arc<Mutex<Option<isize>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestWindow {
    /// A one-line password box.
    fn password() -> Self {
        Self::open("EDIT", 0x0020, 120, None, 0) // ES_PASSWORD
    }

    /// An empty multi-line RichEdit.
    fn editor() -> Self {
        // ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN
        Self::open("RICHEDIT50W", 0x0004 | 0x0040 | 0x1000, 300, None, 0)
    }

    /// An editor that opens a second one, in front and with the keyboard, when it gets a `#`;
    /// that takes it so many milliseconds.
    fn opening_another(takes: u64) -> Self {
        Self::open("RICHEDIT50W", 0x0004 | 0x0040 | 0x1000, 300, Some(takes), 0)
    }

    /// An editor that takes so many milliseconds for every character.
    fn slow(takes: u64) -> Self {
        Self::open("RICHEDIT50W", 0x0004 | 0x0040 | 0x1000, 300, None, takes)
    }

    fn open(class: &'static str, style: u32, height: i32, opens: Option<u64>, slow: u64) -> Self {
        use windows::core::HSTRING;
        use windows::Win32::System::LibraryLoader::LoadLibraryW;
        let (tx, rx) = mpsc::channel();
        let another = Arc::new(Mutex::new(None));
        let opened = another.clone();
        let handle = thread::spawn(move || unsafe {
            per_monitor_dpi();
            // Registers the RichEdit class.
            LoadLibraryW(w!("Msftedit.dll")).expect("load Msftedit.dll");
            // Topmost: a window created by a background process may open behind the
            // foreground one.
            let create = || {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0x0000_0008), // WS_EX_TOPMOST
                    &HSTRING::from(class),
                    w!(""),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE | WINDOW_STYLE(style),
                    200,
                    200,
                    400,
                    height,
                    None,
                    None,
                    None,
                    None,
                )
            };
            let hwnd = create().expect("create the test window");
            let tid = windows::Win32::System::Threading::GetCurrentThreadId();
            tx.send((tid, hwnd.0 as isize)).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if msg.message == WM_CHAR {
                    thread::sleep(Duration::from_millis(slow));
                }
                let hash = msg.message == WM_CHAR && msg.wParam.0 == '#' as usize;
                let Some(takes) = opens.filter(|_| hash) else {
                    continue;
                };
                thread::sleep(Duration::from_millis(takes));
                let second = create().expect("create the second window");
                let _ = SetForegroundWindow(second);
                let _ = SetFocus(Some(second));
                *opened.lock().unwrap() = Some(second.0 as isize);
            }
            if let Some(second) = *opened.lock().unwrap() {
                let _ = DestroyWindow(HWND(second as _));
            }
            let _ = DestroyWindow(hwnd);
        });
        let (thread_id, hwnd) = rx.recv().unwrap();
        thread::sleep(Duration::from_millis(500));
        Self {
            hwnd,
            thread_id,
            another,
            handle: Some(handle),
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as _)
    }

    /// A point in the text area: the window's middle, a little lower for its title bar.
    fn centre(&self) -> Point {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(self.hwnd(), &mut rect) }.unwrap();
        Point {
            x: f64::from(rect.left + rect.right) / 2.0,
            y: f64::from(rect.top + rect.bottom) / 2.0 + 10.0,
        }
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

#[test]
#[ignore = "needs an interactive desktop session"]
fn probe_sees_the_password_box_and_who_owns_a_point() {
    // The probe and injector work in physical pixels; so must the rectangle we read.
    per_monitor_dpi();
    let window = TestWindow::password();
    let center = window.centre();

    let probe = WinSafetyProbe::new([]);
    assert_eq!(
        probe.window_owner_at(center),
        Some(std::process::id() as i32),
        "hit test finds our window at its centre"
    );
    // Our own pid as an overlay: the hit test must look below it.
    let skipping = WinSafetyProbe::new([std::process::id() as i32]);
    assert_ne!(
        skipping.window_owner_at(center),
        Some(std::process::id() as i32)
    );

    // Click into the box so it takes the focus, then ask UI Automation.
    let fuse = Fuse::new();
    let report = run_batch(
        &fuse,
        &mut WinInjector::new(fuse.clone()),
        &[
            Action::Click {
                at: center,
                button: MouseButton::Left,
                count: 1,
            },
            Action::Wait(Duration::from_millis(400)),
        ],
    );
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    assert_eq!(probe.frontmost_pid(), Some(std::process::id() as i32));
    assert!(
        probe.secure_input_active(),
        "focused ES_PASSWORD edit is a password field"
    );
}

/// The conversion mode of `window`'s IME, if it has one that is open.
fn ime_conversion(window: HWND) -> Option<usize> {
    use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_IME_CONTROL};
    let ime = unsafe { ImmGetDefaultIMEWnd(window) };
    if ime.is_invalid() {
        return None;
    }
    let open = unsafe { SendMessageW(ime, WM_IME_CONTROL, Some(WPARAM(5)), None) }.0;
    (open != 0)
        .then(|| unsafe { SendMessageW(ime, WM_IME_CONTROL, Some(WPARAM(1)), None) }.0 as usize)
}

/// Sets the conversion mode of `window`'s IME.
fn set_ime_conversion(window: HWND, mode: usize) {
    use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_IME_CONTROL};
    let ime = unsafe { ImmGetDefaultIMEWnd(window) };
    unsafe {
        SendMessageW(
            ime,
            WM_IME_CONTROL,
            Some(WPARAM(2)),
            Some(LPARAM(mode as isize)),
        )
    };
}

/// Puts `window`'s IME in native mode (Chinese for Pinyin); false when it has no open IME.
fn set_ime_native(window: HWND) -> bool {
    let Some(mode) = ime_conversion(window) else {
        return false;
    };
    set_ime_conversion(window, mode | 1);
    thread::sleep(Duration::from_millis(100));
    ime_conversion(window).is_some_and(|m| m & 1 == 1)
}

/// The text an edit control holds.
fn window_text(editor: HWND) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_GETTEXT, WM_GETTEXTLENGTH};
    let len = unsafe { SendMessageW(editor, WM_GETTEXTLENGTH, None, None) }.0 as usize;
    let mut buf = vec![0u16; len + 1];
    let got = unsafe {
        SendMessageW(
            editor,
            WM_GETTEXT,
            Some(WPARAM(buf.len())),
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        )
    }
    .0 as usize;
    String::from_utf16_lossy(&buf[..got.min(len)])
}

/// Presses F24: a key with no effect, so an event lost while a hook is stalled cannot leave a
/// modifier held down for the tests that type afterwards.
fn press_inert_key(injector: &mut WinInjector) {
    use skydive_core::input_guard::Injector;
    injector
        .inject(&Action::Key {
            key: "F24".into(),
            modifiers: Modifiers::default(),
        })
        .expect("inject F24");
}

/// Windows removes a timed-out low-level hook silently. The watchdog must notice within the
/// stall limit, trip with GuardLost and reinstall the hooks.
#[test]
#[ignore = "needs an interactive desktop session"]
fn removed_hooks_trip_the_fuse_and_are_reinstalled() {
    use skydive_core::input_guard::windows::HOOK_STALL_LIMIT;
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    let mut injector = WinInjector::new(fuse.clone());
    press_inert_key(&mut injector);
    thread::sleep(Duration::from_millis(200));
    assert!(fuse.is_armed());
    assert_eq!(listener.reenable_count(), 0);

    listener.simulate_hook_removal();
    thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    press_inert_key(&mut injector);
    assert_eq!(
        fuse.wait_for_trip(HOOK_STALL_LIMIT * 3),
        Some(TripReason::GuardLost),
        "a blind guard must trip"
    );
    println!("hooks removed -> trip after {:?}", start.elapsed());
    thread::sleep(Duration::from_millis(200));
    assert_eq!(listener.reenable_count(), 1);

    // Reinstalled: our input is seen again, and a person is detected again.
    fuse.reset();
    let before = listener.self_injected_seen();
    press_inert_key(&mut injector);
    thread::sleep(Duration::from_millis(300));
    assert!(listener.self_injected_seen() > before, "hooks are back");
    assert!(fuse.is_armed());
    shift(0);
    assert_eq!(
        fuse.wait_for_trip(Duration::from_millis(500)),
        Some(TripReason::UserInput)
    );
    listener.stop();
}

/// A hook callback that stops returning (here: sleeps) is what makes Windows remove the hook.
#[test]
#[ignore = "needs an interactive desktop session; stalls desktop input for ~2 s"]
fn a_stalled_hook_trips_the_fuse() {
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    let mut injector = WinInjector::new(fuse.clone());
    InputListener::stall_hook_callbacks(2000);
    let start = Instant::now();
    press_inert_key(&mut injector);
    let reason = fuse.wait_for_trip(Duration::from_secs(4));
    InputListener::stall_hook_callbacks(0);
    println!("stalled hook -> trip after {:?}", start.elapsed());
    assert_eq!(reason, Some(TripReason::GuardLost));
    thread::sleep(Duration::from_millis(2500));
    fuse.reset();
    let before = listener.self_injected_seen();
    press_inert_key(&mut injector);
    thread::sleep(Duration::from_millis(300));
    assert!(listener.self_injected_seen() > before, "hooks work again");
    listener.stop();
    // Release F24 in case its key-up was lost during the stall.
    let _ = unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_F24;
        let up = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_F24,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: INJECT_MAGIC as usize,
                },
            },
        };
        SendInput(&[up], std::mem::size_of::<INPUT>() as i32)
    };
    thread::sleep(Duration::from_millis(500));
}

/// Tagged pointer input, including moves to where the cursor already is (they never reach the
/// hook, so the watchdog must not count them), is ours: no trip, no rehook, every counted
/// event seen. Regression for the 40-bit tag that Windows cut to 32 bits on mouse events.
#[test]
#[ignore = "needs an interactive desktop session"]
fn pointer_injection_is_ours_and_never_looks_like_a_removed_hook() {
    use skydive_core::input_guard::Injector;
    per_monitor_dpi();
    // Inside a window of our own, so the clicks cannot open or focus anything else.
    let window = TestWindow::password();
    let here = window.centre();
    let away = Point {
        x: here.x + 20.0,
        y: here.y,
    };
    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    let mut injector = WinInjector::new(fuse.clone());
    // Twice to the same point: the second move is to where the cursor already is.
    for at in [here, here, away, here] {
        injector.inject(&Action::MoveTo(at)).unwrap();
    }
    injector
        .inject(&Action::Click {
            at: here,
            button: MouseButton::Left,
            count: 2,
        })
        .unwrap();
    thread::sleep(Duration::from_secs(1));
    let (mouse_sent, mouse_seen, key_sent, key_seen) = InputListener::hook_tallies();
    assert!(
        fuse.is_armed(),
        "our pointer input tripped the fuse: {:?}",
        fuse.state()
    );
    assert_eq!(listener.reenable_count(), 0, "no rehook");
    assert_eq!((mouse_seen, key_seen), (mouse_sent, key_sent));
    assert!(listener.self_injected_seen() >= 8);
    listener.stop();
}
