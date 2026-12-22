//! JS interface of the realtime capture: key frames and changed
//! regions delivered to an optional JS callback, and snapshots of the newest image that are
//! guaranteed newer than the request.
//!
//! - macOS: `CaptureSession` captures a display filtered to the granted apps.
//! - Windows and Linux (X11): `WindowCapture` captures one granted window; neither can cut
//!   other windows out of a display capture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use napi::bindgen_prelude::{AsyncTask, Buffer, Function, Unknown};
use napi::threadsafe_function::{ThreadsafeCallContext, ThreadsafeFunctionCallMode};
use napi::{Env, Error, Status, Task};
use napi_derive::napi;

use skydive_core::capture::{
    encode_jpeg, prepare, DiffConfig, FrameEvent, ImageRequest, LatestFrame, Rect, Snapshot,
};
#[cfg(target_os = "macos")]
use skydive_core::capture::{CaptureOptions, CaptureSession, RectF};
#[cfg(any(windows, target_os = "linux"))]
use skydive_core::capture::{WindowCaptureOptions, WindowCaptureSession};

/// Frames that may wait for the JS thread. Beyond this a frame is dropped and the next one
/// becomes a key frame, so a slow consumer never builds up memory or applies stale deltas.
const MAX_QUEUED_FRAMES: usize = 4;
/// Default and upper bound of `snapshot(timeoutMs)`.
const SNAPSHOT_DEFAULT_MS: u32 = 1000;
const SNAPSHOT_MAX_MS: u32 = 10_000;
/// `snapshotImage` defaults: the longest edge vision models take in, and a typical per-image budget.
const IMAGE_MAX_EDGE: u32 = 1568;
const IMAGE_MAX_BYTES: u32 = 800 * 1024;

/// Whether capture may run: Screen Recording on macOS, `Windows.Graphics.Capture` support on
/// Windows, Composite + DAMAGE on the X display on Linux. Never prompts.
#[napi]
pub fn screen_capture_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        skydive_core::capture::screen_capture_permission()
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        skydive_core::capture::capture_supported()
    }
}

/// Shows the system prompt where the OS still prompts (macOS). Call only from an explicit
/// user action.
#[napi]
pub fn request_screen_capture() -> bool {
    #[cfg(target_os = "macos")]
    {
        skydive_core::capture::request_screen_capture()
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        skydive_core::capture::capture_supported()
    }
}

#[cfg(target_os = "macos")]
#[napi(object)]
pub struct CaptureStartOptions {
    /// Display to capture; when absent, the display showing the most of the granted apps'
    /// windows (see `displayId`).
    pub display_id: Option<u32>,
    /// Processes whose windows are captured (the user's grant). Nothing else appears.
    pub pids: Vec<i32>,
    /// Windows cut out even when their app is granted (Pi Bot's own overlays).
    pub exclude_windows: Option<Vec<u32>>,
    /// Upper bound on frames per second (default 10, at most 60).
    pub fps: Option<u32>,
    /// Diff tile edge in pixels (default 32).
    pub tile: Option<u32>,
    /// Per-channel difference that counts as a change (default 8, at most 255).
    pub threshold: Option<u32>,
    /// Share of the frame above which a change is sent as a key frame (default 0.5).
    pub full_ratio: Option<f64>,
}

#[napi(object)]
pub struct CaptureRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Compact BGRA pixels of this region (`width * height * 4` bytes).
    pub data: Buffer,
}

#[napi(object)]
pub struct CaptureFrame {
    /// "key" (one region covering the frame), "delta" (changed regions) or "paused"
    /// (blank / suspended / stopped; no regions, the next frame is a key frame).
    pub kind: String,
    pub width: u32,
    pub height: u32,
    pub regions: Vec<CaptureRegion>,
}

fn to_js(event: FrameEvent) -> CaptureFrame {
    match event {
        FrameEvent::Key {
            width,
            height,
            bgra,
        } => CaptureFrame {
            kind: "key".into(),
            width,
            height,
            regions: vec![CaptureRegion {
                x: 0,
                y: 0,
                width,
                height,
                data: bgra.into(),
            }],
        },
        FrameEvent::Delta {
            width,
            height,
            regions,
        } => CaptureFrame {
            kind: "delta".into(),
            width,
            height,
            regions: regions
                .into_iter()
                .map(|(r, px)| CaptureRegion {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: r.height,
                    data: px.into(),
                })
                .collect(),
        },
        FrameEvent::Paused => CaptureFrame {
            kind: "paused".into(),
            width: 0,
            height: 0,
            regions: vec![],
        },
    }
}

#[napi(object)]
pub struct CaptureImage {
    pub width: u32,
    pub height: u32,
    /// Compact BGRA pixels (`width * height * 4` bytes).
    pub data: Buffer,
}

/// Waits off the JS thread for the first delivery after the request.
pub struct SnapshotTask {
    latest: Arc<LatestFrame>,
    after: u64,
    timeout: std::time::Duration,
}

impl Task for SnapshotTask {
    type Output = Snapshot;
    type JsValue = CaptureImage;

    fn compute(&mut self) -> napi::Result<Snapshot> {
        self.latest
            .wait_newer(self.after, self.timeout)
            .map_err(|e| match e {
                // "timeout" / "paused" / "stopped": the host decides what each one means.
                skydive_core::Error::Capture(reason) => Error::new(Status::GenericFailure, reason),
                other => core_error(other),
            })
    }

    fn resolve(&mut self, _env: Env, out: Snapshot) -> napi::Result<CaptureImage> {
        Ok(CaptureImage {
            width: out.width,
            height: out.height,
            data: out.bgra.into(),
        })
    }
}

#[napi(object)]
#[derive(Clone, Copy)]
pub struct ImageRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[napi(object)]
pub struct SnapshotImageOptions {
    /// Wait for a delivery after this call (default 1000 ms, at most 10 000).
    pub timeout_ms: Option<u32>,
    /// The part to return: global logical points for `CaptureSession`, window pixels for
    /// `WindowCapture`. Absent: the whole capture. Clipped to the capture.
    pub region: Option<ImageRegion>,
    /// Longest edge of the result in pixels (default 1568); the image is only scaled down.
    pub max_edge: Option<u32>,
    /// JPEG byte budget (default 800 KiB): quality, then size, give way until it fits.
    pub max_bytes: Option<u32>,
    /// "jpeg" (default) or "bgra" (cropped and scaled pixels, no budget).
    pub format: Option<String>,
}

#[napi(object)]
pub struct SnapshotImage {
    pub width: u32,
    pub height: u32,
    /// "image/jpeg", or "image/x-bgra" for compact BGRA pixels.
    pub mime_type: String,
    pub data: Buffer,
    /// JPEG quality used; 0 for BGRA.
    pub quality: u32,
    /// The area the image shows, in the units of the request's `region`.
    pub region: ImageRegion,
    /// Share of that area where a granted window showed something (0..1). Low coverage means
    /// the window is not on this display or Space, or is minimised.
    pub coverage: f64,
    /// Every shown pixel had one colour: a blank surface.
    pub uniform: bool,
}

/// Maps a request region to frame pixels and the frame crop back to the request's units.
#[derive(Clone, Copy)]
struct Geometry {
    /// Request units of the frame's top-left corner.
    origin: (f64, f64),
    /// Frame pixels per request unit.
    scale: f64,
}

impl Geometry {
    fn to_pixels(self, r: ImageRegion) -> Option<Rect> {
        let x0 = ((r.x - self.origin.0) * self.scale).floor().max(0.0);
        let y0 = ((r.y - self.origin.1) * self.scale).floor().max(0.0);
        let x1 = ((r.x + r.width - self.origin.0) * self.scale).ceil();
        let y1 = ((r.y + r.height - self.origin.1) * self.scale).ceil();
        (x1 > x0 && y1 > y0 && x1.is_finite() && y1.is_finite()).then(|| Rect {
            x: x0 as u32,
            y: y0 as u32,
            width: (x1 - x0).min(u32::MAX as f64) as u32,
            height: (y1 - y0).min(u32::MAX as f64) as u32,
        })
    }

    fn to_units(self, r: Rect) -> ImageRegion {
        ImageRegion {
            x: self.origin.0 + r.x as f64 / self.scale,
            y: self.origin.1 + r.y as f64 / self.scale,
            width: r.width as f64 / self.scale,
            height: r.height as f64 / self.scale,
        }
    }
}

/// Where the session's frame sits in request units, once its pixel width is known.
#[derive(Clone, Copy)]
enum Placement {
    /// Window pixels: the frame is the window (Windows and Linux).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Window,
    /// A display in global points; the scale comes from the frame's width.
    #[cfg(target_os = "macos")]
    Display(RectF),
}

impl Placement {
    fn geometry(self, frame_width: u32) -> Geometry {
        match self {
            Placement::Window => {
                // The frame is the window itself: one pixel per pixel.
                let _ = frame_width;
                Geometry {
                    origin: (0.0, 0.0),
                    scale: 1.0,
                }
            }
            #[cfg(target_os = "macos")]
            Placement::Display(b) => Geometry {
                origin: (b.x, b.y),
                scale: if b.width > 0.0 {
                    frame_width as f64 / b.width
                } else {
                    1.0
                },
            },
        }
    }
}

/// Waits off the JS thread for the first delivery after the request, then crops, scales and
/// encodes there too.
pub struct SnapshotImageTask {
    wait: SnapshotTask,
    placement: Placement,
    region: Option<ImageRegion>,
    max_edge: u32,
    max_bytes: u32,
    bgra: bool,
}

impl Task for SnapshotImageTask {
    type Output = SnapshotImage;
    type JsValue = SnapshotImage;

    fn compute(&mut self) -> napi::Result<SnapshotImage> {
        let shot = self.wait.compute()?;
        let geometry = self.placement.geometry(shot.width);
        let crop = match self.region {
            Some(r) => Some(geometry.to_pixels(r).ok_or_else(|| {
                Error::new(Status::InvalidArg, "region outside the capture".to_string())
            })?),
            None => None,
        };
        if self.bgra {
            let px = prepare(shot.width, shot.height, &shot.bgra, crop, self.max_edge)
                .map_err(core_error)?;
            return Ok(SnapshotImage {
                width: px.width,
                height: px.height,
                mime_type: "image/x-bgra".into(),
                data: px.bgra.into(),
                quality: 0,
                region: geometry.to_units(px.crop),
                coverage: px.coverage as f64,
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
        )
        .map_err(core_error)?;
        Ok(SnapshotImage {
            width: out.width,
            height: out.height,
            mime_type: "image/jpeg".into(),
            data: out.jpeg.into(),
            quality: out.quality as u32,
            region: geometry.to_units(out.crop),
            coverage: out.coverage as f64,
            uniform: out.uniform,
        })
    }

    fn resolve(&mut self, _env: Env, out: SnapshotImage) -> napi::Result<SnapshotImage> {
        Ok(out)
    }
}

fn snapshot_image_task(
    latest: Option<Arc<LatestFrame>>,
    placement: Placement,
    opts: Option<SnapshotImageOptions>,
) -> napi::Result<AsyncTask<SnapshotImageTask>> {
    let opts = opts.unwrap_or(SnapshotImageOptions {
        timeout_ms: None,
        region: None,
        max_edge: None,
        max_bytes: None,
        format: None,
    });
    let bgra = match opts.format.as_deref() {
        None | Some("jpeg") => false,
        Some("bgra") => true,
        Some(_) => {
            return Err(Error::new(
                Status::InvalidArg,
                "format must be jpeg or bgra",
            ))
        }
    };
    let max_edge = opts.max_edge.unwrap_or(IMAGE_MAX_EDGE);
    if max_edge == 0 {
        return Err(Error::new(Status::InvalidArg, "maxEdge must be above 0"));
    }
    if let Some(r) = opts.region {
        if !(r.x.is_finite() && r.y.is_finite() && r.width > 0.0 && r.height > 0.0) {
            return Err(Error::new(
                Status::InvalidArg,
                "region must have a positive size",
            ));
        }
    }
    let wait = snapshot_wait(latest, opts.timeout_ms);
    Ok(AsyncTask::new(SnapshotImageTask {
        wait,
        placement,
        region: opts.region,
        max_edge,
        max_bytes: opts.max_bytes.unwrap_or(IMAGE_MAX_BYTES).max(1),
        bgra,
    }))
}

/// Validated frame rate and diff settings shared by both session kinds.
fn tuning(
    fps: Option<u32>,
    tile: Option<u32>,
    threshold: Option<u32>,
    full_ratio: Option<f64>,
) -> napi::Result<(u32, DiffConfig)> {
    let invalid = |m: &str| Error::new(Status::InvalidArg, m.to_string());
    let defaults = DiffConfig::default();
    let threshold = threshold.unwrap_or(defaults.threshold as u32);
    if threshold > 255 {
        return Err(invalid("threshold must be at most 255"));
    }
    let fps = fps.unwrap_or(10);
    if fps == 0 || fps > 60 {
        return Err(invalid("fps must be between 1 and 60"));
    }
    Ok((
        fps,
        DiffConfig {
            tile: tile.unwrap_or(defaults.tile),
            threshold: threshold as u8,
            full_ratio: full_ratio.map(|r| r as f32).unwrap_or(defaults.full_ratio),
        },
    ))
}

#[cfg(target_os = "macos")]
fn options(opts: CaptureStartOptions) -> napi::Result<CaptureOptions> {
    let (fps, diff) = tuning(opts.fps, opts.tile, opts.threshold, opts.full_ratio)?;
    Ok(CaptureOptions {
        display_id: opts.display_id,
        pids: opts.pids,
        exclude_windows: opts.exclude_windows.unwrap_or_default(),
        fps,
        diff,
    })
}

/// Turns the optional JS callback into the core's event sink. With a callback, frames cross
/// to the JS thread through a bounded threadsafe function (a full queue refuses the frame, so
/// the next one is a key frame) and are dropped there once `gate` is set by `stop()`.
fn frame_sink(
    env: &Env,
    on_frame: Option<Function<'_, CaptureFrame, Unknown<'static>>>,
    gate: Arc<AtomicBool>,
) -> napi::Result<Box<dyn Fn(FrameEvent) -> bool + Send + Sync>> {
    let Some(on_frame) = on_frame else {
        return Ok(Box::new(|_| true));
    };
    let user = on_frame.create_ref()?;
    // The threadsafe function targets an internal no-op; the frame reaches the user's
    // callback from the JS-thread hook below, which can drop it once stop() has run.
    // (Calling the user's function directly would deliver frames already queued.)
    let sink = env.create_function_from_closure::<(), (), _>("skydiveCaptureSink", |_| Ok(()))?;
    let tsfn = sink
        .build_threadsafe_function::<FrameEvent>()
        .callee_handled::<false>()
        .max_queue_size::<MAX_QUEUED_FRAMES>()
        .build_callback(move |ctx: ThreadsafeCallContext<FrameEvent>| {
            if !gate.load(Ordering::Acquire) {
                user.borrow_back(&ctx.env)?.call(to_js(ctx.value))?;
            }
            Ok(())
        })?;
    Ok(Box::new(move |event| {
        tsfn.call(event, ThreadsafeFunctionCallMode::NonBlocking) == Status::Ok
    }))
}

/// `snapshot(timeoutMs)` for either session kind. After `stop()` (no session) the promise
/// rejects with "stopped" like a snapshot that was waiting when the session stopped, instead
/// of throwing synchronously.
fn snapshot_task(
    latest: Option<Arc<LatestFrame>>,
    timeout_ms: Option<u32>,
) -> AsyncTask<SnapshotTask> {
    AsyncTask::new(snapshot_wait(latest, timeout_ms))
}

/// The wait behind a snapshot, started now: "newer" means newer than this call.
fn snapshot_wait(latest: Option<Arc<LatestFrame>>, timeout_ms: Option<u32>) -> SnapshotTask {
    let latest = latest.unwrap_or_else(|| {
        let closed = Arc::new(LatestFrame::new());
        closed.close();
        closed
    });
    // The counter is read now, on the JS thread, so "newer" means newer than this call.
    let after = latest.seq();
    let ms = timeout_ms
        .unwrap_or(SNAPSHOT_DEFAULT_MS)
        .clamp(1, SNAPSHOT_MAX_MS);
    SnapshotTask {
        latest,
        after,
        timeout: std::time::Duration::from_millis(u64::from(ms)),
    }
}

fn core_error(e: skydive_core::Error) -> Error {
    Error::new(Status::GenericFailure, e.to_string())
}

/// A running capture. `stop()` ends it; until then the callback keeps the process alive.
#[cfg(target_os = "macos")]
#[napi(js_name = "CaptureSession")]
pub struct CaptureSessionJs {
    inner: Mutex<Option<CaptureSession>>,
    missing: Vec<i32>,
    display_id: u32,
    /// Set on the JS thread by `stop()`; frames still queued for the JS thread are dropped
    /// there, so no callback runs after `stop()` returns.
    stopped: Arc<AtomicBool>,
}

#[cfg(target_os = "macos")]
#[napi]
impl CaptureSessionJs {
    /// Starts capturing. With `onFrame`, calls it on the JS thread for every key frame, delta
    /// or pause (the first frame after start, or after a dropped frame, is a key frame) and
    /// keeps the process alive until `stop()`. Without it, only `snapshot()` is served.
    #[napi(factory)]
    pub fn start(
        env: Env,
        opts: CaptureStartOptions,
        on_frame: Option<Function<'_, CaptureFrame, Unknown<'static>>>,
    ) -> napi::Result<Self> {
        let opts = options(opts)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let sink = frame_sink(&env, on_frame, stopped.clone())?;
        let session = CaptureSession::start(&opts, sink).map_err(core_error)?;
        Ok(Self {
            missing: session.missing_pids().to_vec(),
            display_id: session.display_id(),
            inner: Mutex::new(Some(session)),
            stopped,
        })
    }

    /// Granted processes the system did not know yet at start (just launched); they are not
    /// captured until `update()` is called again once they have a window.
    #[napi(getter)]
    pub fn missing_pids(&self) -> Vec<i32> {
        self.missing.clone()
    }

    /// The display being captured (`CGDirectDisplayID`): the requested one, else the display
    /// showing the most of the granted apps' windows at start.
    #[napi(getter)]
    pub fn display_id(&self) -> u32 {
        self.display_id
    }

    /// Changes the granted processes and excluded windows without restarting; returns the
    /// processes that could not be included (see `missingPids`).
    #[napi]
    pub fn update(
        &self,
        pids: Vec<i32>,
        exclude_windows: Option<Vec<u32>>,
    ) -> napi::Result<Vec<i32>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let session = inner
            .as_ref()
            .ok_or_else(|| Error::new(Status::GenericFailure, "capture stopped"))?;
        session
            .update(&pids, &exclude_windows.unwrap_or_default())
            .map_err(core_error)
    }

    /// The newest image as of the first frame delivered after this call (an unchanged or idle
    /// frame counts). Rejects with "timeout", "paused" (nothing useful on screen) or "stopped".
    #[napi(ts_return_type = "Promise<CaptureImage>")]
    pub fn snapshot(&self, timeout_ms: Option<u32>) -> napi::Result<AsyncTask<SnapshotTask>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(snapshot_task(
            inner.as_ref().map(|s| s.latest()),
            timeout_ms,
        ))
    }

    /// Like `snapshot`, but cropped to `region` (global logical points), scaled to `maxEdge`
    /// and JPEG-encoded within `maxBytes`, off the JS thread: the picture to send a model.
    #[napi(ts_return_type = "Promise<SnapshotImage>")]
    pub fn snapshot_image(
        &self,
        opts: Option<SnapshotImageOptions>,
    ) -> napi::Result<AsyncTask<SnapshotImageTask>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        snapshot_image_task(
            inner.as_ref().map(|s| s.latest()),
            Placement::Display(skydive_core::capture::display_bounds(self.display_id)),
            opts,
        )
    }

    /// The captured display's frame in global logical points.
    #[napi(getter)]
    pub fn display_bounds(&self) -> ImageRegion {
        let b = skydive_core::capture::display_bounds(self.display_id);
        ImageRegion {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }
    }

    /// Stops the capture; no callback runs afterwards. Safe to call twice.
    #[napi]
    pub fn stop(&self) -> napi::Result<()> {
        self.stopped.store(true, Ordering::Release);
        let session = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        match session {
            Some(s) => s.stop().map_err(core_error),
            None => Ok(()),
        }
    }

    #[napi(getter)]
    pub fn running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

/// The display showing global point (`x`, `y`) in logical points (`CGDirectDisplayID`), or
/// null: what `CaptureSession.start({ displayId })` should capture for a window there.
#[cfg(target_os = "macos")]
#[napi]
pub fn display_at(x: f64, y: f64) -> Option<u32> {
    skydive_core::capture::display_at(x, y)
}

#[cfg(any(windows, target_os = "linux"))]
#[napi(object)]
pub struct WindowCaptureStartOptions {
    /// The top-level window to capture: `HWND` on Windows, the X window id on Linux.
    pub window: i64,
    /// Heartbeat rate and upper bound of frames per second (default 10, at most 60).
    pub fps: Option<u32>,
    pub tile: Option<u32>,
    pub threshold: Option<u32>,
    pub full_ratio: Option<f64>,
}

/// A running capture of one window: only that window's own pixels, even when it is covered.
#[cfg(any(windows, target_os = "linux"))]
#[napi(js_name = "WindowCapture")]
pub struct WindowCaptureJs {
    inner: Mutex<Option<WindowCaptureSession>>,
    stopped: Arc<AtomicBool>,
}

#[cfg(any(windows, target_os = "linux"))]
#[napi]
impl WindowCaptureJs {
    /// Starts capturing the window. `onFrame` as for `CaptureSession`; snapshots reject with
    /// "paused" while the window is minimised (unmapped on X11) or after it closed.
    #[napi(factory)]
    pub fn start(
        env: Env,
        opts: WindowCaptureStartOptions,
        on_frame: Option<Function<'_, CaptureFrame, Unknown<'static>>>,
    ) -> napi::Result<Self> {
        let (fps, diff) = tuning(opts.fps, opts.tile, opts.threshold, opts.full_ratio)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let sink = frame_sink(&env, on_frame, stopped.clone())?;
        let session = WindowCaptureSession::start(
            &WindowCaptureOptions {
                window: window_id(opts.window)?,
                fps,
                diff,
            },
            sink,
        )
        .map_err(core_error)?;
        Ok(Self {
            inner: Mutex::new(Some(session)),
            stopped,
        })
    }

    /// See `CaptureSession.snapshot`.
    #[napi(ts_return_type = "Promise<CaptureImage>")]
    pub fn snapshot(&self, timeout_ms: Option<u32>) -> napi::Result<AsyncTask<SnapshotTask>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(snapshot_task(
            inner.as_ref().map(|s| s.latest()),
            timeout_ms,
        ))
    }

    /// See `CaptureSession.snapshotImage`; `region` is in the window's own pixels.
    #[napi(ts_return_type = "Promise<SnapshotImage>")]
    pub fn snapshot_image(
        &self,
        opts: Option<SnapshotImageOptions>,
    ) -> napi::Result<AsyncTask<SnapshotImageTask>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        snapshot_image_task(inner.as_ref().map(|s| s.latest()), Placement::Window, opts)
    }

    /// Stops the capture; no callback runs afterwards. Safe to call twice.
    #[napi]
    pub fn stop(&self) -> napi::Result<()> {
        self.stopped.store(true, Ordering::Release);
        let session = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        match session {
            Some(s) => s.stop().map_err(core_error),
            None => Ok(()),
        }
    }

    #[napi(getter)]
    pub fn running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

#[cfg(windows)]
fn window_id(window: i64) -> napi::Result<isize> {
    isize::try_from(window).map_err(|_| Error::new(Status::InvalidArg, "window not found"))
}

#[cfg(target_os = "linux")]
fn window_id(window: i64) -> napi::Result<u32> {
    u32::try_from(window).map_err(|_| Error::new(Status::InvalidArg, "window not found"))
}
