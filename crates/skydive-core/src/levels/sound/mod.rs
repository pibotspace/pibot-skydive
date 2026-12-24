//! Volume and mute of the default sound output.

use std::time::Duration;

use super::{check_percent, near, settled, Change, LevelError, LevelResult};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod plat;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod plat;
#[cfg(windows)]
#[path = "windows.rs"]
mod plat;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod plat {
    use super::{LevelError, LevelResult, Output};

    const NONE: LevelError = LevelError::Unsupported("no sound control on this system");

    pub(super) fn output(_: Option<&str>) -> LevelResult<Output> {
        Err(NONE)
    }

    pub(super) fn set_output(_: &str, _: Option<u16>, _: Option<bool>) -> LevelResult<()> {
        Err(NONE)
    }
}

/// A sound output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Valid while the output stays connected.
    pub id: String,
    /// The system's name for it, when it tells one.
    pub name: Option<String>,
    /// Percent. `None`: this output has no volume control of its own. Some systems amplify past
    /// 100; such a value is reported as it is and never set here.
    pub volume: Option<u16>,
    /// `None`: this output cannot be muted.
    pub muted: Option<bool>,
}

/// The default sound output as it is now.
pub fn output() -> LevelResult<Output> {
    plat::output(None)
}

/// Changes the volume, the mute state, or both. Volume alone leaves the mute state as it is.
///
/// Both readings and the change itself are of the output that was the default at the start, also
/// when headphones are plugged in meanwhile.
pub fn set_output(volume: Option<u16>, muted: Option<bool>) -> LevelResult<Change<Output>> {
    if volume.is_none() && muted.is_none() {
        return Err(LevelError::Invalid("nothing to change"));
    }
    if let Some(volume) = volume {
        check_percent(volume)?;
    }
    let before = plat::output(None)?;
    // Refused before anything is changed, so a request for both does not happen by half.
    if volume.is_some() && before.volume.is_none() {
        return Err(LevelError::Unsupported("this output has no volume control"));
    }
    if muted.is_some() && before.muted.is_none() {
        return Err(LevelError::Unsupported("this output cannot be muted"));
    }
    plat::set_output(&before.id, volume, muted)?;
    let after = settled(
        Duration::from_millis(40),
        || plat::output(Some(&before.id)),
        |now| arrived(&before, now, volume, muted),
    )?;
    // An output that goes away can end up without its controls instead of failing to answer.
    if (volume.is_some() && after.volume.is_none()) || (muted.is_some() && after.muted.is_none()) {
        return Err(LevelError::Unconfirmed("the sound output is gone".into()));
    }
    Ok(Change { before, after })
}

/// Whether `now` shows the change. The value from before counts only if it is the wanted one: one
/// step up is so near to it that a slow device would otherwise seem to be done.
fn arrived(before: &Output, now: &Output, volume: Option<u16>, muted: Option<bool>) -> bool {
    volume.is_none_or(|v| {
        now.volume == Some(v)
            || now.volume != before.volume && now.volume.is_some_and(|n| near(n, v))
    }) && muted.is_none_or(|m| now.muted == Some(m))
}

/// Runs the steps of one change in order. A fault after the first one leaves a part done.
#[cfg(any(target_os = "macos", windows, target_os = "linux", test))]
fn in_order(steps: [Option<&dyn Fn() -> LevelResult<()>>; 3]) -> LevelResult<()> {
    for (done, step) in steps.into_iter().flatten().enumerate() {
        step().map_err(|err| if done == 0 { err } else { err.after_change() })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_bad_requests_before_touching_a_device() {
        for (volume, muted) in [(None, None), (Some(101), None), (Some(101), Some(true))] {
            assert!(matches!(
                set_output(volume, muted),
                Err(LevelError::Invalid(_))
            ));
        }
    }

    #[test]
    fn the_old_value_is_not_taken_for_the_change() {
        let at = |volume, muted| Output {
            id: "1".into(),
            name: None,
            volume,
            muted,
        };
        let before = at(Some(50), Some(false));
        let seen = |now: Output, volume, muted| arrived(&before, &now, volume, muted);
        assert!(!seen(at(Some(50), Some(false)), Some(51), None));
        assert!(seen(at(Some(51), Some(false)), Some(51), None));
        assert!(seen(at(Some(50), Some(false)), Some(50), None));
        assert!(seen(at(Some(29), Some(false)), Some(30), None));
        assert!(!seen(at(Some(30), Some(false)), Some(30), Some(true)));
        assert!(!seen(at(None, None), Some(30), None));
        assert!(!seen(at(None, None), None, Some(true)));
    }

    #[test]
    fn a_fault_after_the_first_step_says_that_something_may_have_changed() {
        let good = || Ok(());
        let bad = || Err(LevelError::Failed("refused".into()));
        assert_eq!(in_order([Some(&good), None, Some(&good)]), Ok(()));
        assert_eq!(in_order([None, Some(&bad), Some(&good)]), bad());
        assert!(matches!(
            in_order([Some(&good), Some(&bad), None]),
            Err(LevelError::Unconfirmed(_))
        ));
    }
}
