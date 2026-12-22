//! Model-ready images from a captured frame: crop, scale down, JPEG within a byte budget.
//!
//! The host asks for the picture it will send to a model, so only a few hundred kilobytes
//! cross to JavaScript instead of a full-resolution BGRA frame. Pixels the capture left empty
//! (alpha 0: nothing of a granted app there) are painted one flat grey, so nothing of them
//! survives scaling or JPEG and the model sees a plain area.

use jpeg_encoder::{ColorType, Encoder};

use super::Rect;
use crate::{Error, Result};

/// Qualities tried in order for the byte budget. Screenshots are text-heavy, so quality drops
/// before size does.
const QUALITIES: [u8; 4] = [80, 65, 50, 40];
/// Each size step is 0.75× the previous one; below this edge the last attempt is returned.
const MIN_EDGE: u32 = 320;
/// The grey that empty pixels become (same bytes in BGRA and RGBA).
const EMPTY: [u8; 4] = [128, 128, 128, 255];

/// What to make of the frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageRequest {
    /// Part of the frame, in frame pixels; `None` is the whole frame. Clipped to the frame.
    pub crop: Option<Rect>,
    /// Longest edge of the result; the image is only ever scaled down.
    pub max_edge: u32,
    /// Byte budget of the JPEG. Quality, then size, give way until it fits.
    pub max_bytes: usize,
}

/// The cropped and scaled pixels, before encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    /// Compact BGRA.
    pub bgra: Vec<u8>,
    /// The crop actually used, in frame pixels.
    pub crop: Rect,
    /// Share of the crop's pixels that showed something (alpha above 0), 0.0..=1.0. A window
    /// on another Space, minimised or off this display leaves its area empty.
    pub coverage: f32,
    /// Whether every shown pixel had the same colour (a blank surface).
    pub uniform: bool,
}

/// A JPEG of the request.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedImage {
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    pub quality: u8,
    pub crop: Rect,
    pub coverage: f32,
    pub uniform: bool,
}

/// Crops the frame, paints empty pixels grey and scales it to fit `max_edge`.
pub fn prepare(
    width: u32,
    height: u32,
    bgra: &[u8],
    crop: Option<Rect>,
    max_edge: u32,
) -> Result<Pixels> {
    if bgra.len() as u64 != width as u64 * height as u64 * 4 {
        return Err(Error::Capture(
            "image size does not match its pixels".into(),
        ));
    }
    let full = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    let crop = match crop {
        Some(r) => clip(r, full),
        None => Some(full),
    }
    .filter(|r| r.width > 0 && r.height > 0)
    .ok_or_else(|| Error::Capture("region outside the capture".into()))?;
    if max_edge == 0 {
        return Err(Error::Capture("max edge must be above 0".into()));
    }

    let (cw, ch) = (crop.width as usize, crop.height as usize);
    let mut out = vec![0u8; cw * ch * 4];
    let (mut shown, mut first, mut uniform) = (0usize, None::<[u8; 3]>, true);
    for row in 0..ch {
        let from = ((crop.y as usize + row) * width as usize + crop.x as usize) * 4;
        let src = &bgra[from..from + cw * 4];
        let dst = &mut out[row * cw * 4..(row + 1) * cw * 4];
        for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
            if s[3] == 0 {
                d.copy_from_slice(&EMPTY);
                continue;
            }
            shown += 1;
            let colour = [s[0], s[1], s[2]];
            match first {
                None => first = Some(colour),
                Some(c) if c != colour => uniform = false,
                Some(_) => {}
            }
            d.copy_from_slice(&[s[0], s[1], s[2], 255]);
        }
    }
    let coverage = shown as f32 / (cw * ch) as f32;
    let (tw, th) = fit(crop.width, crop.height, max_edge);
    let bgra = if (tw, th) == (crop.width, crop.height) {
        out
    } else {
        shrink(&out, crop.width, crop.height, tw, th)
    };
    Ok(Pixels {
        width: tw,
        height: th,
        bgra,
        crop,
        coverage,
        uniform: uniform || shown == 0,
    })
}

/// [`prepare`], then the best JPEG that fits the budget (the smallest attempt when none does).
pub fn encode_jpeg(
    width: u32,
    height: u32,
    bgra: &[u8],
    req: &ImageRequest,
) -> Result<EncodedImage> {
    let px = prepare(width, height, bgra, req.crop, req.max_edge)?;
    let (mut w, mut h, mut pixels) = (px.width, px.height, px.bgra);
    loop {
        let mut last = None;
        for quality in QUALITIES {
            let jpeg = jpeg(&pixels, w, h, quality)?;
            let fits = jpeg.len() <= req.max_bytes;
            last = Some((jpeg, quality));
            if fits {
                break;
            }
        }
        let (jpeg, quality) = last.expect("at least one quality is tried");
        let (nw, nh) = fit(w, h, (w.max(h) as f64 * 0.75).floor() as u32);
        if jpeg.len() <= req.max_bytes || nw.max(nh) < MIN_EDGE || (nw, nh) == (w, h) {
            return Ok(EncodedImage {
                width: w,
                height: h,
                jpeg,
                quality,
                crop: px.crop,
                coverage: px.coverage,
                uniform: px.uniform,
            });
        }
        pixels = shrink(&pixels, w, h, nw, nh);
        (w, h) = (nw, nh);
    }
}

fn jpeg(bgra: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let (w, h) = (
        u16::try_from(width).map_err(|_| Error::Capture("image too large for JPEG".into()))?,
        u16::try_from(height).map_err(|_| Error::Capture("image too large for JPEG".into()))?,
    );
    let mut out = Vec::with_capacity(bgra.len() / 10);
    Encoder::new(&mut out, quality)
        .encode(bgra, w, h, ColorType::Bgra)
        .map_err(|e| Error::Capture(format!("jpeg: {e}")))?;
    Ok(out)
}

/// The intersection of `r` with `bounds`.
fn clip(r: Rect, bounds: Rect) -> Option<Rect> {
    let x0 = r.x.max(bounds.x);
    let y0 = r.y.max(bounds.y);
    let x1 = (r.x as u64 + r.width as u64).min(bounds.x as u64 + bounds.width as u64);
    let y1 = (r.y as u64 + r.height as u64).min(bounds.y as u64 + bounds.height as u64);
    (x1 > x0 as u64 && y1 > y0 as u64).then(|| Rect {
        x: x0,
        y: y0,
        width: (x1 - x0 as u64) as u32,
        height: (y1 - y0 as u64) as u32,
    })
}

/// The size that fits `max_edge`, keeping the aspect ratio; never larger than the source.
fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_edge {
        return (width, height);
    }
    let scale = max_edge as f64 / longest as f64;
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

/// Area-average downscale: each target pixel is the mean of the source pixels it covers, so
/// thin text strokes fade instead of vanishing the way nearest-neighbour sampling drops them.
fn shrink(src: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u8> {
    let spans = |s: u32, t: u32| -> Vec<(usize, usize)> {
        (0..t)
            .map(|i| {
                let a = (i as u64 * s as u64 / t as u64) as usize;
                let b = (((i as u64 + 1) * s as u64).div_ceil(t as u64) as usize).max(a + 1);
                (a, b.min(s as usize))
            })
            .collect()
    };
    let (xs, ys) = (spans(sw, tw), spans(sh, th));
    let mut out = vec![0u8; tw as usize * th as usize * 4];
    let stride = sw as usize * 4;
    for (ty, &(y0, y1)) in ys.iter().enumerate() {
        for (tx, &(x0, x1)) in xs.iter().enumerate() {
            let mut sum = [0u32; 4];
            for y in y0..y1 {
                let row = &src[y * stride + x0 * 4..y * stride + x1 * 4];
                for px in row.chunks_exact(4) {
                    sum[0] += px[0] as u32;
                    sum[1] += px[1] as u32;
                    sum[2] += px[2] as u32;
                    sum[3] += px[3] as u32;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let at = (ty * tw as usize + tx) * 4;
            for c in 0..4 {
                out[at + c] = ((sum[c] + n / 2) / n) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        px.repeat((w * h) as usize)
    }

    #[test]
    fn empty_pixels_turn_grey_and_count_against_coverage() {
        let mut bgra = frame(4, 2, [10, 20, 30, 255]);
        bgra[..16].fill(0); // first row empty
        let px = prepare(4, 2, &bgra, None, 100).unwrap();
        assert_eq!(px.coverage, 0.5);
        assert_eq!(&px.bgra[..4], &EMPTY);
        assert_eq!(&px.bgra[16..20], &[10, 20, 30, 255]);
        assert!(px.uniform);
    }

    #[test]
    fn crop_is_clipped_to_the_frame() {
        let bgra = frame(10, 10, [1, 2, 3, 255]);
        let px = prepare(
            10,
            10,
            &bgra,
            Some(Rect {
                x: 6,
                y: 8,
                width: 10,
                height: 10,
            }),
            100,
        )
        .unwrap();
        assert_eq!(
            (px.crop.x, px.crop.y, px.crop.width, px.crop.height),
            (6, 8, 4, 2)
        );
        assert_eq!((px.width, px.height), (4, 2));
        let outside = Rect {
            x: 20,
            y: 0,
            width: 5,
            height: 5,
        };
        assert!(prepare(10, 10, &bgra, Some(outside), 100).is_err());
    }

    #[test]
    fn scales_down_to_the_longest_edge_by_averaging() {
        // Alternating black and white columns average to mid grey.
        let mut bgra = Vec::new();
        for _ in 0..4 {
            for x in 0..8 {
                let v = if x % 2 == 0 { 0 } else { 254 };
                bgra.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let px = prepare(8, 4, &bgra, None, 4).unwrap();
        assert_eq!((px.width, px.height), (4, 2));
        assert!(px.bgra.chunks_exact(4).all(|p| p[0] == 127 && p[3] == 255));
        assert!(!px.uniform);
    }

    #[test]
    fn jpeg_fits_the_budget_by_quality_then_size() {
        // Noise compresses badly, so the budget forces the encoder down.
        let (w, h) = (640u32, 400u32);
        let mut seed = 7u32;
        let bgra: Vec<u8> = (0..w * h * 4)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if i % 4 == 3 {
                    255
                } else {
                    (seed >> 16) as u8
                }
            })
            .collect();
        let roomy = encode_jpeg(
            w,
            h,
            &bgra,
            &ImageRequest {
                crop: None,
                max_edge: 4096,
                max_bytes: 10 << 20,
            },
        )
        .unwrap();
        assert_eq!((roomy.width, roomy.height, roomy.quality), (w, h, 80));
        assert_eq!(&roomy.jpeg[..2], &[0xFF, 0xD8]);
        let tight = encode_jpeg(
            w,
            h,
            &bgra,
            &ImageRequest {
                crop: None,
                max_edge: 4096,
                max_bytes: 40_000,
            },
        )
        .unwrap();
        assert!(tight.jpeg.len() <= 40_000 || tight.width.max(tight.height) < MIN_EDGE * 4 / 3);
        assert!(tight.width < w);
    }

    #[test]
    fn rejects_a_frame_that_does_not_match_its_size() {
        assert!(prepare(4, 4, &[0; 10], None, 10).is_err());
    }
}
