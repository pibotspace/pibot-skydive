//! From system frames to key frames and changed regions.

use super::diff::{Change, ChangeDetector, DiffConfig, FrameRef, Rect};
use crate::Result;

/// Mirrors ScreenCaptureKit's `SCFrameStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStatus {
    Complete,
    Idle,
    Blank,
    Suspended,
    Started,
    Stopped,
}

impl FrameStatus {
    /// Maps the raw `SCFrameStatus` value; unknown values give `None`.
    pub fn from_raw(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::Complete),
            1 => Some(Self::Idle),
            2 => Some(Self::Blank),
            3 => Some(Self::Suspended),
            4 => Some(Self::Started),
            5 => Some(Self::Stopped),
            _ => None,
        }
    }
}

/// A rectangle in points; `scale` converts it to pixels. ScreenCaptureKit's dirty rects are
/// already in frame pixels (measured on macOS 27.3), so the capture passes scale 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Converts point rectangles to the pixel rectangles that cover them, clipped to the frame.
pub fn points_to_pixels(rects: &[RectF], scale: f64, width: u32, height: u32) -> Vec<Rect> {
    let w = width as f64;
    let h = height as f64;
    rects
        .iter()
        .filter(|r| {
            r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()
        })
        .filter_map(|r| {
            let x0 = (r.x * scale).floor().max(0.0).min(w) as u32;
            let y0 = (r.y * scale).floor().max(0.0).min(h) as u32;
            let x1 = ((r.x + r.width) * scale).ceil().max(0.0).min(w) as u32;
            let y1 = ((r.y + r.height) * scale).ceil().max(0.0).min(h) as u32;
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            Some(Rect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            })
        })
        .collect()
}

/// Compact BGRA copy of `rect`, clipped to the frame; empty when it lies outside.
pub fn crop(frame: &FrameRef<'_>, rect: Rect) -> Vec<u8> {
    let w = frame.width();
    let h = frame.height();
    let x0 = rect.x.min(w);
    let y0 = rect.y.min(h);
    let x1 = rect.x.saturating_add(rect.width).min(w);
    let y1 = rect.y.saturating_add(rect.height).min(h);
    if x0 >= x1 || y0 >= y1 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((x1 - x0) as usize * (y1 - y0) as usize * 4);
    for y in y0..y1 {
        out.extend_from_slice(&frame.row(y)[x0 as usize * 4..x1 as usize * 4]);
    }
    out
}

/// What the host receives for one system frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameEvent {
    /// The whole frame, compact BGRA.
    Key {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    /// Only the changed regions, each with its compact BGRA pixels.
    Delta {
        width: u32,
        height: u32,
        regions: Vec<(Rect, Vec<u8>)>,
    },
    /// The stream shows nothing useful (blank, suspended or stopped).
    Paused,
}

/// Turns system frames into events, keeping the change detector's state.
pub struct Pipeline {
    detector: ChangeDetector,
    paused: bool,
}

impl Pipeline {
    /// Fails when the diff config is invalid (see `ChangeDetector::new`).
    pub fn new(cfg: DiffConfig) -> Result<Self> {
        Ok(Self {
            detector: ChangeDetector::new(cfg)?,
            paused: false,
        })
    }

    pub fn process(
        &mut self,
        frame: &FrameRef<'_>,
        status: FrameStatus,
        dirty: Option<&[RectF]>,
        scale: f64,
    ) -> Option<FrameEvent> {
        match status {
            FrameStatus::Complete => {
                self.paused = false;
                let hint = dirty.map(|d| points_to_pixels(d, scale, frame.width(), frame.height()));
                match self.detector.push(frame, hint.as_deref()) {
                    Change::Unchanged => None,
                    Change::Full => Some(FrameEvent::Key {
                        width: frame.width(),
                        height: frame.height(),
                        bgra: crop(
                            frame,
                            Rect {
                                x: 0,
                                y: 0,
                                width: frame.width(),
                                height: frame.height(),
                            },
                        ),
                    }),
                    Change::Regions(regions) => Some(FrameEvent::Delta {
                        width: frame.width(),
                        height: frame.height(),
                        regions: regions
                            .into_iter()
                            .map(|r| {
                                let pixels = crop(frame, r);
                                (r, pixels)
                            })
                            .collect(),
                    }),
                }
            }
            other => self.process_status(other),
        }
    }

    /// Forget the base frame so the next complete frame is a key frame (the consumer missed
    /// an event and can no longer apply deltas).
    pub fn reset(&mut self) {
        self.detector.reset();
        self.paused = false;
    }

    /// A system frame that carries no pixels (idle, blank, ...). A complete frame without
    /// pixels cannot be diffed and is ignored.
    pub fn process_status(&mut self, status: FrameStatus) -> Option<FrameEvent> {
        match status {
            FrameStatus::Complete | FrameStatus::Idle | FrameStatus::Started => None,
            FrameStatus::Blank | FrameStatus::Suspended | FrameStatus::Stopped => {
                if self.paused {
                    return None;
                }
                self.paused = true;
                self.detector.reset();
                Some(FrameEvent::Paused)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{crop, points_to_pixels, FrameStatus, RectF};
    use crate::capture::diff::{FrameRef, Rect};

    #[test]
    fn from_raw_maps_the_six_known_values_and_rejects_the_rest() {
        assert_eq!(FrameStatus::from_raw(0), Some(FrameStatus::Complete));
        assert_eq!(FrameStatus::from_raw(1), Some(FrameStatus::Idle));
        assert_eq!(FrameStatus::from_raw(2), Some(FrameStatus::Blank));
        assert_eq!(FrameStatus::from_raw(3), Some(FrameStatus::Suspended));
        assert_eq!(FrameStatus::from_raw(4), Some(FrameStatus::Started));
        assert_eq!(FrameStatus::from_raw(5), Some(FrameStatus::Stopped));
        assert_eq!(FrameStatus::from_raw(6), None);
        assert_eq!(FrameStatus::from_raw(-1), None);
        assert_eq!(FrameStatus::from_raw(i64::MAX), None);
        assert_eq!(FrameStatus::from_raw(i64::MIN), None);
    }

    #[test]
    fn crop_of_the_whole_frame_equals_the_compact_buffer() {
        // 4x2 frame with a 20-byte stride: 16 pixel bytes + 4 padding bytes per row.
        let mut buf = vec![0u8; 20 * 2];
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let frame = FrameRef::new(4, 2, 20, &buf).unwrap();
        let got = crop(
            &frame,
            Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 2,
            },
        );
        assert_eq!(
            got,
            vec![
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 20, 21, 22, 23, 24, 25, 26,
                27, 28, 29, 30, 31, 32, 33, 34, 35
            ]
        );
    }

    #[test]
    fn points_to_pixels_drops_degenerate_rects() {
        let empty = points_to_pixels(
            &[RectF {
                x: 3.0,
                y: 0.0,
                width: 0.0,
                height: 5.0,
            }],
            1.0,
            100,
            100,
        );
        assert!(empty.is_empty());
        let outside = points_to_pixels(
            &[RectF {
                x: 200.0,
                y: 0.0,
                width: 5.0,
                height: 5.0,
            }],
            1.0,
            100,
            100,
        );
        assert!(outside.is_empty());
        let nan = points_to_pixels(
            &[RectF {
                x: f64::NAN,
                y: 0.0,
                width: 5.0,
                height: 5.0,
            }],
            1.0,
            100,
            100,
        );
        assert!(nan.is_empty());
    }
}
