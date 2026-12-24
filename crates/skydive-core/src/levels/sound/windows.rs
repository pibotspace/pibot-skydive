//! The endpoint volume is the one the system's own volume control shows.

use std::ptr;

use windows::core::{BSTR, HSTRING};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER, STGM_READ,
};

use super::super::com::{failed, Apartment};
use super::{in_order, LevelError, LevelResult, Output};

fn endpoint(id: Option<&str>) -> LevelResult<(IMMDevice, IAudioEndpointVolume)> {
    // SAFETY: The calling thread has entered COM. The returned interfaces own their
    // references and use the normal activation parameters for an audio endpoint.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER).map_err(failed)?;
        let device = match id {
            Some(id) => enumerator.GetDevice(&HSTRING::from(id)),
            None => enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia),
        }
        .map_err(|err| {
            if err.code() == ERROR_NOT_FOUND.to_hresult() {
                LevelError::NoDevice("no such sound output")
            } else {
                failed(err)
            }
        })?;
        let volume = device
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .map_err(failed)?;
        Ok((device, volume))
    }
}

fn device_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: The property store is read-only. The owned variant and string release
    // their storage after the name has been copied.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = BSTR::try_from(&value).ok()?;
        (!name.is_empty()).then(|| String::from_utf16_lossy(&name))
    }
}

fn device_id(device: &IMMDevice) -> LevelResult<String> {
    // SAFETY: The caller owns the returned string and frees it once, after copying it.
    unsafe {
        let id = device.GetId().map_err(failed)?;
        let copy = id.to_string();
        CoTaskMemFree(Some(id.0.cast_const().cast()));
        copy.map_err(|_| LevelError::Failed("unreadable sound output id".into()))
    }
}

pub(super) fn output(id: Option<&str>) -> LevelResult<Output> {
    let _apartment = Apartment::enter()?;
    let (device, endpoint) = endpoint(id)?;
    // SAFETY: Both getters use the live endpoint in this apartment. Software mixing
    // can supply both controls even when the hardware advertises neither.
    unsafe {
        let scalar = endpoint.GetMasterVolumeLevelScalar().map_err(failed)?;
        Ok(Output {
            id: device_id(&device)?,
            name: device_name(&device),
            volume: Some((scalar.clamp(0.0, 1.0) * 100.0).round() as u16),
            muted: Some(endpoint.GetMute().map_err(failed)?.as_bool()),
        })
    }
}

pub(super) fn set_output(id: &str, volume: Option<u16>, muted: Option<bool>) -> LevelResult<()> {
    let _apartment = Apartment::enter()?;
    let (_device, endpoint) = endpoint(Some(id))?;
    let mute = |value: bool| {
        // SAFETY: The endpoint is live in this apartment. A null event context is allowed.
        unsafe { endpoint.SetMute(value, ptr::null()) }.map_err(failed)
    };
    let set_mute = || mute(true);
    let set_volume = || {
        let scalar = f32::from(volume.unwrap_or(0)) / 100.0;
        // SAFETY: As above, and the scalar is within 0..=1.
        unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, ptr::null()) }.map_err(failed)
    };
    let clear_mute = || mute(false);
    // Keep the endpoint quiet while changing the level in either direction.
    in_order([
        (muted == Some(true)).then_some(&set_mute),
        volume.is_some().then_some(&set_volume),
        (muted == Some(false)).then_some(&clear_mute),
    ])
}
