//! COM for the length of one call on a worker thread.

use windows::core::Error;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::{LevelError, LevelResult};

pub(super) fn failed(error: Error) -> LevelError {
    LevelError::Failed(error.to_string())
}

pub(super) struct Apartment;

impl Apartment {
    pub(super) fn enter() -> LevelResult<Option<Self>> {
        // SAFETY: This thread owns the matching guard. An existing apartment of another
        // kind is usable and belongs to the caller, so leave its reference count alone.
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        match status {
            S_OK | S_FALSE => Ok(Some(Self)),
            RPC_E_CHANGED_MODE => Ok(None),
            _ => Err(failed(Error::from_hresult(status))),
        }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Only a successful initialization creates a guard. All interfaces have
        // been dropped on this same thread before the guard leaves the call.
        unsafe { CoUninitialize() };
    }
}
