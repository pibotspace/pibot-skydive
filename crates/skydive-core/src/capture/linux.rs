//! Linux (X11) realtime capture of one window with XComposite + XDamage.
//! Like on Windows, capture is per granted window: the window is redirected
//! (automatically, so a compositing window manager keeps working) and only its own pixmap is
//! read, even when other windows cover it.
//!
//! XDamage reports changes; with none since the last tick the window is unchanged and the tick
//! is a heartbeat, which makes snapshots "newer than the request". An unmapped (minimised,
//! other workspace) or destroyed window reports `Paused`.
//!
//! Pixels come over the X connection with `GetImage` only when the window changed, at most
//! `fps` times a second (MIT-SHM would save the copy; not needed at Pi Bot's rates).

use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, MapState, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::{Error, Result};

use super::{DiffConfig, FrameEvent, FrameRef, FrameStatus, LatestFrame, Pipeline, Snapshot};

const START_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether this display can capture single windows (Composite 0.2+ and DAMAGE present).
pub fn capture_supported() -> bool {
    let Ok((conn, _)) = x11rb::connect(None) else {
        return false;
    };
    extensions_ok(&conn).is_ok()
}

fn extensions_ok(conn: &RustConnection) -> std::result::Result<(), String> {
    let composite = conn
        .composite_query_version(0, 4)
        .map_err(|e| format!("Composite: {e}"))?
        .reply()
        .map_err(|e| format!("Composite unavailable: {e}"))?;
    if (composite.major_version, composite.minor_version) < (0, 2) {
        return Err("Composite 0.2 required".into());
    }
    conn.damage_query_version(1, 1)
        .map_err(|e| format!("DAMAGE: {e}"))?
        .reply()
        .map_err(|e| format!("DAMAGE unavailable: {e}"))?;
    Ok(())
}

pub struct WindowCaptureOptions {
    /// The top-level client window (X window id).
    pub window: u32,
    /// Heartbeat rate and upper bound of the image's refresh rate.
    pub fps: u32,
    pub diff: DiffConfig,
}

type OnEvent = dyn Fn(FrameEvent) -> bool + Send + Sync;

/// A running capture of one window: pipeline events to `on_event`, newest image for
/// snapshots. Dropping it without [`stop`](Self::stop) stops it too.
pub struct WindowCaptureSession {
    latest: Arc<LatestFrame>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WindowCaptureSession {
    /// Starts capturing the window; `on_event` runs on the capture thread for every key frame,
    /// delta or pause and returns whether the consumer took it (see the macOS session).
    pub fn start(
        opts: &WindowCaptureOptions,
        on_event: impl Fn(FrameEvent) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        if opts.fps == 0 {
            return Err(Error::Capture("fps must be > 0".into()));
        }
        let pipeline = Pipeline::new(opts.diff)?;
        let latest = Arc::new(LatestFrame::new());
        let interval = Duration::from_secs_f64(1.0 / f64::from(opts.fps));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let window = opts.window;
        let thread = thread::Builder::new()
            .name("skydive-window-capture".into())
            .spawn({
                let latest = Arc::clone(&latest);
                let on_event: Box<OnEvent> = Box::new(on_event);
                move || {
                    run_capture(
                        window, pipeline, latest, on_event, interval, ready_tx, stop_rx,
                    )
                }
            })
            .map_err(|e| Error::Capture(format!("spawn capture thread: {e}")))?;
        let mut session = Self {
            latest,
            stop: Some(stop_tx),
            thread: Some(thread),
        };
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(session),
            Ok(Err(e)) => {
                session.shutdown();
                Err(e)
            }
            Err(_) => {
                session.shutdown();
                Err(Error::Capture("capture thread did not start".into()))
            }
        }
    }

    /// The image as of the first delivery (frame or heartbeat) after this call; "timeout",
    /// "paused" (unmapped or destroyed) or "stopped" otherwise.
    pub fn snapshot(&self, timeout: Duration) -> Result<Snapshot> {
        let after = self.latest.seq();
        self.latest.wait_newer(after, timeout)
    }

    /// The shared image, for waiting off the caller's thread.
    pub fn latest(&self) -> Arc<LatestFrame> {
        Arc::clone(&self.latest)
    }

    pub fn stop(mut self) -> Result<()> {
        self.shutdown();
        Ok(())
    }

    fn shutdown(&mut self) {
        self.latest.close();
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for WindowCaptureSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Capture {
    conn: RustConnection,
    window: Window,
    damage: damage::Damage,
    /// Fill the alpha byte (depth-24 windows leave it undefined).
    opaque: bool,
    pipeline: Pipeline,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
    paused: bool,
    /// Changed since the last image (or no image yet).
    dirty: bool,
    pixels: Vec<u8>,
}

fn setup(
    window: Window,
    pipeline: Pipeline,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
) -> std::result::Result<Capture, String> {
    let (conn, _) = x11rb::connect(None).map_err(|e| format!("connect to X: {e}"))?;
    extensions_ok(&conn)?;
    if conn.setup().image_byte_order != ImageOrder::LSB_FIRST {
        return Err("only little-endian X servers are supported".into());
    }
    let attrs = conn
        .get_window_attributes(window)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|_| "window not found".to_string())?;
    let geometry = conn
        .get_geometry(window)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|_| "window not found".to_string())?;
    let visual = conn
        .setup()
        .roots
        .iter()
        .flat_map(|s| &s.allowed_depths)
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == attrs.visual)
        .ok_or("window visual not found")?;
    if geometry.depth < 24
        || (visual.red_mask, visual.green_mask, visual.blue_mask)
            != (0x00ff_0000, 0x0000_ff00, 0x0000_00ff)
    {
        return Err(format!(
            "unsupported window format (depth {}, masks {:#x}/{:#x}/{:#x})",
            geometry.depth, visual.red_mask, visual.green_mask, visual.blue_mask
        ));
    }
    conn.composite_redirect_window(window, Redirect::AUTOMATIC)
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| format!("redirect window: {e}"))?;
    let damage = conn.generate_id().map_err(|e| e.to_string())?;
    conn.damage_create(damage, window, damage::ReportLevel::NON_EMPTY)
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| format!("create damage: {e}"))?;
    Ok(Capture {
        conn,
        window,
        damage,
        opaque: geometry.depth == 24,
        pipeline,
        latest,
        on_event,
        paused: false,
        dirty: true,
        pixels: Vec::new(),
    })
}

impl Capture {
    fn deliver(&mut self, event: Option<FrameEvent>) {
        let Some(event) = event else {
            self.latest.heartbeat();
            return;
        };
        let applied = self.latest.apply(&event);
        if !(self.on_event)(event) || !applied {
            self.pipeline.reset();
        }
    }

    fn pause(&mut self) {
        if self.paused {
            // Still paused: a snapshot asked for now must hear "paused", not time out.
            self.latest.heartbeat();
            return;
        }
        self.paused = true;
        self.pipeline.reset();
        self.deliver(Some(FrameEvent::Paused));
    }

    /// Consumes pending events; damage marks the window dirty.
    fn drain_events(&mut self) -> std::result::Result<(), String> {
        let mut damaged = false;
        while let Some(event) = self.conn.poll_for_event().map_err(|e| e.to_string())? {
            if let Event::DamageNotify(_) = event {
                damaged = true;
            }
        }
        if damaged {
            self.dirty = true;
            // Acknowledge, so the next change reports again (NON_EMPTY reports once).
            let _ = self.conn.damage_subtract(self.damage, 0u32, 0u32);
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn viewable(&self) -> bool {
        self.conn
            .get_window_attributes(self.window)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE)
    }

    /// Reads the window's own pixmap; `None` when it went away in between.
    fn grab(&mut self) -> Option<FrameEvent> {
        let pixmap = self.conn.generate_id().ok()?;
        self.conn
            .composite_name_window_pixmap(self.window, pixmap)
            .ok()?
            .check()
            .ok()?;
        let image = self
            .conn
            .get_geometry(pixmap)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|g| {
                let (w, h) = (g.width, g.height);
                let reply = self
                    .conn
                    .get_image(ImageFormat::Z_PIXMAP, pixmap, 0, 0, w, h, !0)
                    .ok()?
                    .reply()
                    .ok()?;
                Some((u32::from(w), u32::from(h), reply.data))
            });
        let _ = self.conn.free_pixmap(pixmap);
        let (width, height, mut data) = image?;
        if self.opaque {
            for px in data.chunks_exact_mut(4) {
                px[3] = 0xff;
            }
        }
        self.pixels = data;
        let frame = FrameRef::new(width, height, width as usize * 4, &self.pixels).ok()?;
        self.pipeline
            .process(&frame, FrameStatus::Complete, None, 1.0)
    }

    fn tick(&mut self) -> std::result::Result<(), String> {
        self.drain_events()?;
        if !self.viewable() {
            self.pause();
            return Ok(());
        }
        if self.paused {
            // Back on screen: the next image is a key frame (the pipeline was reset).
            self.paused = false;
            self.dirty = true;
        }
        if !self.dirty {
            self.latest.heartbeat();
            return Ok(());
        }
        self.dirty = false;
        match self.grab() {
            Some(event) => self.deliver(Some(event)),
            // Unchanged pixels (the pipeline sends nothing) still prove the image is current.
            None if self.viewable() => self.latest.heartbeat(),
            None => self.pause(),
        }
        Ok(())
    }

    fn close(self) {
        let _ = self.conn.damage_destroy(self.damage);
        let _ = self
            .conn
            .composite_unredirect_window(self.window, Redirect::AUTOMATIC);
        let _ = self.conn.flush();
    }
}

fn run_capture(
    window: Window,
    pipeline: Pipeline,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
    interval: Duration,
    ready: mpsc::SyncSender<Result<()>>,
    stop: mpsc::Receiver<()>,
) {
    let mut capture = match setup(window, pipeline, latest, on_event) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(Error::Capture(e)));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    // The first tick runs at once, so the first snapshot does not wait a full interval.
    loop {
        if capture.tick().is_err() {
            // The X connection is gone: nothing more can be captured.
            capture.pause();
            break;
        }
        match stop.recv_timeout(interval) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            _ => break,
        }
    }
    capture.close();
}
