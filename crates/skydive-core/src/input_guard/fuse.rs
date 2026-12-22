//! A shared fuse (熔断器) for the input guard: a lock-free hot path plus a
//! mutex/condvar pair for waiting on a trip.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Why the fuse tripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripReason {
    /// Real human physical keyboard/mouse input.
    UserInput,
    /// Voice interruption.
    Voice,
    /// Host (Pi Bot) stop signal.
    HostStop,
    /// The physical-input guard stopped seeing events for a while (a Windows hook removed by
    /// the system, a macOS event tap disabled), so human input may have been missed.
    GuardLost,
}

/// Current state of the fuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuseState {
    /// The fuse is armed; injection is allowed.
    Armed,
    /// The fuse has tripped for this reason.
    Tripped(TripReason),
}

const ARMED: u8 = 0;
const USER_INPUT: u8 = 1;
const VOICE: u8 = 2;
const HOST_STOP: u8 = 3;
const GUARD_LOST: u8 = 4;

fn encode(reason: TripReason) -> u8 {
    match reason {
        TripReason::UserInput => USER_INPUT,
        TripReason::Voice => VOICE,
        TripReason::HostStop => HOST_STOP,
        TripReason::GuardLost => GUARD_LOST,
    }
}

fn decode(value: u8) -> FuseState {
    match value {
        ARMED => FuseState::Armed,
        USER_INPUT => FuseState::Tripped(TripReason::UserInput),
        VOICE => FuseState::Tripped(TripReason::Voice),
        HOST_STOP => FuseState::Tripped(TripReason::HostStop),
        GUARD_LOST => FuseState::Tripped(TripReason::GuardLost),
        _ => unreachable!("invalid fuse state encoding: {value}"),
    }
}

struct Inner {
    state: AtomicU8,
    lock: Mutex<()>,
    cv: Condvar,
}

/// A shared, cloneable fuse handle. Clones share the same state.
#[derive(Clone)]
pub struct Fuse {
    inner: Arc<Inner>,
}

impl Default for Fuse {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Fuse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fuse")
            .field("state", &self.state())
            .finish()
    }
}

impl Fuse {
    /// Creates a new fuse in the armed state.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: AtomicU8::new(ARMED),
                lock: Mutex::new(()),
                cv: Condvar::new(),
            }),
        }
    }

    /// Returns the current state of the fuse.
    pub fn state(&self) -> FuseState {
        decode(self.inner.state.load(Ordering::Acquire))
    }

    /// Returns `true` if the fuse is armed.
    pub fn is_armed(&self) -> bool {
        matches!(self.state(), FuseState::Armed)
    }

    /// Trips the fuse with the given reason.
    ///
    /// Returns `true` if this call caused the trip (the fuse was armed),
    /// `false` if it was already tripped; the first trip wins and keeps its
    /// reason.
    pub fn trip(&self, reason: TripReason) -> bool {
        if self
            .inner
            .state
            .compare_exchange(ARMED, encode(reason), Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let _guard = self
            .inner
            .lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.inner.cv.notify_all();
        true
    }

    /// Resets the fuse to armed.
    ///
    /// Returns `true` if the fuse was tripped and has now been re-armed.
    pub fn reset(&self) -> bool {
        self.inner.state.swap(ARMED, Ordering::AcqRel) != ARMED
    }

    /// Waits up to `timeout` for the fuse to trip.
    ///
    /// Returns `Some(reason)` if the fuse is (or becomes) tripped, `None` if
    /// the timeout expires while the fuse is still armed.
    pub fn wait_for_trip(&self, timeout: Duration) -> Option<TripReason> {
        if let FuseState::Tripped(reason) = self.state() {
            return Some(reason);
        }
        let guard = self
            .inner
            .lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let guard = self
            .inner
            .cv
            .wait_timeout_while(guard, timeout, |_| self.is_armed())
            .unwrap_or_else(PoisonError::into_inner);
        drop(guard);
        match self.state() {
            FuseState::Tripped(reason) => Some(reason),
            FuseState::Armed => None,
        }
    }
}
