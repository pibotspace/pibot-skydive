//! ScreenCaptureKit stream of the granted applications' windows.
//!
//! Only windows of the granted processes are captured; the desktop, the Dock and every other
//! app stay out of the frame, and `exclude_windows` (Pi Bot's own overlays) is cut out too.

use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use super::{
    DiffConfig, FrameEvent, FrameRef, FrameStatus, LatestFrame, Pipeline, RectF, Snapshot,
};
use crate::{Error, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::{CFArray, CFDictionary, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGError, CGGetDisplaysWithPoint, CGMainDisplayID,
    CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation,
    CGRequestScreenCaptureAccess,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamErrorCode, SCStreamErrorDomain, SCStreamFrameInfoDirtyRects,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use std::sync::Mutex;

const STOP_TIMEOUT: Duration = Duration::from_millis(350);

/// One frame as the system delivered it; valid only during the callback.
struct RawFrame<'a> {
    width: u32,
    height: u32,
    stride: usize,
    bgra: &'a [u8],
    /// Raw `SCFrameStatus`.
    status: i64,
    /// Changed areas reported by the system; `None` when it reported none.
    dirty: Option<Vec<CGRect>>,
}

type FrameFn = Box<dyn Fn(RawFrame<'_>) + Send + Sync>;

struct OutputIvars {
    on_frame: FrameFn,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class does not implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = OutputIvars]
    #[name = "SkydiveCaptureOutput"]
    struct CaptureOutput;

    unsafe impl NSObjectProtocol for CaptureOutput {}

    unsafe impl SCStreamOutput for CaptureOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // SAFETY: the system hands a valid sample buffer for the duration of the call.
            unsafe { deliver(sample, &self.ivars().on_frame) };
        }
    }
);

impl CaptureOutput {
    fn new(on_frame: FrameFn) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars { on_frame });
        // SAFETY: NSObject's init on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

unsafe fn deliver(sample: &CMSampleBuffer, on_frame: &FrameFn) {
    let (mut status, mut dirty) = (-1i64, None);
    if let Some(array) = unsafe { sample.sample_attachments_array(false) } {
        // SAFETY: CFArray of CFDictionary is toll-free bridged to NSArray of NSDictionary.
        let array = unsafe { &*(&*array as *const CFArray).cast::<NSArray<AnyObject>>() };
        if let Some(first) = array.firstObject() {
            let info =
                unsafe { &*(Retained::as_ptr(&first)).cast::<NSDictionary<NSString, AnyObject>>() };
            if let Some(v) = info.objectForKey(unsafe { SCStreamFrameInfoStatus }) {
                if let Ok(n) = v.downcast::<NSNumber>() {
                    status = n.integerValue() as i64;
                }
            }
            if let Some(v) = info.objectForKey(unsafe { SCStreamFrameInfoDirtyRects }) {
                if let Ok(list) = v.downcast::<NSArray>() {
                    let mut rects = Vec::with_capacity(list.count());
                    for item in list.iter() {
                        let mut r = CGRect::default();
                        let d = unsafe { &*(Retained::as_ptr(&item)).cast::<CFDictionary>() };
                        if unsafe { CGRectMakeWithDictionaryRepresentation(Some(d), &mut r) } {
                            rects.push(r);
                        }
                    }
                    dirty = Some(rects);
                }
            }
        }
    }
    let Some(image) = (unsafe { sample.image_buffer() }) else {
        // Idle / blank frames carry no pixels: report the status alone.
        on_frame(RawFrame {
            width: 0,
            height: 0,
            stride: 0,
            bgra: &[],
            status,
            dirty,
        });
        return;
    };
    if CVPixelBufferGetPixelFormatType(&image) != kCVPixelFormatType_32BGRA {
        return;
    }
    if unsafe { CVPixelBufferLockBaseAddress(&image, CVPixelBufferLockFlags::ReadOnly) } != 0 {
        return;
    }
    let (width, height) = (
        CVPixelBufferGetWidth(&image),
        CVPixelBufferGetHeight(&image),
    );
    let stride = CVPixelBufferGetBytesPerRow(&image);
    let base = CVPixelBufferGetBaseAddress(&image) as *const u8;
    if !base.is_null() && width > 0 && height > 0 {
        // SAFETY: the buffer is locked; it holds `height` rows of `stride` bytes.
        let bgra = unsafe { std::slice::from_raw_parts(base, stride * height) };
        on_frame(RawFrame {
            width: width as u32,
            height: height as u32,
            stride,
            bgra,
            status,
            dirty,
        });
    }
    unsafe { CVPixelBufferUnlockBaseAddress(&image, CVPixelBufferLockFlags::ReadOnly) };
}

/// Screen Recording permission, without prompting.
pub fn permission_granted() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Shows the system prompt where the OS still prompts; call only from a user action.
pub fn request_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

/// The display showing global point (`x`, `y`) in logical points, if any.
pub fn display_at(x: f64, y: f64) -> Option<u32> {
    let (mut id, mut count) = (0u32, 0u32);
    // SAFETY: room for one display id and the count, as the call is told.
    let err = unsafe { CGGetDisplaysWithPoint(CGPoint { x, y }, 1, &mut id, &mut count) };
    (err == CGError::Success && count > 0).then_some(id)
}

/// A display's frame in global logical points (origin top-left of the main display).
pub fn display_bounds(display_id: u32) -> RectF {
    let r = CGDisplayBounds(display_id);
    RectF {
        x: r.origin.x,
        y: r.origin.y,
        width: r.size.width,
        height: r.size.height,
    }
}

fn error_text(err: *mut NSError) -> String {
    // SAFETY: the system passes a valid NSError or null.
    match unsafe { err.as_ref() } {
        Some(e) => e.localizedDescription().to_string(),
        None => "unknown error".into(),
    }
}

// Keep both attempts inside the desktop host's 2.5 s request, leaving time
// for the two 600 ms snapshot waits. A lost XPC reply must not hold the
// input guard for the full system timeout.
const OPEN_BUDGET: Duration = Duration::from_millis(1200);
const FIRST_ATTEMPT: Duration = Duration::from_millis(550);

#[derive(Debug)]
enum OpenError {
    Interrupted(&'static str),
    Fatal(Error),
}

impl From<Error> for OpenError {
    fn from(error: Error) -> Self {
        Self::Fatal(error)
    }
}

impl OpenError {
    fn into_error(self) -> Error {
        match self {
            Self::Interrupted(stage) => Error::Capture(format!("{stage} timed out")),
            Self::Fatal(error) => error,
        }
    }
}

fn open_with_recovery<T>(
    mut open: impl FnMut(Instant) -> std::result::Result<T, OpenError>,
) -> Result<T> {
    let start = Instant::now();
    match open(start + FIRST_ATTEMPT) {
        Err(OpenError::Interrupted(_)) if start.elapsed() < OPEN_BUDGET => {
            open(start + OPEN_BUDGET).map_err(OpenError::into_error)
        }
        result => result.map_err(OpenError::into_error),
    }
}

// Only a lost transport is retryable. In particular, never reinterpret
// permission denials or unavailable targets as a reason to request access.
fn open_error(error: *mut NSError, stage: &'static str) -> OpenError {
    // SAFETY: the framework supplies this pointer for the callback's lifetime.
    if unsafe { error.as_ref() }.is_some_and(|e| {
        &*e.domain() == unsafe { SCStreamErrorDomain }
            && matches!(
                SCStreamErrorCode(e.code()),
                SCStreamErrorCode::FailedApplicationConnectionInterrupted
                    | SCStreamErrorCode::FailedApplicationConnectionInvalid
            )
    }) {
        return OpenError::Interrupted(stage);
    }
    OpenError::Fatal(Error::Capture(error_text(error)))
}

fn shareable_content(
    deadline: Instant,
) -> std::result::Result<Retained<SCShareableContent>, OpenError> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        // SAFETY: a non-null content pointer is a valid object we retain.
        let got = unsafe { Retained::retain(content) }
            .ok_or_else(|| open_error(err, "shareable content"));
        let _ = tx.send(got);
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, false, &block,
        )
    };
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| OpenError::Interrupted("shareable content"))?
}

fn already_stopped(err: *mut NSError) -> bool {
    // SAFETY: ScreenCaptureKit supplies this error for the callback's lifetime.
    unsafe { err.as_ref() }.is_some_and(|error| {
        error.code() == SCStreamErrorCode::AttemptToStopStreamState.0
            && &*error.domain() == unsafe { SCStreamErrorDomain }
    })
}

fn wait_done(
    deadline: Instant,
    stopping: bool,
    run: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |err: *mut NSError| {
        // A disconnected stream can already be stopped. This state is
        // successful only for stop, never for a filter change or a start.
        let _ = tx.send(if err.is_null() || (stopping && already_stopped(err)) {
            Ok(())
        } else {
            Err(Error::Capture(error_text(err)))
        });
    });
    run(&block);
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| Error::Capture("capture call timed out".into()))?
}

/// The display to capture: the requested one, else the display showing the most of the
/// granted apps' on-screen windows (by area), else the main display. Resolved once per
/// session, so the image size never changes under the consumer.
fn resolve_display(content: &SCShareableContent, display_id: Option<u32>, pids: &[i32]) -> u32 {
    if let Some(id) = display_id {
        return id;
    }
    let windows: Vec<CGRect> = unsafe { content.windows() }
        .iter()
        .filter(|w| unsafe { w.isOnScreen() && w.windowLayer() == 0 })
        .filter(|w| {
            unsafe { w.owningApplication() }
                .is_some_and(|a| pids.contains(&unsafe { a.processID() }))
        })
        .map(|w| unsafe { w.frame() })
        .collect();
    let overlap = |a: &CGRect, b: &CGRect| -> f64 {
        let w =
            (a.origin.x + a.size.width).min(b.origin.x + b.size.width) - a.origin.x.max(b.origin.x);
        let h = (a.origin.y + a.size.height).min(b.origin.y + b.size.height)
            - a.origin.y.max(b.origin.y);
        if w > 0.0 && h > 0.0 {
            w * h
        } else {
            0.0
        }
    };
    unsafe { content.displays() }
        .iter()
        .map(|d| {
            let frame = unsafe { d.frame() };
            let area: f64 = windows.iter().map(|w| overlap(&frame, w)).sum();
            (unsafe { d.displayID() }, area)
        })
        .filter(|(_, area)| *area > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map_or_else(|| CGMainDisplayID(), |(id, _)| id)
}

fn filter_for(
    content: &SCShareableContent,
    want: u32,
    pids: &[i32],
    exclude_windows: &[u32],
) -> Result<(Retained<SCContentFilter>, Vec<i32>)> {
    let displays = unsafe { content.displays() };
    let display: Retained<SCDisplay> = displays
        .iter()
        .find(|d| unsafe { d.displayID() } == want)
        .ok_or_else(|| Error::Capture("display not found".into()))?;
    let apps: Vec<Retained<SCRunningApplication>> = unsafe { content.applications() }
        .iter()
        .filter(|a| pids.contains(&unsafe { a.processID() }))
        .collect();
    // A process that is not in the snapshot yet (just launched) is silently left out of the
    // filter, and never captured until the filter is rebuilt.
    let found: Vec<i32> = apps.iter().map(|a| unsafe { a.processID() }).collect();
    let missing: Vec<i32> = pids
        .iter()
        .copied()
        .filter(|p| !found.contains(p))
        .collect();
    let windows: Vec<Retained<SCWindow>> = unsafe { content.windows() }
        .iter()
        .filter(|w| exclude_windows.contains(&unsafe { w.windowID() }))
        .collect();
    let apps = NSArray::from_retained_slice(&apps);
    let windows = NSArray::from_retained_slice(&windows);
    let filter = unsafe {
        SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
            SCContentFilter::alloc(),
            &display,
            &apps,
            &windows,
        )
    };
    Ok((filter, missing))
}

/// A running capture; dropping it stops the stream.
struct RawStream {
    stream: Retained<SCStream>,
    dimensions: (usize, usize),
    _output: Retained<CaptureOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    display_id: u32,
    stopped: bool,
    missing: Vec<i32>,
}

// SAFETY: SCStream's methods may be called from any thread; the output object is only touched
// by the system on our serial queue.
unsafe impl Send for RawStream {}

// Resolve the first-sample/timeout race exactly once. Only an attempt
// that has never reached the shared delta pipeline may be replaced.
fn first_delivery(
    on_frame: Arc<impl Fn(RawFrame<'_>) + Send + Sync + 'static>,
) -> (FrameFn, Arc<OnceLock<bool>>, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let accepted = Arc::new(OnceLock::new());
    let gate = Arc::clone(&accepted);
    let frames = Box::new(move |raw: RawFrame<'_>| {
        if *gate.get_or_init(|| tx.send(()).is_ok()) {
            on_frame(raw);
        }
    });
    (frames, accepted, rx)
}

impl RawStream {
    fn configuration((width, height): (usize, usize), fps: u32) -> Retained<SCStreamConfiguration> {
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setWidth(width);
            config.setHeight(height);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setShowsCursor(false);
            config.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
            config.setQueueDepth(5);
        }
        config
    }

    fn start(
        display_id: Option<u32>,
        pids: &[i32],
        exclude_windows: &[u32],
        fps: u32,
        on_frame: impl Fn(RawFrame<'_>) + Send + Sync + 'static,
    ) -> Result<Self> {
        let sink = Arc::new(on_frame);
        open_with_recovery(|deadline| {
            Self::open(
                display_id,
                pids,
                exclude_windows,
                fps,
                Arc::clone(&sink),
                deadline,
            )
        })
    }

    fn open(
        display_id: Option<u32>,
        pids: &[i32],
        exclude_windows: &[u32],
        fps: u32,
        on_frame: Arc<impl Fn(RawFrame<'_>) + Send + Sync + 'static>,
        deadline: Instant,
    ) -> std::result::Result<Self, OpenError> {
        if !permission_granted() {
            return Err(Error::PermissionDenied("screen recording").into());
        }
        let content = shareable_content(deadline)?;
        let display_id = resolve_display(&content, display_id, pids);
        let (filter, missing) = filter_for(&content, display_id, pids, exclude_windows)?;
        let rect = unsafe { filter.contentRect() };
        let scale = unsafe { filter.pointPixelScale() } as f64;
        let dimensions = (
            (rect.size.width * scale).round() as usize,
            (rect.size.height * scale).round() as usize,
        );
        let config = Self::configuration(dimensions, fps);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            )
        };
        // A start reply can arrive without a single sample after a service
        // interruption. Do not let a retired attempt feed the live pipeline.
        let (frames, accepted, first_rx) = first_delivery(on_frame);
        let output = CaptureOutput::new(frames);
        let queue = DispatchQueue::new("space.pibot.skydive.capture", None);
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| Error::Capture(e.localizedDescription().to_string()))?;
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |err: *mut NSError| {
            let result = if err.is_null() {
                Ok(())
            } else {
                Err(open_error(err, "capture start"))
            };
            let _ = tx.send(result);
        });
        unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let start = rx
            .recv_timeout(remaining())
            .map_err(|_| OpenError::Interrupted("capture start"))
            .and_then(|result| result)
            .and_then(|()| {
                if pids.len() > missing.len() {
                    first_rx
                        .recv_timeout(remaining())
                        .map_err(|_| OpenError::Interrupted("first delivery"))?;
                } else {
                    // A session can start with an empty filter and add a target
                    // later. Do not close its gate when first_rx goes away.
                    accepted.get_or_init(|| true);
                }
                Ok(())
            });
        if let Err(error) = start {
            let emitted = *accepted.get_or_init(|| false);
            unsafe {
                let _ = stream.removeStreamOutput_type_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                );
                stream.stopCaptureWithCompletionHandler(None);
            }
            // Never join two streams into a single delta history.
            return Err(if emitted {
                OpenError::Fatal(error.into_error())
            } else {
                error
            });
        }
        Ok(Self {
            stream,
            dimensions,
            _output: output,
            _queue: queue,
            display_id,
            stopped: false,
            missing,
        })
    }

    /// Replaces which apps are captured and which windows are cut out, without restarting.
    fn update(&self, pids: &[i32], exclude_windows: &[u32]) -> Result<Vec<i32>> {
        let deadline = Instant::now() + OPEN_BUDGET;
        let content = shareable_content(deadline).map_err(OpenError::into_error)?;
        let (filter, missing) = filter_for(&content, self.display_id, pids, exclude_windows)?;
        wait_done(deadline, false, |done| unsafe {
            self.stream
                .updateContentFilter_completionHandler(&filter, Some(done))
        })?;
        Ok(missing)
    }

    fn stop(mut self) -> Result<()> {
        self.stopped = true;
        wait_done(Instant::now() + STOP_TIMEOUT, true, |done| unsafe {
            self.stream.stopCaptureWithCompletionHandler(Some(done))
        })
    }
}

impl Drop for RawStream {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = wait_done(Instant::now() + STOP_TIMEOUT, true, |done| unsafe {
                self.stream.stopCaptureWithCompletionHandler(Some(done))
            });
        }
    }
}

/// What to capture and how often.
#[derive(Debug, Clone)]
pub struct CaptureOptions {
    /// `None` picks the display showing the most of the granted apps' windows (the main
    /// display when none is on screen); the choice holds for the whole session.
    pub display_id: Option<u32>,
    /// Processes whose windows are captured (the user's grant); nothing else appears.
    pub pids: Vec<i32>,
    /// Windows cut out even when their app is granted (Pi Bot's own overlays).
    pub exclude_windows: Vec<u32>,
    /// Upper bound on frames per second.
    pub fps: u32,
    pub diff: DiffConfig,
}

/// A running capture turned into key frames and changed regions, plus the newest image for
/// screenshots.
pub struct CaptureSession {
    stream: RawStream,
    latest: Arc<LatestFrame>,
}

impl CaptureSession {
    /// Starts capturing; `on_event` runs on the capture queue for every event and returns
    /// whether the consumer took it. A refused event (e.g. a full queue) makes the next
    /// complete frame a key frame, because the consumer can no longer apply deltas.
    pub fn start(
        opts: &CaptureOptions,
        on_event: impl Fn(FrameEvent) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        let pipeline = Mutex::new(Pipeline::new(opts.diff)?);
        let latest = Arc::new(LatestFrame::new());
        let image = Arc::clone(&latest);
        let stream = RawStream::start(
            opts.display_id,
            &opts.pids,
            &opts.exclude_windows,
            opts.fps,
            move |raw| {
                let Some(status) = FrameStatus::from_raw(raw.status) else {
                    return;
                };
                let mut state = pipeline.lock().unwrap_or_else(|e| e.into_inner());
                let event = match FrameRef::new(raw.width, raw.height, raw.stride, raw.bgra) {
                    Ok(frame) => {
                        let dirty: Option<Vec<RectF>> = raw.dirty.as_ref().map(|rects| {
                            rects
                                .iter()
                                .map(|r| RectF {
                                    x: r.origin.x,
                                    y: r.origin.y,
                                    width: r.size.width,
                                    height: r.size.height,
                                })
                                .collect()
                        });
                        // Dirty rects already come in frame pixels.
                        state.process(&frame, status, dirty.as_deref(), 1.0)
                    }
                    Err(_) => state.process_status(status),
                };
                drop(state);
                // Every delivery advances the image's counter exactly once: even an unchanged
                // or idle frame proves the image is still what the screen shows now.
                let Some(event) = event else {
                    image.heartbeat();
                    return;
                };
                let applied = image.apply(&event);
                if !on_event(event) || !applied {
                    pipeline.lock().unwrap_or_else(|e| e.into_inner()).reset();
                }
            },
        )?;
        Ok(Self { stream, latest })
    }

    /// The display being captured (`CGDirectDisplayID`).
    pub fn display_id(&self) -> u32 {
        self.stream.display_id
    }

    /// The captured display's frame in global logical points, read now (it moves when the
    /// person rearranges displays). Frame pixels map onto it at `frame width / bounds width`.
    pub fn display_bounds(&self) -> RectF {
        display_bounds(self.stream.display_id)
    }

    /// Granted processes the stream could not include at start (not yet known to the system);
    /// call [`update`](Self::update) once they have a window.
    pub fn missing_pids(&self) -> &[i32] {
        &self.stream.missing
    }

    /// Request a different delivery cap without replacing the grant filter.
    /// This is a scheduling hint. Callers must observe actual frame arrivals
    /// and tolerate a delayed or ignored rate change.
    pub fn request_frame_rate(&self, fps: u32) -> Result<()> {
        if !(1..=60).contains(&fps) {
            return Err(Error::Capture("fps must be between 1 and 60".into()));
        }
        let config = RawStream::configuration(self.stream.dimensions, fps);
        unsafe {
            self.stream
                .stream
                .updateConfiguration_completionHandler(&config, None)
        };
        Ok(())
    }

    /// Changes the granted processes and excluded windows without restarting the stream;
    /// returns the processes it could not include.
    pub fn update(&self, pids: &[i32], exclude_windows: &[u32]) -> Result<Vec<i32>> {
        self.stream.update(pids, exclude_windows)
    }

    /// The image as of the first delivery after this call: "timeout" when none arrives in
    /// time, "paused" when the stream shows nothing useful, "stopped" after [`stop`].
    pub fn snapshot(&self, timeout: Duration) -> Result<Snapshot> {
        let after = self.latest.seq();
        self.latest.wait_newer(after, timeout)
    }

    /// The shared image, for waiting off the caller's thread (napi async work).
    pub fn latest(&self) -> Arc<LatestFrame> {
        Arc::clone(&self.latest)
    }

    pub fn stop(self) -> Result<()> {
        self.latest.close();
        self.stream.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn idle() -> RawFrame<'static> {
        RawFrame {
            width: 0,
            height: 0,
            stride: 0,
            bgra: &[],
            status: 1,
            dirty: None,
        }
    }

    #[test]
    fn lost_reply_retries_once_with_shared_budget() {
        let mut deadlines = Vec::new();
        let result = open_with_recovery(|end| {
            deadlines.push(end);
            if deadlines.len() == 1 {
                Err(OpenError::Interrupted("start"))
            } else {
                Ok(7)
            }
        });
        assert_eq!(result.unwrap(), 7);
        assert_eq!(deadlines[1] - deadlines[0], OPEN_BUDGET - FIRST_ATTEMPT);
        let mut calls = 0;
        let _: Error = open_with_recovery::<()>(|_| {
            calls += 1;
            Err(OpenError::Interrupted("first delivery"))
        })
        .unwrap_err();
        assert_eq!(calls, 2);
    }

    #[test]
    fn denied_capture_never_retries() {
        let mut calls = 0;
        let result = open_with_recovery::<()>(|_| {
            calls += 1;
            Err(Error::PermissionDenied("screen recording").into())
        });
        assert!(matches!(result, Err(Error::PermissionDenied(_))));
        assert_eq!(calls, 1);
    }

    #[test]
    fn retired_output_cannot_feed_a_replacement() {
        let count = Arc::new(AtomicUsize::new(0));
        let events = Arc::clone(&count);
        let sink = Arc::new(move |_: RawFrame<'_>| {
            events.fetch_add(1, Ordering::Relaxed);
        });
        let (old, gate, _rx) = first_delivery(Arc::clone(&sink));
        assert!(!*gate.get_or_init(|| false));
        let (live, accepted, first) = first_delivery(sink);
        old(idle());
        live(idle());
        old(idle());
        live(idle());
        first.try_recv().unwrap();
        assert!(first.try_recv().is_err());
        assert!(*accepted.get_or_init(|| false));
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }
}
