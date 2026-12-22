//! Windows realtime capture of one window with `Windows.Graphics.Capture`.
//! Windows cannot capture a display while leaving other windows out, so capture is
//! per granted window: only that window's own surface is read, even when other windows cover
//! it.
//!
//! Unlike ScreenCaptureKit, WGC delivers a frame only when the window's content changes. A
//! window that exists, is not minimised and sends no frame is therefore unchanged, and a
//! timer supplies the heartbeat that makes snapshots "newer than the request". A minimised or
//! closed window reports `Paused` instead, because its last image no longer reflects it.
//!
//! WGC sends a frame for every composition of a changing window, far more often than `fps`
//! (measured: 55 a second from an idle Notepad, 66 % of a core spent diffing them). Frames are
//! therefore only held as they arrive, the newest replacing the one before, and the capture
//! thread processes the newest once per tick: at most `fps` a second, and the last change is
//! never lost, only up to one tick late.
//!
//! Measured in the Windows 11 VM: when the last thread of the COM multithreaded apartment
//! exits, COM unloads `GraphicsCapture.dll` while its thread pool may still run a late
//! callback, and the process crashes inside the unloaded DLL. The module therefore keeps the
//! MTA alive for the life of the process and revokes its handlers before closing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{Interface, Ref};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};

use super::{DiffConfig, FrameEvent, FrameRef, FrameStatus, LatestFrame, Pipeline, Snapshot};
use crate::{Error, Result};

/// How long [`WindowCaptureSession::start`] waits for the capture thread to come up.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether this Windows build supports `Windows.Graphics.Capture` (Windows 10 1903+).
pub fn capture_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// What to capture and how often.
#[derive(Debug, Clone)]
pub struct WindowCaptureOptions {
    /// The top-level window (`HWND` as an integer).
    pub window: isize,
    /// Heartbeat rate and upper bound of the image's refresh rate.
    pub fps: u32,
    pub diff: DiffConfig,
}

type OnEvent = dyn Fn(FrameEvent) -> bool + Send + Sync;

/// D3D state touched only under the mutex. The device is free-threaded; the immediate context
/// is not, which is what the mutex is for.
struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pipeline: Pipeline,
    size: SizeInt32,
}

struct Shared {
    gpu: Mutex<Gpu>,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
    /// The last thing reported was `Paused` (window minimised or gone); frames are ignored
    /// until the window is back, and the next image is a key frame.
    paused: AtomicBool,
    winrt_device: IDirect3DDevice,
    /// The newest frame not processed yet. Holding it keeps one of the pool's two buffers.
    pending: Mutex<Option<Direct3D11CaptureFrame>>,
}

// SAFETY: every COM object inside is used either free-threaded (device, WinRT device) or under
// the `gpu` mutex (immediate context, staging texture); none has thread affinity.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn deliver(&self, event: Option<FrameEvent>) {
        let Some(event) = event else {
            self.latest.heartbeat();
            return;
        };
        let applied = self.latest.apply(&event);
        if !(self.on_event)(event) || !applied {
            self.gpu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pipeline
                .reset();
        }
    }

    fn pause(&self) {
        if self.paused.swap(true, Ordering::AcqRel) {
            // Still paused: a snapshot asked for now must hear "paused", not time out.
            self.latest.heartbeat();
            return;
        }
        self.drop_pending();
        self.gpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pipeline
            .reset();
        self.deliver(Some(FrameEvent::Paused));
    }

    /// Runs on WGC's thread for every frame: keep the newest, give the older back to the pool.
    /// Also while paused: the frame a restored window sends can arrive before the tick that
    /// notices the restore, and nothing follows it while the window stays still.
    fn hold(&self, pool: &Direct3D11CaptureFramePool) -> windows::core::Result<()> {
        let frame = pool.TryGetNextFrame()?;
        let older = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(frame);
        if let Some(older) = older {
            let _ = older.Close();
        }
        Ok(())
    }

    fn drop_pending(&self) {
        let held = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(frame) = held {
            let _ = frame.Close();
        }
    }

    /// Runs on the capture thread once per tick: diff the newest frame, or report no change.
    fn tick(&self, pool: &Direct3D11CaptureFramePool) {
        let held = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match held {
            Some(frame) => {
                // A failed frame is dropped; the next one (or the heartbeat) carries on.
                if self.process(pool, &frame).is_err() {
                    self.latest.heartbeat();
                }
                let _ = frame.Close();
            }
            // No frame since the last tick means nothing changed.
            None => self.latest.heartbeat(),
        }
    }

    fn process(
        &self,
        pool: &Direct3D11CaptureFramePool,
        frame: &Direct3D11CaptureFrame,
    ) -> windows::core::Result<()> {
        let content = frame.ContentSize()?;
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };

        let mut gpu = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        if content.Width != gpu.size.Width || content.Height != gpu.size.Height {
            // Buffers keep their old size until the pool is recreated; this frame is still
            // valid, cropped to its content.
            pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content,
            )?;
            gpu.size = content;
        }
        let width = (content.Width.max(0) as u32).min(desc.Width);
        let height = (content.Height.max(0) as u32).min(desc.Height);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let staging = match &gpu.staging {
            Some((t, w, h)) if *w == desc.Width && *h == desc.Height => t.clone(),
            _ => {
                let mut sd = desc;
                sd.Usage = D3D11_USAGE_STAGING;
                sd.BindFlags = 0;
                sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                sd.MiscFlags = 0;
                sd.MipLevels = 1;
                sd.ArraySize = 1;
                let mut created = None;
                unsafe { gpu.device.CreateTexture2D(&sd, None, Some(&mut created)) }?;
                let t = created.ok_or_else(windows::core::Error::from_thread)?;
                gpu.staging = Some((t.clone(), desc.Width, desc.Height));
                t
            }
        };
        unsafe { gpu.context.CopyResource(&staging, &texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            gpu.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }?;
        let stride = mapped.RowPitch as usize;
        // SAFETY: a mapped staging texture exposes RowPitch * Height readable bytes until Unmap.
        let bytes = unsafe {
            std::slice::from_raw_parts(mapped.pData as *const u8, stride * desc.Height as usize)
        };
        let event = FrameRef::new(width, height, stride, bytes)
            .ok()
            .and_then(|f| gpu.pipeline.process(&f, FrameStatus::Complete, None, 1.0));
        unsafe { gpu.context.Unmap(&staging, 0) };
        drop(gpu);
        self.deliver(event);
        Ok(())
    }
}

/// A running capture of one window: pipeline events to `on_event`, newest image for
/// snapshots. Dropping it without [`stop`](Self::stop) stops it too.
pub struct WindowCaptureSession {
    latest: Arc<LatestFrame>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WindowCaptureSession {
    /// Starts capturing the window; `on_event` runs on a system thread for every key frame,
    /// delta or pause and returns whether the consumer took it (see the macOS session).
    pub fn start(
        opts: &WindowCaptureOptions,
        on_event: impl Fn(FrameEvent) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        if opts.fps == 0 {
            return Err(Error::Capture("fps must be > 0".into()));
        }
        let pipeline = Pipeline::new(opts.diff)?;
        let hwnd = HWND(opts.window as *mut _);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return Err(Error::Capture("window not found".into()));
        }
        let latest = Arc::new(LatestFrame::new());
        let interval = Duration::from_secs_f64(1.0 / f64::from(opts.fps));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("skydive-window-capture".into())
            .spawn({
                let latest = Arc::clone(&latest);
                let on_event: Box<OnEvent> = Box::new(on_event);
                // HWND is a raw pointer (not Send); the thread rebuilds it from the integer.
                let window = opts.window;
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
    /// "paused" (minimised or closed) or "stopped" otherwise.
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

fn create_device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let attempt = |kind: D3D_DRIVER_TYPE| {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map(|_| (device, context))
    };
    // WARP covers machines (and VMs) without a usable GPU driver.
    let (device, context) =
        attempt(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| attempt(D3D_DRIVER_TYPE_WARP))?;
    match (device, context) {
        (Some(d), Some(c)) => Ok((d, c)),
        _ => Err(windows::core::Error::from_thread()),
    }
}

struct Running {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    frame_token: i64,
    closed_token: i64,
    shared: Arc<Shared>,
}

/// Keeps the MTA (and with it `GraphicsCapture.dll`) alive for the rest of the process.
fn keep_mta_alive() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // The cookie is deliberately never released.
        let _ = unsafe { CoIncrementMTAUsage() };
    });
}

fn setup(
    hwnd: HWND,
    pipeline: Pipeline,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
) -> windows::core::Result<Running> {
    let (device, context) = create_device()?;
    let dxgi: IDXGIDevice = device.cast()?;
    let winrt_device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?.cast()?;
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }?;
    let size = item.Size()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )?;
    let shared = Arc::new(Shared {
        gpu: Mutex::new(Gpu {
            device,
            context,
            staging: None,
            pipeline,
            size,
        }),
        latest,
        on_event,
        paused: AtomicBool::new(false),
        winrt_device,
        pending: Mutex::new(None),
    });
    let handler = Arc::clone(&shared);
    let frame_token = pool.FrameArrived(&TypedEventHandler::new(
        move |sender: Ref<Direct3D11CaptureFramePool>, _| {
            if let Some(pool) = sender.as_ref() {
                let _ = handler.hold(pool);
            }
            Ok(())
        },
    ))?;
    let closed = Arc::clone(&shared);
    let closed_token = item.Closed(&TypedEventHandler::new(move |_, _| {
        closed.pause();
        Ok(())
    }))?;
    let session = pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    // Needs Windows 11 (and on some builds a capability); the yellow border stays otherwise.
    let _ = session.SetIsBorderRequired(false);
    session.StartCapture()?;
    Ok(Running {
        session,
        pool,
        item,
        frame_token,
        closed_token,
        shared,
    })
}

fn run_capture(
    window: isize,
    pipeline: Pipeline,
    latest: Arc<LatestFrame>,
    on_event: Box<OnEvent>,
    interval: Duration,
    ready: mpsc::SyncSender<Result<()>>,
    stop: mpsc::Receiver<()>,
) {
    let hwnd = HWND(window as *mut _);
    keep_mta_alive();
    // S_FALSE / RPC_E_CHANGED_MODE only mean COM is already set up on this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let running = match setup(hwnd, pipeline, latest, on_event) {
        Ok(r) => r,
        Err(e) => {
            let _ = ready.send(Err(Error::Capture(format!(
                "Windows.Graphics.Capture: {e}"
            ))));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let shared = &running.shared;
    // Ends when stop is requested or the session is dropped (channel closed).
    while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(interval) {
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
            shared.pause();
        } else if shared.paused.load(Ordering::Acquire) {
            // Back on screen: the next frame is a key frame. WGC sends one when the window
            // is redrawn, which restoring does; it may already be waiting.
            shared.paused.store(false, Ordering::Release);
            shared.tick(&running.pool);
        } else {
            shared.tick(&running.pool);
        }
    }
    // Revoke first, so no callback of ours runs while the objects are being torn down.
    let _ = running.pool.RemoveFrameArrived(running.frame_token);
    shared.drop_pending();
    let _ = running.item.RemoveClosed(running.closed_token);
    let _ = running.session.Close();
    let _ = running.pool.Close();
}
