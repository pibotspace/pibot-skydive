//! System levels: what a person sets with keys of their own, such as the volume.
//!
//! Everything here is an ordinary call of the logged-in user: no administrator rights, no shell
//! and no helper program. A device without such a control says so, and setting it fails with
//! [`LevelError::Unsupported`]. Each change returns the state before it and the state read back
//! after it, so a host never has to assume that a change worked.
//!
//! The calls block for a moment (a sound server or a monitor cable answers slowly): keep them off
//! the UI thread.

use std::time::{Duration, Instant};

#[cfg(windows)]
mod com;
pub mod sound;

/// Why a level could not be read or changed.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum LevelError {
    /// The device or this system has no such control.
    #[error("not supported: {0}")]
    Unsupported(&'static str),
    /// There is no such device.
    #[error("no device: {0}")]
    NoDevice(&'static str),
    /// A value outside 0-100, or nothing to change.
    #[error("invalid: {0}")]
    Invalid(&'static str),
    /// The system refused or did not answer. Nothing was changed.
    #[error("failed: {0}")]
    Failed(String),
    /// The change was sent, or a part of it was, and what it did could not be read back.
    #[error("may have changed: {0}")]
    Unconfirmed(String),
}

impl LevelError {
    /// A fixed name for each kind, for hosts that get the fault as text.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported(_) => "levels_unsupported",
            Self::NoDevice(_) => "levels_no_device",
            Self::Invalid(_) => "levels_invalid",
            Self::Failed(_) => "levels_failed",
            Self::Unconfirmed(_) => "levels_unconfirmed",
        }
    }

    /// The same fault, once something may already have been changed.
    fn after_change(self) -> Self {
        match self {
            Self::Unconfirmed(_) => self,
            other => Self::Unconfirmed(other.to_string()),
        }
    }
}

pub type LevelResult<T> = std::result::Result<T, LevelError>;

/// The state before a change, and the state read back after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change<T> {
    pub before: T,
    pub after: T,
}

/// A percentage as hosts send it, any number. Checked before it is converted, so that a fraction
/// is refused and not cut off.
pub fn percent(value: f64) -> LevelResult<u16> {
    if (0.0..=100.0).contains(&value) && value.fract() == 0.0 {
        Ok(value as u16)
    } else {
        Err(LevelError::Invalid("expected a whole number from 0 to 100"))
    }
}

fn check_percent(value: u16) -> LevelResult<()> {
    if value > 100 {
        return Err(LevelError::Invalid("a level is 0-100"));
    }
    Ok(())
}

/// Devices have their own steps, so the value read back may be off by a little.
fn near(now: u16, wanted: u16) -> bool {
    now.abs_diff(wanted) <= 1
}

/// How long a change may take to show in what the system reports.
const SETTLE: Duration = Duration::from_millis(600);

/// Reads every `step` until the change shows. After [`SETTLE`] the last reading is returned as it
/// is: a device with coarse steps never reports the exact value, and the caller gets to see what
/// it became. A reading that fails is tried again until then.
fn settled<T>(
    step: Duration,
    read: impl Fn() -> LevelResult<T>,
    arrived: impl Fn(&T) -> bool,
) -> LevelResult<T> {
    let deadline = Instant::now() + SETTLE;
    loop {
        let now = read();
        if now.as_ref().is_ok_and(&arrived) || Instant::now() >= deadline {
            return now.map_err(LevelError::after_change);
        }
        std::thread::sleep(step);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const STEP: Duration = Duration::from_millis(40);

    #[test]
    fn a_percentage_is_checked_before_it_is_converted() {
        for value in [-1.0, 0.5, 100.1, 101.0, f64::NAN, f64::INFINITY] {
            assert_eq!(percent(value).unwrap_err().code(), "levels_invalid");
        }
        for value in [0, 42, 100] {
            assert_eq!(percent(f64::from(value)), Ok(value));
        }
    }

    #[test]
    fn a_reading_that_never_arrives_is_returned_as_it_is() {
        assert_eq!(settled(STEP, || Ok(47), |_| false), Ok(47));
    }

    #[test]
    fn one_failed_reading_does_not_hide_a_change() {
        let round = Cell::new(0);
        let read = || {
            round.set(round.get() + 1);
            if round.get() == 1 {
                Err(LevelError::Failed("busy".into()))
            } else {
                Ok(47)
            }
        };
        assert_eq!(settled(STEP, read, |now| *now == 47), Ok(47));
    }

    #[test]
    fn a_change_that_cannot_be_read_back_is_not_called_failed() {
        let read = || Err::<u16, _>(LevelError::Failed("gone".into()));
        assert!(matches!(
            settled(STEP, read, |_| true),
            Err(LevelError::Unconfirmed(_))
        ));
    }
}
