//! What a host asks of a running capture: its settings, checked, and one image of the newest
//! frame, cropped, scaled and encoded. The Node module and the `skydive` program share this, so
//! both take the same options and give the same answers.

use std::sync::Arc;
use std::time::Duration;

use super::{encode_jpeg, prepare, DiffConfig, ImageRequest, LatestFrame, Rect, RectF, Snapshot};
use crate::Error;

/// Default and upper bound of a snapshot's wait, in milliseconds.
const SNAPSHOT_DEFAULT_MS: u32 = 1000;
const SNAPSHOT_MAX_MS: u32 = 10_000;
/// Defaults of an image: the longest edge vision models take in, and a typical per-image budget.
const IMAGE_MAX_EDGE: u32 = 1568;
const IMAGE_MAX_BYTES: u32 = 800 * 1024;

/// Why a capture request was not served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureFault {
    /// The request itself is wrong.
    #[error("{0}")]
    Invalid(&'static str),
    /// `"timeout"`, `"paused"` or `"stopped"` from a snapshot, or what the capture reported.
    #[error("{0}")]
    Failed(String),
}

impl From<Error> for CaptureFault {
    fn from(error: Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// Frame rate and diff settings with their defaults, checked.
pub fn tuning(
    fps: Option<u32>,
    tile: Option<u32>,
    threshold: Option<u32>,
    full_ratio: Option<f64>,
) -> Result<(u32, DiffConfig), CaptureFault> {
    let defaults = DiffConfig::default();
    let threshold = u8::try_from(threshold.unwrap_or(u32::from(defaults.threshold)))
        .map_err(|_| CaptureFault::Invalid("threshold must be at most 255"))?;
    let fps = fps.unwrap_or(10);
    if fps == 0 || fps > 60 {
        return Err(CaptureFault::Invalid("fps must be between 1 and 60"));
    }
    Ok((
        fps,
        DiffConfig {
            tile: tile.unwrap_or(defaults.tile),
            threshold,
            full_ratio: full_ratio.map_or(defaults.full_ratio, |r| r as f32),
        },
    ))
}

/// The wait for the first delivery after the moment it was made.
pub struct SnapshotWait {
    latest: Arc<LatestFrame>,
    after: u64,
    timeout: Duration,
}

impl SnapshotWait {
    /// `latest` is `None` once the capture has stopped: the wait then fails with `"stopped"`, like
    /// one that was running when the capture stopped.
    pub fn new(latest: Option<Arc<LatestFrame>>, timeout_ms: Option<u32>) -> Self {
        let latest = latest.unwrap_or_else(|| {
            let closed = Arc::new(LatestFrame::new());
            closed.close();
            closed
        });
        let after = latest.seq();
        let ms = timeout_ms
            .unwrap_or(SNAPSHOT_DEFAULT_MS)
            .clamp(1, SNAPSHOT_MAX_MS);
        Self {
            latest,
            after,
            timeout: Duration::from_millis(u64::from(ms)),
        }
    }

    /// Blocks until the delivery or the timeout.
    pub fn run(&self) -> Result<Snapshot, CaptureFault> {
        self.latest
            .wait_newer(self.after, self.timeout)
            .map_err(|error| match error {
                // "timeout" / "paused" / "stopped": the host decides what each one means.
                Error::Capture(reason) => CaptureFault::Failed(reason),
                other => other.into(),
            })
    }
}

/// Where the frame sits in the units a request counts in.
#[derive(Debug, Clone, Copy)]
pub enum Placement {
    /// The frame is the window itself, in its own pixels (Windows and Linux).
    Window,
    /// A display with this frame in global points; the scale comes from the frame's width.
    Display(RectF),
}

/// Maps a request region to frame pixels and the frame crop back to the request's units.
#[derive(Clone, Copy)]
struct Geometry {
    /// Request units of the frame's top-left corner.
    origin: (f64, f64),
    /// Frame pixels per request unit.
    scale: f64,
}

impl Placement {
    fn geometry(self, frame_width: u32) -> Geometry {
        match self {
            Placement::Window => Geometry {
                origin: (0.0, 0.0),
                scale: 1.0,
            },
            Placement::Display(b) => Geometry {
                origin: (b.x, b.y),
                scale: if b.width > 0.0 {
                    f64::from(frame_width) / b.width
                } else {
                    1.0
                },
            },
        }
    }
}

impl Geometry {
    fn to_pixels(self, r: RectF) -> Option<Rect> {
        let x0 = ((r.x - self.origin.0) * self.scale).floor().max(0.0);
        let y0 = ((r.y - self.origin.1) * self.scale).floor().max(0.0);
        let x1 = ((r.x + r.width - self.origin.0) * self.scale).ceil();
        let y1 = ((r.y + r.height - self.origin.1) * self.scale).ceil();
        (x1 > x0 && y1 > y0 && x1.is_finite() && y1.is_finite()).then(|| Rect {
            x: x0 as u32,
            y: y0 as u32,
            width: (x1 - x0).min(f64::from(u32::MAX)) as u32,
            height: (y1 - y0).min(f64::from(u32::MAX)) as u32,
        })
    }

    fn to_units(self, r: Rect) -> RectF {
        RectF {
            x: self.origin.0 + f64::from(r.x) / self.scale,
            y: self.origin.1 + f64::from(r.y) / self.scale,
            width: f64::from(r.width) / self.scale,
            height: f64::from(r.height) / self.scale,
        }
    }
}

/// What the host wants to see; every field has a default.
#[derive(Debug, Clone, Default)]
pub struct ShotOptions {
    /// Wait for a delivery after this request (default 1000 ms, at most 10 000).
    pub timeout_ms: Option<u32>,
    /// The part to return, in the units of the [`Placement`]. Absent: the whole capture.
    pub region: Option<RectF>,
    /// Longest edge of the result in pixels (default 1568); the image is only scaled down.
    pub max_edge: Option<u32>,
    /// JPEG byte budget (default 800 KiB): quality, then size, give way until it fits.
    pub max_bytes: Option<u32>,
    /// `"jpeg"` (default) or `"bgra"` (cropped and scaled pixels, no budget).
    pub format: Option<String>,
}

/// The image a [`ShotRequest`] made.
#[derive(Debug, Clone)]
pub struct Shot {
    pub width: u32,
    pub height: u32,
    /// `"image/jpeg"`, or `"image/x-bgra"` for compact BGRA pixels.
    pub mime_type: &'static str,
    pub data: Vec<u8>,
    /// JPEG quality used; 0 for BGRA.
    pub quality: u8,
    /// The area the image shows, in the units of the request.
    pub region: RectF,
    /// Share of that area where a granted window showed something (0..1).
    pub coverage: f32,
    /// Every shown pixel had one colour: a blank surface.
    pub uniform: bool,
}

/// A checked request; [`ShotRequest::run`] blocks and belongs on a worker thread.
pub struct ShotRequest {
    wait: SnapshotWait,
    placement: Placement,
    region: Option<RectF>,
    max_edge: u32,
    max_bytes: u32,
    bgra: bool,
}

impl ShotRequest {
    pub fn new(
        latest: Option<Arc<LatestFrame>>,
        placement: Placement,
        options: ShotOptions,
    ) -> Result<Self, CaptureFault> {
        let bgra = match options.format.as_deref() {
            None | Some("jpeg") => false,
            Some("bgra") => true,
            Some(_) => return Err(CaptureFault::Invalid("format must be jpeg or bgra")),
        };
        let max_edge = options.max_edge.unwrap_or(IMAGE_MAX_EDGE);
        if max_edge == 0 {
            return Err(CaptureFault::Invalid("maxEdge must be above 0"));
        }
        if let Some(r) = options.region {
            if !(r.x.is_finite() && r.y.is_finite() && r.width > 0.0 && r.height > 0.0) {
                return Err(CaptureFault::Invalid("region must have a positive size"));
            }
        }
        Ok(Self {
            wait: SnapshotWait::new(latest, options.timeout_ms),
            placement,
            region: options.region,
            max_edge,
            max_bytes: options.max_bytes.unwrap_or(IMAGE_MAX_BYTES).max(1),
            bgra,
        })
    }

    /// Waits for the first delivery after the request, then crops, scales and encodes it.
    pub fn run(&self) -> Result<Shot, CaptureFault> {
        let shot = self.wait.run()?;
        let geometry = self.placement.geometry(shot.width);
        let crop = self
            .region
            .map(|r| {
                geometry
                    .to_pixels(r)
                    .ok_or(CaptureFault::Invalid("region outside the capture"))
            })
            .transpose()?;
        if self.bgra {
            let px = prepare(shot.width, shot.height, &shot.bgra, crop, self.max_edge)?;
            return Ok(Shot {
                width: px.width,
                height: px.height,
                mime_type: "image/x-bgra",
                data: px.bgra,
                quality: 0,
                region: geometry.to_units(px.crop),
                coverage: px.coverage,
                uniform: px.uniform,
            });
        }
        let out = encode_jpeg(
            shot.width,
            shot.height,
            &shot.bgra,
            &ImageRequest {
                crop,
                max_edge: self.max_edge,
                max_bytes: self.max_bytes as usize,
            },
        )?;
        Ok(Shot {
            width: out.width,
            height: out.height,
            mime_type: "image/jpeg",
            data: out.jpeg,
            quality: out.quality,
            region: geometry.to_units(out.crop),
            coverage: out.coverage,
            uniform: out.uniform,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> RectF {
        RectF {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_region_is_counted_from_the_display_and_back() {
        let on_the_right = Placement::Display(rect(1000.0, 0.0, 500.0, 300.0)).geometry(1000);
        let pixels = on_the_right.to_pixels(rect(1010.0, 5.0, 20.0, 10.0));
        let wanted = Rect {
            x: 20,
            y: 10,
            width: 40,
            height: 20,
        };
        assert_eq!(pixels, Some(wanted));
        assert_eq!(on_the_right.to_units(wanted), rect(1010.0, 5.0, 20.0, 10.0));
        assert_eq!(on_the_right.to_pixels(rect(0.0, 0.0, 10.0, 10.0)), None);
    }

    #[test]
    fn wrong_options_are_refused_before_any_wait() {
        let ask = |options| {
            ShotRequest::new(None, Placement::Window, options)
                .err()
                .map(|e| e.to_string())
        };
        let options = ShotOptions::default;
        let png = ShotOptions {
            format: Some("png".into()),
            ..options()
        };
        assert_eq!(ask(png).as_deref(), Some("format must be jpeg or bgra"));
        let edge = ShotOptions {
            max_edge: Some(0),
            ..options()
        };
        assert_eq!(ask(edge).as_deref(), Some("maxEdge must be above 0"));
        let region = ShotOptions {
            region: Some(rect(0.0, 0.0, 0.0, 1.0)),
            ..options()
        };
        assert_eq!(
            ask(region).as_deref(),
            Some("region must have a positive size")
        );
        assert!(tuning(Some(61), None, None, None).is_err());
        assert!(tuning(None, None, Some(256), None).is_err());
        assert_eq!(tuning(None, None, None, None).map(|(fps, _)| fps), Ok(10));
    }

    #[test]
    fn a_stopped_capture_says_so() {
        let stopped = CaptureFault::Failed("stopped".into());
        assert_eq!(SnapshotWait::new(None, None).run(), Err(stopped));
    }
}
