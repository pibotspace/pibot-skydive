//! Regression: the keyboard target must be read live. The macOS probe
//! once used `NSWorkspace.frontmostApplication`, which is only refreshed by a Cocoa run loop
//! that Node and Electron utility processes do not run: it stayed on the first app it saw,
//! and the policy let keystrokes through to an app that was not granted.
//! Run with a desktop session and Accessibility access:
//! `cargo test -p skydive-core --test macos_frontmost -- --ignored --test-threads=1`
#![cfg(target_os = "macos")]

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use skydive_core::input_guard::macos::MacSafetyProbe;
use skydive_core::input_guard::{check_action, Action, Policy, SafetyProbe};
use skydive_core::Error;

fn activate(app: &str) {
    let ok = Command::new("open").args(["-a", app]).status().unwrap();
    assert!(ok.success(), "open -a {app}");
}

fn pid_of(app: &str) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = Command::new("pgrep").args(["-xn", app]).output().unwrap();
        if let Ok(pid) = String::from_utf8_lossy(&out.stdout).trim().parse() {
            return pid;
        }
        assert!(Instant::now() < deadline, "{app} did not start");
        thread::sleep(Duration::from_millis(100));
    }
}

fn becomes_front(probe: &MacSafetyProbe, pid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if probe.frontmost_pid() == Some(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
#[ignore = "needs a desktop session and Accessibility; switches the frontmost app"]
fn frontmost_follows_app_switches_within_one_process() {
    let probe = MacSafetyProbe::new([]);
    activate("TextEdit");
    let text_edit = pid_of("TextEdit");
    assert!(becomes_front(&probe, text_edit), "TextEdit in front");

    activate("Finder");
    let finder = pid_of("Finder");
    assert!(
        becomes_front(&probe, finder),
        "the probe must follow the switch to Finder, got {:?}",
        probe.frontmost_pid()
    );
    // Granted TextEdit only: typing now would reach Finder and must be refused.
    let typing = Action::TypeText("x".into());
    let err = check_action(&Policy::new([text_edit]), &probe, &typing).unwrap_err();
    assert!(
        matches!(err, Error::PolicyDenied(ref m) if m == &format!("pid {finder} not granted")),
        "{err:?}"
    );

    activate("TextEdit");
    assert!(becomes_front(&probe, text_edit), "and back to TextEdit");
    check_action(&Policy::new([text_edit]), &probe, &typing).expect("granted app in front");
}

#[test]
#[ignore = "needs a desktop session and Accessibility; shows a password dialog for a few seconds"]
fn a_focused_password_field_blocks_typing() {
    let probe = MacSafetyProbe::new([]);
    activate("TextEdit");
    let text_edit = pid_of("TextEdit");
    assert!(becomes_front(&probe, text_edit));
    thread::sleep(Duration::from_millis(300));
    assert!(
        !probe.secure_input_active(),
        "TextEdit has no password field"
    );

    // osascript's hidden-answer dialog focuses an AXSecureTextField.
    let mut dialog = Command::new("osascript")
        .args([
            "-e",
            "display dialog \"skydive password test\" default answer \"\" with hidden answer giving up after 6",
        ])
        .spawn()
        .unwrap();
    let dialog_pid = dialog.id() as i32;
    assert!(
        becomes_front(&probe, dialog_pid),
        "password dialog in front"
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        probe.secure_input_active(),
        "a focused password field is secure input"
    );
    let err = check_action(
        &Policy::new([dialog_pid]),
        &probe,
        &Action::TypeText("x".into()),
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::PolicyDenied(ref m) if m == "secure input active"),
        "{err:?}"
    );
    let _ = dialog.kill();
    let _ = dialog.wait();
}
