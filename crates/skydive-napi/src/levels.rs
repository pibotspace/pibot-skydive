//! Keep device queries and the read after a change on the worker thread.

use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Error, Status, Task};
use napi_derive::napi;
use skydive_core::levels::sound::{self, Output};
use skydive_core::levels::{Change, LevelError};

#[napi(object)]
pub struct SoundOutput {
    pub name: Option<String>,
    pub volume: Option<u32>,
    pub muted: Option<bool>,
}

impl From<Output> for SoundOutput {
    fn from(output: Output) -> Self {
        Self {
            name: output.name,
            volume: output.volume.map(u32::from),
            muted: output.muted,
        }
    }
}

#[napi(object)]
pub struct SoundOutputChange {
    pub before: SoundOutput,
    pub after: SoundOutput,
}

#[napi(object)]
pub struct SoundOutputOptions {
    pub volume: Option<f64>,
    pub muted: Option<bool>,
}

pub(crate) fn error(err: LevelError) -> Error {
    let code = match &err {
        LevelError::Unsupported(_) => "levels_unsupported",
        LevelError::NoDevice(_) => "levels_no_device",
        LevelError::Invalid(_) => "levels_invalid",
        LevelError::Unconfirmed(_) => "levels_unconfirmed",
        _ => "levels_failed",
    };
    Error::new(Status::GenericFailure, format!("{code}: {err}"))
}

// Validate before converting: an integer argument at the JS boundary would lose fractions.
pub(crate) fn percent(value: f64) -> napi::Result<u16> {
    if (0.0..=100.0).contains(&value) && value.fract() == 0.0 {
        Ok(value as u16)
    } else {
        Err(error(LevelError::Invalid(
            "expected a whole number from 0 to 100",
        )))
    }
}

pub struct SoundOutputTask;

impl Task for SoundOutputTask {
    type Output = Output;
    type JsValue = SoundOutput;

    fn compute(&mut self) -> napi::Result<Output> {
        sound::output().map_err(error)
    }

    fn resolve(&mut self, _env: Env, out: Output) -> napi::Result<SoundOutput> {
        Ok(out.into())
    }
}

#[napi]
pub fn sound_output() -> AsyncTask<SoundOutputTask> {
    AsyncTask::new(SoundOutputTask)
}

pub struct SetSoundOutputTask(SoundOutputOptions);

impl Task for SetSoundOutputTask {
    type Output = Change<Output>;
    type JsValue = SoundOutputChange;

    fn compute(&mut self) -> napi::Result<Change<Output>> {
        let volume = self.0.volume.map(percent).transpose()?;
        sound::set_output(volume, self.0.muted).map_err(error)
    }

    fn resolve(&mut self, _env: Env, out: Change<Output>) -> napi::Result<SoundOutputChange> {
        Ok(SoundOutputChange {
            before: out.before.into(),
            after: out.after.into(),
        })
    }
}

#[napi]
pub fn set_sound_output(options: SoundOutputOptions) -> AsyncTask<SetSoundOutputTask> {
    AsyncTask::new(SetSoundOutputTask(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_before_converting() {
        for value in [-1.0, 0.5, 100.1, 101.0, f64::NAN, f64::INFINITY] {
            assert!(percent(value)
                .unwrap_err()
                .reason
                .starts_with("levels_invalid: "));
        }
        for value in [0, 42, 100] {
            assert_eq!(percent(f64::from(value)).unwrap(), value);
        }
    }
}
