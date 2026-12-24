//! Input that another program sends on the host's behalf, for example an automation driver with
//! an input connection of its own. Its events carry no tag of ours, so the listener would take
//! them for a person's. The host says when such a step begins and ends; in that time the listener
//! leaves out events that a program made. Events from a real mouse or keyboard always count.
//!
//! Limit: a person who works through screen sharing or a remote desktop tool also sends events
//! that a program makes. They are left out too while such a step runs, and count again after it.
//! The macOS listener does not use this yet: every untagged event counts as a person's there.
//!
//! There is one step at a time. When two overlap, the first end ends both: input that is then
//! taken for the person's stops the agent, which is the safe mistake.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long after the end of a step its last events may still arrive at the listener.
pub const OWN_INPUT_GRACE: Duration = Duration::from_millis(100);
/// A step whose end is never told ends by itself after this time.
pub const OWN_INPUT_LIMIT: Duration = Duration::from_secs(10);

/// The host's current step, shared with the listener.
#[derive(Debug, Clone)]
pub struct OwnInput {
    origin: Instant,
    /// Milliseconds after `origin` until which a program's events are the host's own; 0: none.
    until_ms: Arc<AtomicU64>,
}

impl Default for OwnInput {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            until_ms: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl OwnInput {
    fn ms(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_millis()).unwrap_or(u64::MAX)
    }

    /// A step begins. It ends with [`OwnInput::end`], at the latest after `limit`, and never
    /// later than [`OWN_INPUT_LIMIT`].
    pub fn begin(&self, now: Instant, limit: Duration) {
        let until = self.ms(now + limit.min(OWN_INPUT_LIMIT));
        self.until_ms.store(until, Ordering::Release);
    }

    /// The step is over. This only ever shortens the time.
    pub fn end(&self, now: Instant) {
        self.until_ms
            .fetch_min(self.ms(now + OWN_INPUT_GRACE), Ordering::AcqRel);
    }

    /// Whether an event seen at `now` is the host's own. `by_program`: the system says that a
    /// program made it; without that it is a person's, whatever the host is doing.
    pub fn covers(&self, now: Instant, by_program: bool) -> bool {
        by_program && self.ms(now) < self.until_ms.load(Ordering::Acquire)
    }
}
