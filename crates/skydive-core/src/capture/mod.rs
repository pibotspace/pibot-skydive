//! Realtime screen capture pipeline.

mod diff;
pub use diff::{diff_tiles, Change, ChangeDetector, DiffConfig, FrameRef, Rect};
mod pipeline;
pub use pipeline::{crop, points_to_pixels, FrameEvent, FrameStatus, Pipeline, RectF};
mod latest;
pub use latest::{LatestFrame, Snapshot};
mod encode;
pub use encode::{encode_jpeg, prepare, EncodedImage, ImageRequest, Pixels};
mod shot;
pub use shot::{tuning, CaptureFault, Placement, Shot, ShotOptions, ShotRequest, SnapshotWait};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{
    display_at, display_bounds, permission_granted as screen_capture_permission,
    request_permission as request_screen_capture, CaptureOptions, CaptureSession,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::{capture_supported, WindowCaptureOptions, WindowCaptureSession};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::{capture_supported, WindowCaptureOptions, WindowCaptureSession};
