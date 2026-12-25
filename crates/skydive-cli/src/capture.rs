//! Running captures of the program, by number. The Node module has an object for each one; here
//! `startCapture` gives the number that the other calls name.
//!
//! With frames asked for, each one is a line of its own, without an `id`:
//! `{"event":"frame","session":1,"kind":"delta","width":..,"height":..,"regions":[..]}`, the pixels
//! of a region as Base64 of compact BGRA.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};

use skydive_core::capture::{
    tuning, FrameEvent, LatestFrame, Placement, RectF, ShotOptions, ShotRequest, SnapshotWait,
};
#[cfg(target_os = "macos")]
use skydive_core::capture::{CaptureOptions as StartOptions, CaptureSession as Session};
#[cfg(any(windows, target_os = "linux"))]
use skydive_core::capture::{
    WindowCaptureOptions as StartOptions, WindowCaptureSession as Session,
};

use crate::output::{Line, Output};
use crate::{read, text, Answer, Reply};

/// Frames of one capture that may wait to be written. Beyond this a frame is dropped and the next
/// one is a key frame, so a slow host never builds up memory or applies stale deltas.
const MAX_QUEUED_FRAMES: usize = 4;

/// Options of `startCapture`, those of the Node module's `start`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[cfg(target_os = "macos")]
    display_id: Option<u32>,
    #[cfg(target_os = "macos")]
    pids: Vec<i32>,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    exclude_windows: Option<Vec<u32>>,
    #[cfg(not(target_os = "macos"))]
    window: i64,
    fps: Option<u32>,
    tile: Option<u32>,
    threshold: Option<u32>,
    full_ratio: Option<f64>,
}

impl Options {
    fn checked(self) -> Result<StartOptions, String> {
        let (fps, diff) =
            tuning(self.fps, self.tile, self.threshold, self.full_ratio).map_err(text)?;
        Ok(StartOptions {
            #[cfg(target_os = "macos")]
            display_id: self.display_id,
            #[cfg(target_os = "macos")]
            pids: self.pids,
            #[cfg(target_os = "macos")]
            exclude_windows: self.exclude_windows.unwrap_or_default(),
            #[cfg(not(target_os = "macos"))]
            window: self.window.try_into().map_err(|_| "window not found")?,
            fps,
            diff,
        })
    }
}

#[derive(Deserialize)]
struct Region {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// Options of `snapshotImage`.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ImageOptions {
    timeout_ms: Option<u32>,
    region: Option<Region>,
    max_edge: Option<u32>,
    max_bytes: Option<u32>,
    format: Option<String>,
}

struct Running {
    session: Session,
    /// Set by `stop`: frames that still wait to be written are dropped then.
    stopped: Arc<AtomicBool>,
}

/// The captures of this process.
#[derive(Default)]
pub struct Captures {
    running: HashMap<u32, Running>,
    started: u32,
}

impl Captures {
    pub fn start(&mut self, options: Value, frames: bool, out: &Output) -> Answer {
        let options = read::<Options>(options)?.checked()?;
        let id = self.started + 1;
        let stopped = Arc::new(AtomicBool::new(false));
        let sink = {
            let (out, stopped) = (out.clone(), Arc::clone(&stopped));
            let queued = Arc::new(AtomicUsize::new(0));
            move |event| {
                if !frames {
                    return true;
                }
                if queued.fetch_add(1, Ordering::AcqRel) >= MAX_QUEUED_FRAMES {
                    queued.fetch_sub(1, Ordering::AcqRel);
                    return false;
                }
                out.send(Line::Frame {
                    session: id,
                    event,
                    stopped: Arc::clone(&stopped),
                    queued: Arc::clone(&queued),
                });
                true
            }
        };
        let session = Session::start(&options, sink).map_err(text)?;
        self.started = id;
        self.running.insert(id, Running { session, stopped });
        self.info(id)
    }

    /// The capture `id`; `None` once it was stopped.
    fn find(&self, id: u32) -> Result<Option<&Running>, String> {
        if id == 0 || id > self.started {
            return Err(format!("unknown capture session: {id}"));
        }
        Ok(self.running.get(&id))
    }

    /// What the Node module's session tells through its properties.
    pub fn info(&self, id: u32) -> Answer {
        let running = self.find(id)?;
        #[allow(unused_mut)]
        let mut out = json!({ "session": id, "running": running.is_some() });
        #[cfg(target_os = "macos")]
        if let Some(Running { session, .. }) = running {
            out["displayId"] = json!(session.display_id());
            out["displayBounds"] = rect(session.display_bounds());
            out["missingPids"] = json!(session.missing_pids());
        }
        Ok(out)
    }

    #[cfg(target_os = "macos")]
    pub fn update(&self, id: u32, pids: &[i32], exclude_windows: &[u32]) -> Answer {
        let running = self.find(id)?.ok_or("capture stopped")?;
        let missing = running.session.update(pids, exclude_windows);
        Ok(json!(missing.map_err(text)?))
    }

    #[cfg(not(target_os = "macos"))]
    pub fn update(&self, _: u32, _: &[i32], _: &[u32]) -> Answer {
        Err("updateCapture is macOS only".into())
    }

    fn latest(&self, id: u32) -> Result<Option<Arc<LatestFrame>>, String> {
        Ok(self.find(id)?.map(|running| running.session.latest()))
    }

    pub fn snapshot(&self, id: u32, timeout_ms: Option<u32>) -> Result<Reply, String> {
        let wait = SnapshotWait::new(self.latest(id)?, timeout_ms);
        Ok(Reply::later(move || {
            let shot = wait.run().map_err(text)?;
            Ok(json!({
                "width": shot.width,
                "height": shot.height,
                "data": base64(&shot.bgra),
            }))
        }))
    }

    pub fn snapshot_image(&self, id: u32, options: Value) -> Result<Reply, String> {
        let options = read::<Option<ImageOptions>>(options)?.unwrap_or_default();
        let options = ShotOptions {
            timeout_ms: options.timeout_ms,
            region: options.region.map(|r| RectF {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            }),
            max_edge: options.max_edge,
            max_bytes: options.max_bytes,
            format: options.format,
        };
        #[cfg(target_os = "macos")]
        let placement = match self.find(id)? {
            Some(running) => Placement::Display(running.session.display_bounds()),
            None => Placement::Window,
        };
        #[cfg(not(target_os = "macos"))]
        let placement = Placement::Window;
        let request = ShotRequest::new(self.latest(id)?, placement, options).map_err(text)?;
        Ok(Reply::later(move || {
            let shot = request.run().map_err(text)?;
            Ok(json!({
                "width": shot.width,
                "height": shot.height,
                "mimeType": shot.mime_type,
                "data": base64(&shot.data),
                "quality": shot.quality,
                "region": rect(shot.region),
                "coverage": f64::from(shot.coverage),
                "uniform": shot.uniform,
            }))
        }))
    }

    /// No frame of this capture is written after the answer. A second call does nothing.
    pub fn stop(&mut self, id: u32) -> Answer {
        self.find(id)?;
        if let Some(Running { session, stopped }) = self.running.remove(&id) {
            stopped.store(true, Ordering::Release);
            session.stop().map_err(text)?;
        }
        Ok(Value::Null)
    }

    pub fn stop_all(&mut self) {
        for (_, Running { session, stopped }) in self.running.drain() {
            stopped.store(true, Ordering::Release);
            let _ = session.stop();
        }
    }
}

/// The line for one frame.
pub fn frame_json(session: u32, event: &FrameEvent) -> Value {
    let region = |x: u32, y: u32, width: u32, height: u32, pixels: &[u8]| json!({ "x": x, "y": y, "width": width, "height": height, "data": base64(pixels) });
    let (kind, width, height, regions) = match event {
        FrameEvent::Key {
            width,
            height,
            bgra,
        } => (
            "key",
            *width,
            *height,
            vec![region(0, 0, *width, *height, bgra)],
        ),
        FrameEvent::Delta {
            width,
            height,
            regions,
        } => (
            "delta",
            *width,
            *height,
            regions
                .iter()
                .map(|(r, pixels)| region(r.x, r.y, r.width, r.height, pixels))
                .collect(),
        ),
        FrameEvent::Paused => ("paused", 0, 0, Vec::new()),
    };
    json!({
        "event": "frame",
        "session": session,
        "kind": kind,
        "width": width,
        "height": height,
        "regions": regions,
    })
}

pub fn rect(r: RectF) -> Value {
    json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height })
}

/// Standard Base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = at(0) << 16 | at(1) << 8 | at(2);
        for i in 0..4 {
            let sign = SIGNS[(bits >> (18 - 6 * i) & 63) as usize];
            out.push(if i <= chunk.len() { sign.into() } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use skydive_core::capture::Rect;

    #[test]
    fn base64_as_everyone_writes_it() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn a_frame_carries_its_regions() {
        let at = Rect {
            x: 3,
            y: 4,
            width: 1,
            height: 1,
        };
        let delta = FrameEvent::Delta {
            width: 10,
            height: 20,
            regions: vec![(at, vec![1, 2, 3, 255])],
        };
        assert_eq!(
            frame_json(7, &delta),
            json!({
                "event": "frame", "session": 7, "kind": "delta", "width": 10, "height": 20,
                "regions": [{ "x": 3, "y": 4, "width": 1, "height": 1, "data": "AQID/w==" }],
            })
        );
        assert_eq!(frame_json(7, &FrameEvent::Paused)["kind"], "paused");
    }
}
