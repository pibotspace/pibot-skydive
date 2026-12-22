//! Windows low-level hooks, tagged SendInput and the
//! safety probe, on a real desktop session. Run inside the interactive session of the VM:
//! `windows_input-*.exe --include-ignored --test-threads=1 --nocapture`.
#![cfg(windows)]

use std::process::Command;
use std::sync::mpsc;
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
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowRect,
    PostThreadMessageW, TranslateMessage, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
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
/// foreground lock for `SetForegroundWindow`. (Alt would put Notepad into access-key mode,
/// turning the next Ctrl+C into a typed "c".)
fn give_focus(window: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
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

fn foreground_class() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(GetForegroundWindow(), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

#[test]
#[ignore = "needs an interactive desktop session"]
fn injected_typing_and_shortcuts_reach_notepad() {
    per_monitor_dpi();
    // A Notepad left over from an earlier run, or the session it saved, would come back as
    // extra windows and tabs and take the keys meant for ours.
    let _ = Command::new("taskkill")
        .args(["/IM", "notepad.exe", "/F"])
        .output();
    forget_notepad_session();
    // A file of our own: Notepad restores unsaved tabs of a killed instance, and opening a
    // file makes its new tab the active one.
    let file = std::env::temp_dir().join("skydive-t14.txt");
    std::fs::write(&file, "").unwrap();
    let mut notepad = Command::new("notepad.exe")
        .arg(&file)
        .spawn()
        .expect("start notepad");
    // Typing before Notepad is in front would go to whatever window is.
    let deadline = Instant::now() + Duration::from_secs(15);
    let notepad_window = loop {
        if foreground_class() == "Notepad" {
            break unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        }
        assert!(Instant::now() < deadline, "Notepad never came to the front");
        thread::sleep(Duration::from_millis(200));
    };
    // Notepad (a XAML app) takes the foreground before its editor accepts keys, more so on a
    // cold start after being killed.
    thread::sleep(Duration::from_millis(2000));

    let fuse = Fuse::new();
    let listener = InputListener::start(Arbiter::new(fuse.clone())).expect("hooks install");
    let probe = WinSafetyProbe::new([]);
    let front = probe.frontmost_pid();
    assert!(front.is_some(), "a foreground window exists");
    assert!(
        !probe.secure_input_active(),
        "Notepad's editor is no password field"
    );

    let ctrl = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    let text = "skydive 测试 😀\nline2";
    // A console window the test harness opens can take the focus after Notepad appeared:
    // bring Notepad back, then click its editor (the middle of the window) so the keys land
    // there and not on the tab bar.
    give_focus(notepad_window);
    assert_eq!(foreground_class(), "Notepad");
    let mut rect = RECT::default();
    unsafe { GetWindowRect(notepad_window, &mut rect) }.unwrap();
    let editor = Point {
        x: f64::from(rect.left + rect.right) / 2.0,
        y: f64::from(rect.top + rect.bottom) / 2.0,
    };
    let actions = vec![
        Action::Click {
            at: editor,
            button: MouseButton::Left,
            count: 1,
        },
        Action::Wait(Duration::from_millis(300)),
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
    let native = set_ime_native(notepad_window);
    let report = run_batch(&fuse, &mut WinInjector::new(fuse.clone()), &actions);
    assert!(
        matches!(report.outcome, BatchOutcome::Completed),
        "{report:?}"
    );
    assert!(fuse.is_armed(), "our own input never trips the fuse");
    assert!(listener.self_injected_seen() > 20);
    if native {
        assert_eq!(
            ime_conversion(notepad_window).map(|m| m & 1),
            Some(1),
            "the IME is back in native mode"
        );
    }
    listener.stop();

    // Read the editor itself, not the clipboard: Parallels syncs the guest clipboard with the
    // host's and made a Ctrl+C check flaky. Notepad stores line breaks as CRLF and its editor
    // may report a final paragraph break.
    // Notepad handles input asynchronously: give it a moment to catch up.
    let normal = |t: String| t.replace("\r\n", "\n").trim_end_matches('\n').to_string();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut held = normal(editor_text(notepad_window).expect("Notepad's edit control"));
    while held != text && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        held = normal(editor_text(notepad_window).unwrap_or_default());
    }
    assert_eq!(held, text);

    let _ = notepad.kill();
    let _ = notepad.wait();
    let _ = Command::new("taskkill")
        .args(["/IM", "notepad.exe", "/F"])
        .output();
}

/// A top-level password edit box on its own thread with a message loop.
fn password_window() -> (u32, isize, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || unsafe {
        per_monitor_dpi();
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE | WINDOW_STYLE(0x0020); // ES_PASSWORD
                                                                             // Topmost: a window created by a background process may open behind the foreground one.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0x0000_0008), // WS_EX_TOPMOST
            w!("EDIT"),
            w!(""),
            style,
            200,
            200,
            400,
            120,
            None,
            None,
            None,
            None,
        )
        .expect("create password box");
        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        tx.send((tid, hwnd.0 as isize)).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(hwnd);
    });
    let (tid, hwnd) = rx.recv().unwrap();
    (tid, hwnd, handle)
}

#[test]
#[ignore = "needs an interactive desktop session"]
fn probe_sees_the_password_box_and_who_owns_a_point() {
    // The probe and injector work in physical pixels; so must the rectangle we read.
    per_monitor_dpi();
    let (tid, hwnd, handle) = password_window();
    thread::sleep(Duration::from_millis(500));
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as _), &mut rect) }.unwrap();
    let center = Point {
        x: f64::from(rect.left + rect.right) / 2.0,
        y: f64::from(rect.top + rect.bottom) / 2.0 + 10.0,
    };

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

    unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
    handle.join().unwrap();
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

/// Puts `window`'s IME in native mode (Chinese for Pinyin); false when it has no open IME.
fn set_ime_native(window: HWND) -> bool {
    use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_IME_CONTROL};
    let Some(mode) = ime_conversion(window) else {
        return false;
    };
    let ime = unsafe { ImmGetDefaultIMEWnd(window) };
    unsafe {
        SendMessageW(
            ime,
            WM_IME_CONTROL,
            Some(WPARAM(2)),
            Some(LPARAM((mode | 1) as isize)),
        )
    };
    thread::sleep(Duration::from_millis(100));
    ime_conversion(window).is_some_and(|m| m & 1 == 1)
}

/// Deletes the tabs and windows Notepad restores on start (it saves unsaved tabs of a killed
/// instance). Notepad must not be running.
fn forget_notepad_session() {
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return;
    };
    let state = std::path::Path::new(&local)
        .join(r"Packages\Microsoft.WindowsNotepad_8wekyb3d8bbwe\LocalState");
    for dir in ["TabState", "WindowState"] {
        let _ = std::fs::remove_dir_all(state.join(dir));
    }
}

/// The text of the first edit control (RichEdit) under `top`.
fn editor_text(top: HWND) -> Option<String> {
    use windows::core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetClassNameW, SendMessageW, WM_GETTEXT, WM_GETTEXTLENGTH,
    };
    unsafe extern "system" fn find(child: HWND, found: LPARAM) -> BOOL {
        let mut class = [0u16; 64];
        let n = unsafe { GetClassNameW(child, &mut class) } as usize;
        let name = String::from_utf16_lossy(&class[..n]);
        if name.contains("RichEdit") || name == "Edit" {
            unsafe { *(found.0 as *mut HWND) = child };
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut editor = HWND::default();
    unsafe {
        let _ = EnumChildWindows(
            Some(top),
            Some(find),
            LPARAM(&mut editor as *mut HWND as isize),
        );
    }
    if editor.is_invalid() {
        return None;
    }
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
    Some(String::from_utf16_lossy(&buf[..got.min(len)]))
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
    let (tid, hwnd, handle) = password_window();
    thread::sleep(Duration::from_millis(500));
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as _), &mut rect) }.unwrap();
    let here = Point {
        x: f64::from(rect.left + rect.right) / 2.0,
        y: f64::from(rect.top + rect.bottom) / 2.0 + 10.0,
    };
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
    unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.unwrap();
    handle.join().unwrap();
}
