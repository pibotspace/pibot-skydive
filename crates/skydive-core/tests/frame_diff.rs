//! Tile-based frame diff and change detection.

use skydive_core::capture::{diff_tiles, Change, ChangeDetector, DiffConfig, FrameRef, Rect};
use skydive_core::Error;

/// Tightly packed BGRA frame filled with one colour.
fn solid(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
    bgra.iter()
        .copied()
        .cycle()
        .take((width * height * 4) as usize)
        .collect()
}

fn set(buf: &mut [u8], stride: usize, x: u32, y: u32, bgra: [u8; 4]) {
    let at = y as usize * stride + x as usize * 4;
    buf[at..at + 4].copy_from_slice(&bgra);
}

fn frame(width: u32, height: u32, buf: &[u8]) -> FrameRef<'_> {
    FrameRef::new(width, height, width as usize * 4, buf).unwrap()
}

const GREY: [u8; 4] = [100, 100, 100, 255];
const RED: [u8; 4] = [0, 0, 255, 255];

fn cfg() -> DiffConfig {
    DiffConfig::default()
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
fn default_config_is_32px_tiles_threshold_8_half_screen() {
    let c = DiffConfig::default();
    assert_eq!((c.tile, c.threshold), (32, 8));
    assert!((c.full_ratio - 0.5).abs() < f32::EPSILON);
}

#[test]
fn frame_ref_rejects_bad_geometry() {
    let buf = solid(4, 4, GREY);
    assert!(matches!(
        FrameRef::new(0, 4, 16, &buf),
        Err(Error::Capture(_))
    ));
    assert!(matches!(
        FrameRef::new(4, 0, 16, &buf),
        Err(Error::Capture(_))
    ));
    assert!(
        matches!(FrameRef::new(4, 4, 12, &buf), Err(Error::Capture(_))),
        "stride < width*4"
    );
    assert!(
        matches!(FrameRef::new(4, 5, 16, &buf), Err(Error::Capture(_))),
        "buffer too short"
    );
    // The last row needs only width*4 bytes, not a full stride.
    let tight = vec![0u8; 20 * 3 + 16];
    assert!(FrameRef::new(4, 4, 20, &tight).is_ok());
}

#[test]
fn identical_frames_have_no_dirty_tiles() {
    let a = solid(100, 80, GREY);
    let b = a.clone();
    assert_eq!(
        diff_tiles(&frame(100, 80, &a), &frame(100, 80, &b), &cfg(), None).unwrap(),
        vec![]
    );
}

#[test]
fn one_changed_pixel_marks_its_tile() {
    let a = solid(100, 80, GREY);
    let mut b = a.clone();
    set(&mut b, 400, 40, 5, RED);
    let got = diff_tiles(&frame(100, 80, &a), &frame(100, 80, &b), &cfg(), None).unwrap();
    assert_eq!(got, vec![rect(32, 0, 32, 32)]);
}

#[test]
fn changes_within_threshold_and_alpha_are_ignored() {
    let a = solid(64, 64, GREY);
    let mut b = a.clone();
    set(&mut b, 256, 3, 3, [108, 92, 100, 255]); // |delta| == 8: not more than the threshold
    set(&mut b, 256, 40, 40, [100, 100, 100, 0]); // alpha only
    assert_eq!(
        diff_tiles(&frame(64, 64, &a), &frame(64, 64, &b), &cfg(), None).unwrap(),
        vec![]
    );
    set(&mut b, 256, 3, 3, [109, 100, 100, 255]); // 9 > 8
    assert_eq!(
        diff_tiles(&frame(64, 64, &a), &frame(64, 64, &b), &cfg(), None).unwrap(),
        vec![rect(0, 0, 32, 32)]
    );
}

#[test]
fn edge_tiles_are_clipped_to_the_frame() {
    let a = solid(70, 40, GREY);
    let mut b = a.clone();
    set(&mut b, 280, 69, 39, RED);
    let got = diff_tiles(&frame(70, 40, &a), &frame(70, 40, &b), &cfg(), None).unwrap();
    assert_eq!(got, vec![rect(64, 32, 6, 8)]);
}

#[test]
fn adjacent_tiles_in_a_row_merge_and_gaps_split() {
    let a = solid(128, 32, GREY);
    let mut b = a.clone();
    set(&mut b, 512, 1, 1, RED);
    set(&mut b, 512, 33, 1, RED);
    set(&mut b, 512, 100, 1, RED);
    let got = diff_tiles(&frame(128, 32, &a), &frame(128, 32, &b), &cfg(), None).unwrap();
    assert_eq!(got, vec![rect(0, 0, 64, 32), rect(96, 0, 32, 32)]);
}

#[test]
fn runs_with_the_same_span_merge_down_rows() {
    let a = solid(96, 96, GREY);
    let mut b = a.clone();
    // Column 0, rows 0 and 1: same span → one rect.
    set(&mut b, 384, 2, 2, RED);
    set(&mut b, 384, 2, 40, RED);
    // Row 2: tiles 0..=1 — different span from the rect above, stays separate.
    set(&mut b, 384, 2, 70, RED);
    set(&mut b, 384, 40, 70, RED);
    let got = diff_tiles(&frame(96, 96, &a), &frame(96, 96, &b), &cfg(), None).unwrap();
    assert_eq!(got, vec![rect(0, 0, 32, 64), rect(0, 64, 64, 32)]);
}

#[test]
fn hint_limits_which_tiles_are_compared() {
    let a = solid(128, 64, GREY);
    let mut b = a.clone();
    set(&mut b, 512, 100, 50, RED); // tile (3, 1)
    let (fa, fb) = (frame(128, 64, &a), frame(128, 64, &b));
    assert_eq!(
        diff_tiles(&fa, &fb, &cfg(), Some(&[rect(0, 0, 40, 40)])).unwrap(),
        vec![]
    );
    assert_eq!(
        diff_tiles(&fa, &fb, &cfg(), Some(&[rect(99, 49, 2, 2)])).unwrap(),
        vec![rect(96, 32, 32, 32)]
    );
    assert_eq!(
        diff_tiles(&fa, &fb, &cfg(), Some(&[rect(96, 0, 32, 10)])).unwrap(),
        vec![],
        "same column, other row"
    );
    assert_eq!(
        diff_tiles(&fa, &fb, &cfg(), Some(&[rect(0, 40, 40, 10)])).unwrap(),
        vec![],
        "same row, other column"
    );
    assert_eq!(
        diff_tiles(
            &fa,
            &fb,
            &cfg(),
            Some(&[rect(u32::MAX - 1, u32::MAX - 1, u32::MAX, u32::MAX)])
        )
        .unwrap(),
        vec![],
        "huge hint must not overflow"
    );
    assert_eq!(diff_tiles(&fa, &fb, &cfg(), Some(&[])).unwrap(), vec![]);
    assert_eq!(
        diff_tiles(&fa, &fb, &cfg(), Some(&[rect(100, 50, 0, 5)])).unwrap(),
        vec![],
        "empty hint rect"
    );
}

#[test]
fn row_padding_is_never_compared() {
    let (w, h, stride) = (8u32, 8u32, 8 * 4 + 16);
    let mut a = vec![7u8; stride * h as usize];
    let mut b = vec![7u8; stride * h as usize];
    for row in 0..h as usize {
        a[row * stride + 32..row * stride + stride].fill(0);
        b[row * stride + 32..row * stride + stride].fill(255);
    }
    let fa = FrameRef::new(w, h, stride, &a).unwrap();
    let fb = FrameRef::new(w, h, stride, &b).unwrap();
    assert_eq!(diff_tiles(&fa, &fb, &cfg(), None).unwrap(), vec![]);
}

#[test]
fn diff_rejects_mismatched_sizes_and_zero_tile() {
    let a = solid(32, 32, GREY);
    let b = solid(64, 32, GREY);
    assert!(matches!(
        diff_tiles(&frame(32, 32, &a), &frame(64, 32, &b), &cfg(), None),
        Err(Error::Capture(_))
    ));
    let zero = DiffConfig { tile: 0, ..cfg() };
    assert!(matches!(
        diff_tiles(&frame(32, 32, &a), &frame(32, 32, &a), &zero, None),
        Err(Error::Capture(_))
    ));
}

#[test]
fn detector_reports_full_unchanged_regions() {
    let mut d = ChangeDetector::new(cfg()).unwrap();
    let a = solid(128, 128, GREY);
    assert_eq!(
        d.push(&frame(128, 128, &a), None),
        Change::Full,
        "first frame"
    );
    assert_eq!(d.push(&frame(128, 128, &a), None), Change::Unchanged);
    let mut b = a.clone();
    set(&mut b, 512, 5, 5, RED);
    assert_eq!(
        d.push(&frame(128, 128, &b), None),
        Change::Regions(vec![rect(0, 0, 32, 32)])
    );
    assert_eq!(
        d.push(&frame(128, 128, &b), None),
        Change::Unchanged,
        "compares against the last pushed change"
    );
    let c = solid(128, 128, RED);
    assert_eq!(
        d.push(&frame(128, 128, &c), None),
        Change::Full,
        "more than half the area"
    );
    let small = solid(64, 64, RED);
    assert_eq!(
        d.push(&frame(64, 64, &small), None),
        Change::Full,
        "size changed"
    );
    assert_eq!(
        d.push(&frame(64, 64, &small), Some(&[])),
        Change::Unchanged,
        "empty system hint"
    );
    d.reset();
    assert_eq!(
        d.push(&frame(64, 64, &small), None),
        Change::Full,
        "after reset"
    );
}

#[test]
fn detector_accumulates_slow_drift_against_the_last_reported_frame() {
    let mut d = ChangeDetector::new(cfg()).unwrap();
    let a = solid(64, 64, GREY);
    assert_eq!(d.push(&frame(64, 64, &a), None), Change::Full);
    let mut b = a.clone();
    set(&mut b, 256, 1, 1, [105, 100, 100, 255]); // +5: under threshold
    assert_eq!(d.push(&frame(64, 64, &b), None), Change::Unchanged);
    set(&mut b, 256, 1, 1, [110, 100, 100, 255]); // +10 from the last reported frame
    assert_eq!(
        d.push(&frame(64, 64, &b), None),
        Change::Regions(vec![rect(0, 0, 32, 32)])
    );
}

#[test]
fn detector_rejects_bad_config() {
    assert!(matches!(
        ChangeDetector::new(DiffConfig { tile: 0, ..cfg() }),
        Err(Error::Capture(_))
    ));
    assert!(matches!(
        ChangeDetector::new(DiffConfig {
            full_ratio: 0.0,
            ..cfg()
        }),
        Err(Error::Capture(_))
    ));
    assert!(matches!(
        ChangeDetector::new(DiffConfig {
            full_ratio: 1.5,
            ..cfg()
        }),
        Err(Error::Capture(_))
    ));
    assert!(ChangeDetector::new(DiffConfig {
        full_ratio: 1.0,
        ..cfg()
    })
    .is_ok());
}
