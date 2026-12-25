//! Keep device queries and the read after a change on the worker thread.

use napi::bindgen_prelude::AsyncTask;
use napi::{Env, Error, Status, Task};
use napi_derive::napi;
use skydive_core::levels::sound::{self, Output};
use skydive_core::levels::{percent, Change, LevelError};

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

fn error(err: LevelError) -> Error {
    Error::new(Status::GenericFailure, format!("{}: {err}", err.code()))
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
        let volume = self.0.volume.map(percent).transpose().map_err(error)?;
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
