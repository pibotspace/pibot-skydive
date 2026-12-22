//! The newest captured image, kept up to date from pipeline events, for screenshots.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::pipeline::FrameEvent;
use crate::{Error, Result};

/// A copy of the newest image, compact BGRA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Default)]
struct State {
    seq: u64,
    base: Option<(u32, u32, Vec<u8>)>,
    paused: bool,
    closed: bool,
}

/// Newest image plus a delivery counter; shared between the capture thread and readers.
pub struct LatestFrame {
    state: Mutex<State>,
    changed: Condvar,
}

impl LatestFrame {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }

    /// Applies one pipeline event; `false` means the image could not be updated and the
    /// pipeline must send a key frame next.
    pub fn apply(&self, event: &FrameEvent) -> bool {
        let mut state = self.lock();
        if state.closed {
            return true;
        }
        let ok = match event {
            FrameEvent::Key {
                width,
                height,
                bgra,
            } => {
                if (bgra.len() as u64) == (*width as u64) * (*height as u64) * 4 {
                    state.base = Some((*width, *height, bgra.clone()));
                    state.paused = false;
                    true
                } else {
                    state.base = None;
                    false
                }
            }
            FrameEvent::Delta {
                width,
                height,
                regions,
            } => self.apply_delta(&mut state, *width, *height, regions),
            FrameEvent::Paused => {
                state.base = None;
                state.paused = true;
                true
            }
        };
        state.seq += 1;
        self.changed.notify_all();
        ok
    }

    /// A delivered frame that changed nothing (unchanged or idle): the image is still current.
    pub fn heartbeat(&self) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        state.seq += 1;
        self.changed.notify_all();
    }

    /// Number of deliveries so far.
    pub fn seq(&self) -> u64 {
        self.lock().seq
    }

    /// Waits for a delivery after `after` and returns the image as of that delivery.
    pub fn wait_newer(&self, after: u64, timeout: Duration) -> Result<Snapshot> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.closed {
                return Err(Error::Capture("stopped".into()));
            }
            if state.seq > after {
                if state.paused {
                    return Err(Error::Capture("paused".into()));
                }
                if let Some((width, height, bgra)) = state.base.as_ref() {
                    return Ok(Snapshot {
                        width: *width,
                        height: *height,
                        bgra: bgra.clone(),
                    });
                }
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_default();
            if remaining.is_zero() {
                return Err(Error::Capture("timeout".into()));
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    /// Wakes every waiter with "stopped"; later deliveries are ignored.
    pub fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        self.changed.notify_all();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Validates every region first, then writes the pixels; a single bad region rejects the
    /// whole delta and drops the base so the next frame has to be a key frame.
    fn apply_delta(
        &self,
        state: &mut State,
        width: u32,
        height: u32,
        regions: &[(super::diff::Rect, Vec<u8>)],
    ) -> bool {
        let sizes_match = match &state.base {
            Some((bw, bh, _)) => *bw == width && *bh == height,
            None => false,
        };
        let all_valid = regions.iter().all(|(rect, pixels)| {
            (rect.x as u64) + (rect.width as u64) <= (width as u64)
                && (rect.y as u64) + (rect.height as u64) <= (height as u64)
                && (pixels.len() as u64) == (rect.width as u64) * (rect.height as u64) * 4
        });
        if !sizes_match || !all_valid {
            state.base = None;
            return false;
        }
        if let Some((_, _, base)) = state.base.as_mut() {
            for (rect, pixels) in regions {
                let rw = rect.width as usize;
                let rh = rect.height as usize;
                if rw == 0 || rh == 0 {
                    continue;
                }
                let x0 = rect.x as usize;
                let y0 = rect.y as usize;
                let stride = width as usize;
                for row in 0..rh {
                    let src = row * rw * 4;
                    let dst = ((y0 + row) * stride + x0) * 4;
                    base[dst..dst + rw * 4].copy_from_slice(&pixels[src..src + rw * 4]);
                }
            }
        }
        true
    }
}

impl Default for LatestFrame {
    fn default() -> Self {
        Self::new()
    }
}
