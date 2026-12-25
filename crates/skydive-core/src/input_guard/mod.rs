//! Human/agent input arbitration: listens to physical
//! input to hand control back to the user within 10ms, and injects
//! magic-tagged synthetic input so the listener can tell the two apart.

mod action;
mod arbiter;
mod background_logic;
mod fuse;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
mod meant;
mod own_input;
mod policy;
mod runner;
#[cfg(any(target_os = "linux", test))]
mod window_space;
#[cfg(windows)]
pub mod windows;

pub use action::{Action, Modifiers, MouseButton, Point};
pub use arbiter::{
    Arbiter, RawEvent, RawKind, Verdict, DEFAULT_JITTER_PT, INJECT_MAGIC, JITTER_WINDOW,
    LEGACY_PIBOT_TAG,
};
pub use background_logic::Rect;
pub use fuse::{Fuse, FuseState, TripReason};
pub use meant::Meant;
pub use own_input::{OwnInput, OWN_INPUT_GRACE, OWN_INPUT_LIMIT};
pub use policy::{check_action, GuardedInjector, KeyboardBlock, Policy, PolicyHandle, SafetyProbe};
pub use runner::{run_batch, BatchOutcome, BatchReport, Injector};
