//! Tile-based frame diff: which parts of the screen changed.

use std::collections::HashMap;

use crate::{Error, Result};

/// A rectangle in frame pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A borrowed BGRA8 frame. `stride` is bytes per row and may include padding.
#[derive(Debug, Clone, Copy)]
pub struct FrameRef<'a> {
    width: u32,
    height: u32,
    stride: usize,
    bgra: &'a [u8],
}

impl<'a> FrameRef<'a> {
    /// Creates a frame view over `bgra`, validating the geometry.
    ///
    /// Fails with `Error::Capture` when width or height is 0, `stride < width * 4`,
    /// or `bgra.len() < stride * (height - 1) + width * 4` (the last row needs no padding).
    pub fn new(width: u32, height: u32, stride: usize, bgra: &'a [u8]) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(Error::Capture(
                "frame width and height must be > 0".to_string(),
            ));
        }
        let row = width as usize * 4;
        if stride < row {
            return Err(Error::Capture(
                "stride is smaller than width * 4".to_string(),
            ));
        }
        if bgra.len() < stride * (height as usize - 1) + row {
            return Err(Error::Capture(
                "bgra buffer too small for the claimed frame size".to_string(),
            ));
        }
        Ok(Self {
            width,
            height,
            stride,
            bgra,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The `width * 4` pixel bytes of row `y` (no padding).
    pub(crate) fn row(&self, y: u32) -> &'a [u8] {
        let start = y as usize * self.stride;
        &self.bgra[start..start + self.width as usize * 4]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffConfig {
    /// Tile edge in pixels.
    pub tile: u32,
    /// A channel must differ by more than this to count.
    pub threshold: u8,
    /// Above this share of the frame area a change is reported as `Full`. In (0, 1].
    pub full_ratio: f32,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            tile: 32,
            threshold: 8,
            full_ratio: 0.5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Unchanged,
    Full,
    Regions(Vec<Rect>),
}

/// True when the half-open interval `[ax, ax + aw)` overlaps `[bx, bx + bw)`.
fn overlaps(ax: u32, aw: u32, bx: u32, bw: u32) -> bool {
    ax < bx.saturating_add(bw) && bx < ax.saturating_add(aw)
}

/// Changed tiles of `next` against `prev`, merged into rectangles sorted by (y, x).
pub fn diff_tiles(
    prev: &FrameRef<'_>,
    next: &FrameRef<'_>,
    cfg: &DiffConfig,
    hint: Option<&[Rect]>,
) -> Result<Vec<Rect>> {
    if cfg.tile == 0 {
        return Err(Error::Capture("tile must be > 0".to_string()));
    }
    if prev.width() != next.width() || prev.height() != next.height() {
        return Err(Error::Capture("frame size mismatch".to_string()));
    }

    let (w, h) = (prev.width(), prev.height());
    let tile = cfg.tile;
    let cols = w.div_ceil(tile);
    let rows = h.div_ceil(tile);

    // Hint rectangles with positive area; a tile is compared only when it overlaps one.
    let hints: Vec<Rect> = match hint {
        Some(hints) => hints
            .iter()
            .copied()
            .filter(|r| r.width > 0 && r.height > 0)
            .collect(),
        None => Vec::new(),
    };
    let use_hint = hint.is_some();

    let mut out: Vec<Rect> = Vec::new();
    // Open rectangles per (x, width) span, carrying (y_start, height_so_far).
    let mut open: HashMap<(u32, u32), (u32, u32)> = HashMap::new();

    // The sentinel row `rows` closes every open rectangle.
    for r in 0..=rows {
        let runs: Vec<(u32, u32)> = if r < rows {
            let y0 = r * tile;
            let y1 = (y0 + tile).min(h);
            let mut runs = Vec::new();
            let mut c0: Option<u32> = None;
            for c in 0..cols {
                let x0 = c * tile;
                let x1 = (x0 + tile).min(w);
                // Without a hint every tile is compared; with a hint only tiles
                // overlapping a hint rectangle are compared, the rest count as unchanged.
                let changed = if use_hint {
                    let in_hint = hints.iter().any(|hr| {
                        overlaps(x0, x1 - x0, hr.x, hr.width)
                            && overlaps(y0, y1 - y0, hr.y, hr.height)
                    });
                    in_hint && tile_changed(prev, next, cfg, x0, y0, x1, y1)
                } else {
                    tile_changed(prev, next, cfg, x0, y0, x1, y1)
                };
                match (c0, changed) {
                    (Some(start), false) => {
                        runs.push((start * tile, x0 - start * tile));
                        c0 = None;
                    }
                    (None, true) => c0 = Some(c),
                    (Some(_), true) | (None, false) => {}
                }
            }
            if let Some(start) = c0 {
                runs.push((start * tile, w - start * tile));
            }
            runs
        } else {
            Vec::new()
        };

        // Close open rectangles whose span does not continue into this row.
        open.retain(|key, value| {
            if runs.contains(key) {
                true
            } else {
                let (x, width) = *key;
                let (y, height) = *value;
                out.push(Rect {
                    x,
                    y,
                    width,
                    height,
                });
                false
            }
        });
        // Extend or open rectangles for the runs of this row.
        for (x, width) in runs {
            let y = r * tile;
            let height = ((r + 1) * tile).min(h) - y;
            match open.get_mut(&(x, width)) {
                Some((_, height_so_far)) => *height_so_far += height,
                None => {
                    open.insert((x, width), (y, height));
                }
            }
        }
    }

    out.sort_unstable_by_key(|r| (r.y, r.x));
    Ok(out)
}

/// True when any B, G or R channel of some pixel in `[x0, x1) × [y0, y1)`
/// differs between `prev` and `next` by more than `threshold`. Alpha is ignored.
fn tile_changed(
    prev: &FrameRef<'_>,
    next: &FrameRef<'_>,
    cfg: &DiffConfig,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> bool {
    for y in y0..y1 {
        let a = &prev.row(y)[x0 as usize * 4..x1 as usize * 4];
        let b = &next.row(y)[x0 as usize * 4..x1 as usize * 4];
        for (pa, pb) in a.chunks(4).zip(b.chunks(4)) {
            // Compare B, G and R only; the alpha byte (index 3) is ignored.
            if pa[0].abs_diff(pb[0]) > cfg.threshold
                || pa[1].abs_diff(pb[1]) > cfg.threshold
                || pa[2].abs_diff(pb[2]) > cfg.threshold
            {
                return true;
            }
        }
    }
    false
}

/// Keeps the last reported frame and classifies each new one.
pub struct ChangeDetector {
    cfg: DiffConfig,
    last: Option<(u32, u32, Vec<u8>)>,
}

impl ChangeDetector {
    /// Creates a detector from `cfg`; fails when `tile == 0` or `full_ratio` is not in (0, 1].
    pub fn new(cfg: DiffConfig) -> Result<Self> {
        if cfg.tile == 0 {
            return Err(Error::Capture("tile must be > 0".to_string()));
        }
        if !(cfg.full_ratio > 0.0 && cfg.full_ratio <= 1.0) {
            return Err(Error::Capture("full_ratio must be in (0, 1]".to_string()));
        }
        Ok(Self { cfg, last: None })
    }

    /// Compares `frame` against the last reported frame and returns the change.
    pub fn push(&mut self, frame: &FrameRef<'_>, hint: Option<&[Rect]>) -> Change {
        // `None` means "no base frame to compare against": report a full repaint.
        let rects = match &self.last {
            Some((w, h, last)) => {
                if *w != frame.width() || *h != frame.height() {
                    None
                } else {
                    let prev = FrameRef::new(*w, *h, *w as usize * 4, last).expect("stored frame");
                    // A failed comparison counts as a full repaint.
                    diff_tiles(&prev, frame, &self.cfg, hint).ok()
                }
            }
            None => None,
        };
        let Some(rects) = rects else {
            self.last = Some((frame.width(), frame.height(), compact(frame)));
            return Change::Full;
        };
        if rects.is_empty() {
            // Slow drift accumulates against the last *reported* frame.
            return Change::Unchanged;
        }
        let area: u64 = rects.iter().map(|r| r.width as u64 * r.height as u64).sum();
        let total = frame.width() as u64 * frame.height() as u64;
        let full = area as f64 > f64::from(self.cfg.full_ratio) * (total as f64);
        self.last = Some((frame.width(), frame.height(), compact(frame)));
        if full {
            Change::Full
        } else {
            Change::Regions(rects)
        }
    }

    /// Forget the base frame; the next push reports `Full`.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// Copies the pixel bytes of `frame` into a compact, stride-free buffer.
fn compact(frame: &FrameRef<'_>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(frame.width() as usize * frame.height() as usize * 4);
    for y in 0..frame.height() {
        buf.extend_from_slice(frame.row(y));
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::{DiffConfig, FrameRef};

    #[test]
    fn default_config_is_32px_tiles_threshold_8_half_screen() {
        let cfg = DiffConfig::default();
        assert_eq!(cfg.tile, 32);
        assert_eq!(cfg.threshold, 8);
        assert!((cfg.full_ratio - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn row_returns_only_pixel_bytes_and_skips_padding() {
        // 4x2 frame with a 20-byte stride: 16 pixel bytes + 4 padding bytes per row.
        let mut buf = vec![0u8; 20 * 2];
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = i as u8;
        }
        let frame = FrameRef::new(4, 2, 20, &buf).unwrap();
        assert_eq!(frame.row(0).len(), 16);
        assert_eq!(frame.row(1).len(), 16);
        assert_eq!(
            frame.row(0),
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
        assert_eq!(
            frame.row(1),
            &[20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35]
        );
    }
}
