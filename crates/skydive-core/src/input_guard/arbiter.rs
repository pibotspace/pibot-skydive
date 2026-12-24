use std::time::{Duration, Instant};

use super::fuse::{Fuse, TripReason};
use super::own_input::OwnInput;

/// Value written into every synthetic event we inject
/// (`kCGEventSourceUserData` on macOS, `dwExtraInfo` on Windows). ASCII "SKYD".
///
/// Must fit in 31 bits: Windows keeps only the low 32 bits of `dwExtraInfo` on mouse events
/// (measured on Windows 11 ARM64: a 40-bit "PIBOT" tag arrived as 0x49424F54, so every
/// injected click looked like a person), while keyboard events keep all 64.
pub const INJECT_MAGIC: i64 = 0x534B_5944;

/// Tag Pi Bot's existing JXA helper writes on its foreground events
/// (`mac-worker-script.ts`, "PiBt"). Treated as our own so the fallback path
/// and this engine can run side by side without tripping each other.
pub const LEGACY_PIBOT_TAG: i64 = 0x5069_4274;

/// Default mouse jitter threshold, in logical points.
pub const DEFAULT_JITTER_PT: f64 = 4.0;

/// Window over which small mouse movements are accumulated.
pub const JITTER_WINDOW: Duration = Duration::from_millis(300);

/// Platform-neutral kind of an observed input event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RawKind {
    /// Pointer moved (including drags) by `dx`/`dy` logical points.
    MouseMove { dx: f64, dy: f64 },
    /// Any mouse button pressed or released.
    Button,
    /// Scroll wheel or trackpad scroll.
    Scroll,
    /// Key pressed or released, or modifier state changed.
    Key,
}

/// An observed input event, as translated by the platform listener.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawEvent {
    pub kind: RawKind,
    /// Source tag of the event; equals [`INJECT_MAGIC`] for our own injections.
    pub tag: i64,
    /// Monotonic timestamp (time since the listener started).
    pub at: Duration,
}

/// Decision taken for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Our own injected event; ignored.
    SelfInjected,
    /// Human pointer movement still below the jitter threshold.
    BelowJitter,
    /// Human input: the fuse has been tripped.
    Takeover,
}

/// Decides whether an observed input event means a human has taken back
/// control, tripping the shared fuse when it has.
#[derive(Debug)]
pub struct Arbiter {
    fuse: Fuse,
    own_input: OwnInput,
    jitter_pt: f64,
    acc_dx: f64,
    acc_dy: f64,
    window_start: Option<Duration>,
}

impl Arbiter {
    /// Creates a new arbiter using the default jitter threshold.
    pub fn new(fuse: Fuse) -> Self {
        Self::with_jitter(fuse, DEFAULT_JITTER_PT)
    }

    /// Creates a new arbiter with a custom jitter threshold, in logical points.
    pub fn with_jitter(fuse: Fuse, jitter_pt: f64) -> Self {
        Self {
            fuse,
            own_input: OwnInput::default(),
            jitter_pt,
            acc_dx: 0.0,
            acc_dy: 0.0,
            window_start: None,
        }
    }

    /// The host's steps that another program carries out (see [`OwnInput`]).
    pub fn own_input(&self) -> &OwnInput {
        &self.own_input
    }

    /// The tag an event counts with: ours for an event that a program made during such a step,
    /// otherwise its own `tag`. `by_program` is what the system says about the event's origin.
    pub fn tag_of(&self, tag: i64, by_program: bool, now: Instant) -> i64 {
        if self.own_input.covers(now, by_program) {
            INJECT_MAGIC
        } else {
            tag
        }
    }

    /// Returns a reference to the shared fuse.
    pub fn fuse(&self) -> &Fuse {
        &self.fuse
    }

    fn reset_accumulation(&mut self) {
        self.acc_dx = 0.0;
        self.acc_dy = 0.0;
        self.window_start = None;
    }

    fn take_over(&mut self) -> Verdict {
        self.reset_accumulation();
        let _ = self.fuse.trip(TripReason::UserInput);
        Verdict::Takeover
    }

    /// Feeds one observed event to the arbiter and returns the decision.
    pub fn on_event(&mut self, ev: &RawEvent) -> Verdict {
        if ev.tag == INJECT_MAGIC || ev.tag == LEGACY_PIBOT_TAG {
            return Verdict::SelfInjected;
        }
        match ev.kind {
            RawKind::Button | RawKind::Scroll | RawKind::Key => self.take_over(),
            RawKind::MouseMove { dx, dy } => {
                let expired = match self.window_start {
                    None => true,
                    Some(start) => ev.at.saturating_sub(start) > JITTER_WINDOW,
                };
                if expired {
                    self.reset_accumulation();
                    self.window_start = Some(ev.at);
                }
                self.acc_dx += dx;
                self.acc_dy += dy;
                if self.acc_dx.hypot(self.acc_dy) > self.jitter_pt {
                    self.take_over()
                } else {
                    Verdict::BelowJitter
                }
            }
        }
    }
}
