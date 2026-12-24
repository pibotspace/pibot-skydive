//! Core Audio controls belong to one device. A change stays with the device it began on.

use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

use objc2_core_audio::{
    kAudioDevicePropertyMute, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioObjectUnknown,
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData,
};
use objc2_core_foundation::{CFRetained, CFString};

use super::{in_order, LevelError, LevelResult, Output};

const VIRTUAL_MAIN_VOLUME: u32 = u32::from_be_bytes(*b"vmvc");

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn writable(device: u32, property: &AudioObjectPropertyAddress) -> bool {
    let mut settable = 0;
    let address = NonNull::from(property);
    // SAFETY: Core Audio only reads the address and writes one Boolean during the call.
    unsafe {
        AudioObjectHasProperty(device, address)
            && AudioObjectIsPropertySettable(device, address, NonNull::from(&mut settable)) == 0
            && settable != 0
    }
}

fn check(status: i32) -> LevelResult<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(LevelError::Failed(format!("Core Audio returned {status}")))
    }
}

/// The caller must use the property's exact C type and take ownership of any returned object.
unsafe fn read<T>(device: u32, property: &AudioObjectPropertyAddress) -> LevelResult<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let mut size = size_of::<T>() as u32;
    // SAFETY: The caller matched T to the selector. The buffers live through this synchronous call.
    check(unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(property),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    })?;
    if size != size_of::<T>() as u32 {
        return Err(LevelError::Failed("unexpected audio property size".into()));
    }
    // SAFETY: Core Audio succeeded and reported a complete value of the requested type.
    Ok(unsafe { value.assume_init() })
}

fn write<T>(device: u32, property: &AudioObjectPropertyAddress, value: T) -> LevelResult<()> {
    // SAFETY: The only values passed here are the scalar f32 and u32 controls below.
    // Core Audio reads exactly the supplied bytes before returning.
    check(unsafe {
        AudioObjectSetPropertyData(
            device,
            NonNull::from(property),
            0,
            ptr::null(),
            size_of::<T>() as u32,
            NonNull::from(&value).cast(),
        )
    })
}

fn default_device() -> LevelResult<u32> {
    let property = address(
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
    );
    // SAFETY: The default device property returns one AudioObjectID.
    let device = unsafe { read::<u32>(kAudioObjectSystemObject as u32, &property) }?;
    if device == kAudioObjectUnknown {
        return Err(LevelError::NoDevice("no default sound output"));
    }
    Ok(device)
}

fn device_name(device: u32) -> Option<String> {
    let property = address(kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal);
    // SAFETY: The name is a CFString returned under the create rule. The retained wrapper
    // releases the caller's reference once the name has been copied.
    unsafe {
        let name = read::<*mut CFString>(device, &property).ok()?;
        Some(CFRetained::from_raw(NonNull::new(name)?).to_string())
    }
}

fn percent(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * 100.0).round() as u16
}

fn device(id: &str) -> LevelResult<u32> {
    id.parse()
        .map_err(|_| LevelError::NoDevice("no such sound output"))
}

pub(super) fn output(id: Option<&str>) -> LevelResult<Output> {
    let device = id.map_or_else(default_device, device)?;
    let volume = address(VIRTUAL_MAIN_VOLUME, kAudioObjectPropertyScopeOutput);
    let mute = address(kAudioDevicePropertyMute, kAudioObjectPropertyScopeOutput);
    // SAFETY: Virtual main volume is a Float32 and mute is a UInt32.
    unsafe {
        Ok(Output {
            id: device.to_string(),
            name: device_name(device),
            volume: writable(device, &volume)
                .then(|| read::<f32>(device, &volume).map(percent))
                .transpose()?,
            muted: writable(device, &mute)
                .then(|| read::<u32>(device, &mute).map(|v| v != 0))
                .transpose()?,
        })
    }
}

pub(super) fn set_output(id: &str, volume: Option<u16>, muted: Option<bool>) -> LevelResult<()> {
    let device = device(id)?;
    let level = address(VIRTUAL_MAIN_VOLUME, kAudioObjectPropertyScopeOutput);
    let mute = address(kAudioDevicePropertyMute, kAudioObjectPropertyScopeOutput);
    // The caller has just seen both controls, so one that is missing now went with its device.
    if (volume.is_some() && !writable(device, &level))
        || (muted.is_some() && !writable(device, &mute))
    {
        return Err(LevelError::NoDevice("the sound output is gone"));
    }
    let set_mute = || write(device, &mute, 1_u32);
    let set_volume = || write(device, &level, f32::from(volume.unwrap_or(0)) / 100.0);
    let clear_mute = || write(device, &mute, 0_u32);
    // Keep the device quiet while changing the level in either direction.
    in_order([
        (muted == Some(true)).then_some(&set_mute),
        volume.is_some().then_some(&set_volume),
        (muted == Some(false)).then_some(&clear_mute),
    ])
}
