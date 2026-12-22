//! Newest image and snapshots that are newer than a request.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use skydive_core::capture::{FrameEvent, LatestFrame, Rect, Snapshot};
use skydive_core::Error;

fn key(w: u32, h: u32, fill: u8) -> FrameEvent {
    FrameEvent::Key {
        width: w,
        height: h,
        bgra: vec![fill; (w * h * 4) as usize],
    }
}

fn is(err: &Error, text: &str) -> bool {
    matches!(err, Error::Capture(m) if m == text)
}

const SHORT: Duration = Duration::from_millis(60);
const LONG: Duration = Duration::from_secs(2);

#[test]
fn starts_empty_and_times_out() {
    let latest = LatestFrame::new();
    assert_eq!(latest.seq(), 0);
    let started = Instant::now();
    let err = latest.wait_newer(0, SHORT).unwrap_err();
    assert!(is(&err, "timeout"), "{err:?}");
    assert!(started.elapsed() >= SHORT);
}

#[test]
fn key_frame_is_returned_as_a_copy() {
    let latest = LatestFrame::new();
    assert!(latest.apply(&key(4, 3, 7)));
    assert_eq!(latest.seq(), 1);
    let snap = latest.wait_newer(0, LONG).unwrap();
    assert_eq!(
        snap,
        Snapshot {
            width: 4,
            height: 3,
            bgra: vec![7; 48]
        }
    );
}

#[test]
fn a_snapshot_needs_a_delivery_after_the_request() {
    let latest = LatestFrame::new();
    latest.apply(&key(2, 2, 1));
    let now = latest.seq();
    assert!(is(&latest.wait_newer(now, SHORT).unwrap_err(), "timeout"));
}

#[test]
fn heartbeat_from_another_thread_releases_the_waiter() {
    let latest = Arc::new(LatestFrame::new());
    latest.apply(&key(2, 2, 9));
    let after = latest.seq();
    let other = latest.clone();
    let beat = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        other.heartbeat();
    });
    let started = Instant::now();
    let snap = latest.wait_newer(after, LONG).unwrap();
    beat.join().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(30));
    assert_eq!(snap.bgra, vec![9; 16]);
    assert_eq!(latest.seq(), after + 1);
}

#[test]
fn heartbeats_without_a_key_frame_keep_waiting() {
    let latest = LatestFrame::new();
    latest.heartbeat();
    latest.heartbeat();
    assert_eq!(latest.seq(), 2);
    assert!(is(&latest.wait_newer(0, SHORT).unwrap_err(), "timeout"));
}

#[test]
fn delta_patches_only_its_regions() {
    let latest = LatestFrame::new();
    latest.apply(&key(4, 4, 0));
    let region = Rect {
        x: 1,
        y: 2,
        width: 2,
        height: 1,
    };
    assert!(latest.apply(&FrameEvent::Delta {
        width: 4,
        height: 4,
        regions: vec![(region, vec![5; 8])],
    }));
    let snap = latest.wait_newer(1, LONG).unwrap();
    for y in 0..4u32 {
        for x in 0..4u32 {
            let px = &snap.bgra[((y * 4 + x) * 4) as usize..][..4];
            let inside = y == 2 && (1..3).contains(&x);
            assert_eq!(px, if inside { [5; 4] } else { [0; 4] }, "pixel {x},{y}");
        }
    }
}

#[test]
fn delta_without_a_base_fails_and_still_counts_as_a_delivery() {
    let latest = LatestFrame::new();
    let ok = latest.apply(&FrameEvent::Delta {
        width: 2,
        height: 2,
        regions: vec![(
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            vec![1; 4],
        )],
    });
    assert!(!ok);
    assert_eq!(latest.seq(), 1);
    assert!(is(&latest.wait_newer(0, SHORT).unwrap_err(), "timeout"));
}

#[test]
fn delta_of_another_size_drops_the_base() {
    let latest = LatestFrame::new();
    latest.apply(&key(4, 4, 3));
    assert!(!latest.apply(&FrameEvent::Delta {
        width: 8,
        height: 8,
        regions: vec![],
    }));
    assert!(is(&latest.wait_newer(0, SHORT).unwrap_err(), "timeout"));
    assert!(latest.apply(&key(8, 8, 4)));
    assert_eq!(latest.wait_newer(0, LONG).unwrap().width, 8);
}

#[test]
fn a_bad_region_rejects_the_whole_delta() {
    let latest = LatestFrame::new();
    latest.apply(&key(4, 4, 0));
    let good = (
        Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        vec![9; 4],
    );
    for bad in [
        // Out of the frame.
        (
            Rect {
                x: 3,
                y: 3,
                width: 2,
                height: 1,
            },
            vec![9; 8],
        ),
        // Overflowing coordinates.
        (
            Rect {
                x: u32::MAX,
                y: 0,
                width: 2,
                height: 1,
            },
            vec![9; 8],
        ),
        // Wrong pixel count.
        (
            Rect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
            vec![9; 12],
        ),
    ] {
        latest.apply(&key(4, 4, 0));
        assert!(!latest.apply(&FrameEvent::Delta {
            width: 4,
            height: 4,
            regions: vec![good.clone(), bad],
        }));
        let after = latest.seq() - 1;
        assert!(
            is(&latest.wait_newer(after, SHORT).unwrap_err(), "timeout"),
            "the base is gone, nothing partial is served"
        );
    }
}

#[test]
fn key_frame_with_wrong_length_is_rejected() {
    let latest = LatestFrame::new();
    assert!(!latest.apply(&FrameEvent::Key {
        width: 4,
        height: 4,
        bgra: vec![0; 10],
    }));
    assert!(is(&latest.wait_newer(0, SHORT).unwrap_err(), "timeout"));
}

#[test]
fn paused_reports_paused_until_the_next_key_frame() {
    let latest = LatestFrame::new();
    latest.apply(&key(2, 2, 1));
    assert!(latest.apply(&FrameEvent::Paused));
    assert!(is(&latest.wait_newer(0, LONG).unwrap_err(), "paused"));
    latest.heartbeat();
    assert!(is(&latest.wait_newer(0, LONG).unwrap_err(), "paused"));
    latest.apply(&key(2, 2, 6));
    assert_eq!(latest.wait_newer(0, LONG).unwrap().bgra, vec![6; 16]);
}

#[test]
fn close_wakes_waiters_and_ignores_later_deliveries() {
    let latest = Arc::new(LatestFrame::new());
    latest.apply(&key(2, 2, 1));
    let after = latest.seq();
    let other = latest.clone();
    let waiter = thread::spawn(move || {
        let started = Instant::now();
        (
            other.wait_newer(after, Duration::from_secs(5)),
            started.elapsed(),
        )
    });
    thread::sleep(Duration::from_millis(40));
    latest.close();
    let (result, waited) = waiter.join().unwrap();
    assert!(is(&result.unwrap_err(), "stopped"));
    assert!(
        waited < Duration::from_secs(2),
        "woken by close, not by the timeout"
    );
    assert!(latest.apply(&key(2, 2, 2)));
    latest.heartbeat();
    assert_eq!(latest.seq(), after);
    assert!(is(&latest.wait_newer(0, SHORT).unwrap_err(), "stopped"));
    latest.close();
}

#[test]
fn latest_frame_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LatestFrame>();
    let _ = LatestFrame::default();
}
