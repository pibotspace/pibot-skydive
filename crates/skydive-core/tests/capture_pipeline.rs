//! Capture pipeline: from system frames to key/delta events.

use skydive_core::capture::{
    crop, points_to_pixels, DiffConfig, FrameEvent, FrameRef, FrameStatus, Pipeline, Rect, RectF,
};

const GREY: [u8; 4] = [100, 100, 100, 255];
const RED: [u8; 4] = [0, 0, 255, 255];

fn solid(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
    bgra.iter()
        .copied()
        .cycle()
        .take((width * height * 4) as usize)
        .collect()
}

fn set(buf: &mut [u8], width: u32, x: u32, y: u32, bgra: [u8; 4]) {
    let at = (y * width + x) as usize * 4;
    buf[at..at + 4].copy_from_slice(&bgra);
}

fn frame(width: u32, height: u32, buf: &[u8]) -> FrameRef<'_> {
    FrameRef::new(width, height, width as usize * 4, buf).unwrap()
}

fn rf(x: f64, y: f64, width: f64, height: f64) -> RectF {
    RectF {
        x,
        y,
        width,
        height,
    }
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn frame_status_matches_screen_capture_kit_raw_values() {
    assert_eq!(FrameStatus::from_raw(0), Some(FrameStatus::Complete));
    assert_eq!(FrameStatus::from_raw(1), Some(FrameStatus::Idle));
    assert_eq!(FrameStatus::from_raw(2), Some(FrameStatus::Blank));
    assert_eq!(FrameStatus::from_raw(3), Some(FrameStatus::Suspended));
    assert_eq!(FrameStatus::from_raw(4), Some(FrameStatus::Started));
    assert_eq!(FrameStatus::from_raw(5), Some(FrameStatus::Stopped));
    assert_eq!(FrameStatus::from_raw(6), None);
    assert_eq!(FrameStatus::from_raw(-1), None);
}

#[test]
fn points_become_covering_pixels_at_the_scale() {
    // Retina: 1 point = 2 pixels; fractional edges round outward.
    assert_eq!(
        points_to_pixels(&[rf(10.0, 5.0, 20.0, 10.0)], 2.0, 400, 200),
        vec![rect(20, 10, 40, 20)]
    );
    assert_eq!(
        points_to_pixels(&[rf(1.25, 1.25, 1.0, 1.0)], 2.0, 400, 200),
        vec![rect(2, 2, 3, 3)]
    );
}

#[test]
fn pixels_are_clipped_and_bad_rects_dropped() {
    let got = points_to_pixels(
        &[
            rf(-5.0, -5.0, 10.0, 10.0),       // clipped at the origin
            rf(190.0, 90.0, 50.0, 50.0),      // clipped at the far edge
            rf(500.0, 10.0, 5.0, 5.0),        // entirely outside
            rf(10.0, 10.0, 0.0, 5.0),         // empty
            rf(f64::NAN, 0.0, 5.0, 5.0),      // not a number
            rf(0.0, 0.0, f64::INFINITY, 5.0), // infinite
        ],
        1.0,
        200,
        100,
    );
    assert_eq!(got, vec![rect(0, 0, 5, 5), rect(190, 90, 10, 10)]);
}

#[test]
fn crop_copies_a_compact_region_and_clips() {
    let (w, h) = (8u32, 4u32);
    let buf: Vec<u8> = (0..w * h * 4).map(|i| i as u8).collect();
    let f = frame(w, h, &buf);
    let got = crop(&f, rect(1, 2, 2, 1));
    let start = ((2 * w + 1) * 4) as usize;
    assert_eq!(got, buf[start..start + 8].to_vec());
    // Partly outside: only the inside part, still compact (2 columns x 1 row here).
    assert_eq!(crop(&f, rect(6, 3, 10, 10)).len(), 2 * 4);
    assert!(crop(&f, rect(20, 20, 2, 2)).is_empty());
}

#[test]
fn first_complete_frame_is_a_key_frame_and_idle_is_silent() {
    let mut p = Pipeline::new(DiffConfig::default()).unwrap();
    let a = solid(64, 64, GREY);
    match p.process(&frame(64, 64, &a), FrameStatus::Complete, None, 1.0) {
        Some(FrameEvent::Key {
            width: 64,
            height: 64,
            bgra,
        }) => assert_eq!(bgra, a),
        other => panic!("expected a key frame, got {other:?}"),
    }
    assert_eq!(
        p.process(&frame(64, 64, &a), FrameStatus::Idle, None, 1.0),
        None
    );
    assert_eq!(
        p.process(&frame(64, 64, &a), FrameStatus::Started, None, 1.0),
        None
    );
    assert_eq!(
        p.process(&frame(64, 64, &a), FrameStatus::Complete, None, 1.0),
        None,
        "unchanged"
    );
}

#[test]
fn changes_become_delta_regions_with_their_pixels() {
    let mut p = Pipeline::new(DiffConfig::default()).unwrap();
    let a = solid(128, 128, GREY);
    p.process(&frame(128, 128, &a), FrameStatus::Complete, None, 1.0);
    let mut b = a.clone();
    set(&mut b, 128, 40, 5, RED);
    match p.process(&frame(128, 128, &b), FrameStatus::Complete, None, 1.0) {
        Some(FrameEvent::Delta {
            width: 128,
            height: 128,
            regions,
        }) => {
            assert_eq!(regions.len(), 1);
            let (r, pixels) = &regions[0];
            assert_eq!(*r, rect(32, 0, 32, 32));
            assert_eq!(pixels.len(), 32 * 32 * 4);
            assert_eq!(&pixels[(5 * 32 + 8) * 4..(5 * 32 + 8) * 4 + 4], &RED);
        }
        other => panic!("expected a delta, got {other:?}"),
    }
}

#[test]
fn system_dirty_rects_in_points_limit_the_diff() {
    let mut p = Pipeline::new(DiffConfig::default()).unwrap();
    let a = solid(128, 128, GREY);
    p.process(&frame(128, 128, &a), FrameStatus::Complete, None, 2.0);
    let mut b = a.clone();
    set(&mut b, 128, 100, 100, RED); // pixel (100, 100) = point (50, 50) at scale 2
    let f = frame(128, 128, &b);
    assert_eq!(
        p.process(
            &f,
            FrameStatus::Complete,
            Some(&[rf(0.0, 0.0, 10.0, 10.0)]),
            2.0
        ),
        None
    );
    assert!(matches!(
        p.process(
            &f,
            FrameStatus::Complete,
            Some(&[rf(49.0, 49.0, 2.0, 2.0)]),
            2.0
        ),
        Some(FrameEvent::Delta { .. })
    ));
}

#[test]
fn pausing_reports_once_and_the_next_frame_is_a_key_frame() {
    let mut p = Pipeline::new(DiffConfig::default()).unwrap();
    let a = solid(32, 32, GREY);
    p.process(&frame(32, 32, &a), FrameStatus::Complete, None, 1.0);
    for status in [
        FrameStatus::Blank,
        FrameStatus::Suspended,
        FrameStatus::Stopped,
    ] {
        let mut p2 = Pipeline::new(DiffConfig::default()).unwrap();
        p2.process(&frame(32, 32, &a), FrameStatus::Complete, None, 1.0);
        assert_eq!(
            p2.process(&frame(32, 32, &a), status, None, 1.0),
            Some(FrameEvent::Paused),
            "{status:?}"
        );
    }
    assert_eq!(
        p.process(&frame(32, 32, &a), FrameStatus::Suspended, None, 1.0),
        Some(FrameEvent::Paused)
    );
    assert_eq!(
        p.process(&frame(32, 32, &a), FrameStatus::Blank, None, 1.0),
        None,
        "already paused"
    );
    assert!(matches!(
        p.process(&frame(32, 32, &a), FrameStatus::Complete, None, 1.0),
        Some(FrameEvent::Key { .. })
    ));
}

#[test]
fn bad_config_is_rejected() {
    assert!(Pipeline::new(DiffConfig {
        tile: 0,
        ..DiffConfig::default()
    })
    .is_err());
}

#[test]
fn reset_makes_the_next_complete_frame_a_key_frame() {
    let mut p = Pipeline::new(DiffConfig::default()).unwrap();
    let a = solid(64, 64, GREY);
    p.process(&frame(64, 64, &a), FrameStatus::Complete, None, 1.0);
    assert_eq!(
        p.process(&frame(64, 64, &a), FrameStatus::Complete, None, 1.0),
        None
    );
    p.reset();
    assert!(matches!(
        p.process(&frame(64, 64, &a), FrameStatus::Complete, None, 1.0),
        Some(FrameEvent::Key { .. })
    ));
}
