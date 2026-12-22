//! Live checks: ScreenCaptureKit capture of granted windows only.
//! The tests capture the frontmost app, which always has a visible window (the terminal when
//! run by hand, whatever is in front when run unattended).
//! Needs Screen Recording for the terminal running the tests:
//!   cargo test -p skydive-core --test macos_capture -- --ignored --test-threads=1
#![cfg(target_os = "macos")]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use skydive_core::capture::{
    screen_capture_permission, CaptureOptions, CaptureSession, DiffConfig, FrameEvent,
};

/// The frontmost app: it has a window on screen, unlike a terminal that is hidden or on
/// another Space.
fn visible_app_pid() -> i32 {
    let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
    let app = ws.frontmostApplication().expect("a frontmost app");
    app.processIdentifier()
}

fn options(pids: Vec<i32>) -> CaptureOptions {
    CaptureOptions {
        display_id: None,
        pids,
        exclude_windows: vec![],
        fps: 10,
        diff: DiffConfig::default(),
    }
}

#[test]
#[ignore = "needs Screen Recording permission"]
fn granted_app_produces_a_key_frame_then_quiet_or_deltas() {
    assert!(
        screen_capture_permission(),
        "grant Screen Recording to the terminal"
    );
    let (tx, rx) = mpsc::channel();
    let session = CaptureSession::start(&options(vec![visible_app_pid()]), move |e| {
        tx.send(e).is_ok()
    })
    .expect("start");
    // The very first system frame can arrive before the window is composited (black, with an
    // empty dirty rect); a full frame follows and the pipeline reports it as a key frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    let (w, h) = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx
            .recv_timeout(left)
            .expect("a key frame with content within 5 s")
        {
            FrameEvent::Key {
                width,
                height,
                bgra,
            } => {
                assert_eq!(bgra.len(), (width * height * 4) as usize);
                if bgra.chunks(4).any(|p| p[..3] != [0, 0, 0]) {
                    break (width, height);
                }
            }
            FrameEvent::Delta { .. } | FrameEvent::Paused => {}
        }
    };
    let started = Instant::now();
    let mut later = Vec::new();
    while started.elapsed() < Duration::from_secs(2) {
        if let Ok(e) = rx.recv_timeout(Duration::from_millis(100)) {
            later.push(e);
        }
    }
    for e in &later {
        if let FrameEvent::Delta {
            width,
            height,
            regions,
        } = e
        {
            assert_eq!((*width, *height), (w, h));
            for (r, px) in regions {
                assert!(r.x + r.width <= w && r.y + r.height <= h);
                assert_eq!(px.len(), (r.width * r.height * 4) as usize);
            }
        }
    }
    println!("key {w}x{h}, then {} events in 2 s", later.len());
    session.stop().expect("stop");
}

#[test]
#[ignore = "needs Screen Recording permission"]
fn nothing_is_captured_without_a_granted_window() {
    assert!(screen_capture_permission());
    let (tx, rx) = mpsc::channel();
    let session = CaptureSession::start(&options(vec![i32::MAX]), move |e| tx.send(e).is_ok())
        .expect("start");
    let got = rx.recv_timeout(Duration::from_millis(1500));
    assert!(
        !matches!(got, Ok(FrameEvent::Key { ref bgra, .. }) if bgra.chunks(4).any(|p| p[..3] != [0, 0, 0])),
        "no visible pixels may leak from apps that are not granted"
    );
    session.stop().expect("stop");
}

#[test]
#[ignore = "needs Screen Recording permission"]
fn the_grant_can_change_without_restarting() {
    assert!(screen_capture_permission());
    let pid = visible_app_pid();
    let (tx, rx) = mpsc::channel();
    let session =
        CaptureSession::start(&options(vec![pid]), move |e| tx.send(e).is_ok()).expect("start");
    rx.recv_timeout(Duration::from_secs(5))
        .expect("first event");
    session.update(&[], &[]).expect("revoke everything");
    session.update(&[pid], &[]).expect("grant again");
    session.stop().expect("stop");
}

#[test]
#[ignore = "needs Screen Recording permission"]
fn snapshots_are_newer_than_the_request_even_when_nothing_changes() {
    assert!(screen_capture_permission());
    let session =
        CaptureSession::start(&options(vec![visible_app_pid()]), |_| true).expect("start");
    assert!(session.missing_pids().is_empty());
    // The first frames may be black until the window is composited.
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        let snap = session
            .snapshot(Duration::from_secs(2))
            .expect("first snapshot");
        if snap
            .bgra
            .chunks(4)
            .step_by(97)
            .any(|p| p[0] | p[1] | p[2] != 0)
        {
            break snap;
        }
        assert!(Instant::now() < deadline, "no visible content within 5 s");
    };
    assert_eq!(
        first.bgra.len(),
        first.width as usize * first.height as usize * 4
    );
    // Even a still screen keeps delivering (unchanged or idle frames): every snapshot comes
    // within a few frame intervals instead of waiting for a change.
    for _ in 0..5 {
        let started = Instant::now();
        let snap = session.snapshot(Duration::from_secs(2)).expect("snapshot");
        let waited = started.elapsed();
        assert_eq!((snap.width, snap.height), (first.width, first.height));
        assert!(waited < Duration::from_millis(600), "waited {waited:?}");
    }
    let latest = session.latest();
    session.stop().expect("stop");
    let err = latest
        .wait_newer(0, Duration::from_millis(100))
        .unwrap_err();
    assert!(matches!(err, skydive_core::Error::Capture(m) if m == "stopped"));
}

#[test]
#[ignore = "needs Screen Recording permission"]
fn processes_unknown_to_the_system_are_reported() {
    assert!(screen_capture_permission());
    let bogus = 999_999;
    let session =
        CaptureSession::start(&options(vec![visible_app_pid(), bogus]), |_| true).expect("start");
    assert_eq!(session.missing_pids(), &[bogus]);
    let missing = session.update(&[bogus], &[]).expect("update");
    assert_eq!(missing, vec![bogus]);
    let missing = session.update(&[visible_app_pid()], &[]).expect("update");
    assert!(missing.is_empty());
    session.stop().expect("stop");
}
