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
    motion_since: Option<Instant>,
    previous_change: Option<Instant>,
    changed_at: Option<Instant>,
    idle_at: Option<Instant>,
    interrupted_at: Option<Instant>,
    base: Option<(u32, u32, Vec<u8>)>,
    paused: bool,
    closed: bool,
}

// Allow jitter at the normal ten deliveries per second. One paint or a
// short transition does not establish a continuously changing background.
const MOTION_GAP: Duration = Duration::from_millis(150);
const QUIET: Duration = Duration::from_millis(45);

impl State {
    fn painted(&mut self, now: Instant) {
        let previous = self.changed_at.replace(now);
        self.previous_change = previous;
        if previous.is_none_or(|last| {
            now.saturating_duration_since(last) > MOTION_GAP
                || self
                    .idle_at
                    .is_some_and(|idle| idle.saturating_duration_since(last) >= QUIET)
        }) {
            self.motion_since = Some(now);
        }
        self.idle_at = None;
    }

    fn ongoing_motion(&self, start: Instant) -> bool {
        let (Some(first), Some(last)) = (self.motion_since, self.changed_at) else {
            return false;
        };
        !self.closed
            && !self.paused
            && self.base.is_some()
            && start.saturating_duration_since(first) >= MOTION_GAP
            && last.saturating_duration_since(first) >= MOTION_GAP
            && start.saturating_duration_since(last) <= MOTION_GAP
            && !self
                .idle_at
                .is_some_and(|idle| idle.saturating_duration_since(last) >= QUIET)
    }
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
        let now = Instant::now();
        if !ok || state.paused {
            state.interrupted_at = Some(now);
            state.changed_at = None;
            state.previous_change = None;
            state.motion_since = None;
        } else {
            state.painted(now);
        }
        state.idle_at = None;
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
        state.idle_at = Some(Instant::now());
        state.seq += 1;
        self.changed.notify_all();
    }

    /// True when motion predates the input. Its end is not evidence that
    /// the target reacted. Use ordinary spacing without raising the rate.
    pub fn ongoing_motion(&self) -> bool {
        self.lock().ongoing_motion(Instant::now())
    }

    /// A pacing hint for adjacent inputs. Only a new change followed by an idle
    /// delivery can shorten the wait. A stalled stream is not a stable image.
    /// Keep no additional pixels and measure from submission, including queue time.
    pub fn wait_for_settle(&self, start: Instant) -> bool {
        let mut state = self.lock();
        if state.ongoing_motion(start) {
            return false;
        }
        loop {
            if state.closed
                || state.paused
                || state.base.is_none()
                || state.interrupted_at.is_some_and(|at| at >= start)
            {
                return false;
            }
            let change = state.changed_at.filter(|at| *at >= start);
            // A single paint at a low delivery rate cannot justify waiting a
            // second full frame interval. Extend only for observed motion.
            let moving = state.previous_change.is_some_and(|at| at >= start);
            let budget = if moving { 250 } else { 100 };
            let Some(left) = Duration::from_millis(budget).checked_sub(start.elapsed()) else {
                return false;
            };
            if let (Some(at), Some(idle)) = (change, state.idle_at) {
                if idle.saturating_duration_since(at) >= QUIET {
                    return true;
                }
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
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

#[cfg(test)]
mod settle_tests {
    use super::*;

    fn frame() -> FrameEvent {
        FrameEvent::Key {
            width: 1,
            height: 1,
            bgra: vec![0; 4],
        }
    }

    #[test]
    fn quiet_requires_a_reaction_and_a_later_idle_delivery() {
        let image = LatestFrame::new();
        image.apply(&frame());
        let start = Instant::now();
        image.heartbeat();
        assert!(!image.wait_for_settle(start));
        let start = Instant::now();
        image.apply(&frame());
        std::thread::sleep(Duration::from_millis(50));
        image.heartbeat();
        assert!(image.wait_for_settle(start));
        image.apply(&frame());
        assert!(!image.wait_for_settle(start));
    }

    #[test]
    fn only_repeated_changes_extend_the_normal_budget() {
        let image = LatestFrame::new();
        let start = Instant::now() - Duration::from_millis(125);
        let now = Instant::now();
        image.apply(&frame());
        {
            let mut state = image.lock();
            state.changed_at = Some(now - Duration::from_millis(70));
            state.idle_at = Some(now);
            state.previous_change = Some(start - Duration::from_millis(1));
        }
        assert!(!image.wait_for_settle(start));
        image.lock().previous_change = Some(start);
        assert!(image.wait_for_settle(start));
    }

    #[test]
    fn motion_that_already_existed_cannot_be_a_reaction() {
        let mut state = State {
            base: Some((1, 1, vec![0; 4])),
            ..State::default()
        };
        let start = Instant::now();
        for ms in [260, 180, 100, 20] {
            state.painted(start - Duration::from_millis(ms));
        }
        assert!(state.ongoing_motion(start));
        assert!(!state.ongoing_motion(start + MOTION_GAP));
        state.idle_at = Some(start + QUIET);
        assert!(!state.ongoing_motion(start + QUIET));
        state.painted(start + Duration::from_millis(70));
        assert!(!state.ongoing_motion(start + Duration::from_millis(80)));
    }

    #[test]
    fn slow_or_isolated_paints_do_not_count_as_ongoing_motion() {
        let mut state = State {
            base: Some((1, 1, vec![0; 4])),
            ..State::default()
        };
        let start = Instant::now();
        for ms in [500, 300, 100] {
            state.painted(start - Duration::from_millis(ms));
        }
        assert!(!state.ongoing_motion(start));
    }

    #[test]
    fn interrupted_streams_cannot_certify_an_old_step() {
        let image = LatestFrame::new();
        let start = Instant::now();
        image.apply(&frame());
        image.apply(&FrameEvent::Paused);
        image.apply(&frame());
        std::thread::sleep(Duration::from_millis(50));
        image.heartbeat();
        assert!(!image.wait_for_settle(start));
        image.close();
        assert!(!image.wait_for_settle(Instant::now()));
    }
}
