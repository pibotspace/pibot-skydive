//! The sound server owns the outputs. Its client library is loaded when it is first used, and
//! PipeWire answers it as well.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::{in_order, LevelError, LevelResult, Output};

const PA_VOLUME_NORM: u32 = 0x10000;
const PA_CONTEXT_NOAUTOSPAWN: c_int = 1;
const PA_CONTEXT_READY: c_int = 4;
const PA_OPERATION_RUNNING: c_int = 0;
const PA_OPERATION_DONE: c_int = 1;
const PA_ERR_NOENTITY: c_int = 5;
const TIMEOUT: Duration = Duration::from_secs(2);

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct ChannelMap {
    channels: u8,
    map: [c_int; 32],
}

#[repr(C)]
struct ChannelVolume {
    channels: u8,
    values: [u32; 32],
}

impl ChannelVolume {
    fn percent(&self) -> u16 {
        let channels = &self.values[..usize::from(self.channels)];
        let loudest = channels.iter().copied().max().unwrap_or(0);
        let norm = u64::from(PA_VOLUME_NORM);
        // Amplification above the normal level is part of the reading.
        let percent = (u64::from(loudest) * 100 + norm / 2) / norm;
        u16::try_from(percent).unwrap_or(u16::MAX)
    }
}

// Only the stable prefix through mute is needed. The server owns the rest of the record.
#[repr(C)]
struct SinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: SampleSpec,
    channel_map: ChannelMap,
    owner_module: u32,
    volume: ChannelVolume,
    mute: c_int,
}

type Handle = *mut c_void;
type InfoCallback = unsafe extern "C" fn(Handle, *const SinkInfo, c_int, Handle);
type SuccessCallback = unsafe extern "C" fn(Handle, c_int, Handle);

fn no_server() -> LevelError {
    LevelError::Unsupported("no sound server")
}

// Keep each symbol next to its C signature. A partial library cannot safely run a call
// because even an early failure needs all the cleanup functions.
macro_rules! pulse_api {
    ($($name:ident: $signature:ty),+ $(,)?) => {
        struct Pulse {
            $($name: $signature,)+
        }

        impl Pulse {
            fn load() -> Option<Self> {
                // SAFETY: All names are terminated. Each non-null address is cast to the
                // matching function type below. The library stays open for the process.
                unsafe {
                    let library = libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if library.is_null() {
                        return None;
                    }
                    Some(Self {
                        $($name: {
                            let name = concat!(stringify!($name), "\0");
                            let symbol = libc::dlsym(library, name.as_ptr().cast());
                            if symbol.is_null() {
                                libc::dlclose(library);
                                return None;
                            }
                            std::mem::transmute::<Handle, $signature>(symbol)
                        },)+
                    })
                }
            }
        }
    };
}

pulse_api! {
    pa_mainloop_new: unsafe extern "C" fn() -> Handle,
    pa_mainloop_get_api: unsafe extern "C" fn(Handle) -> Handle,
    pa_mainloop_iterate: unsafe extern "C" fn(Handle, c_int, *mut c_int) -> c_int,
    pa_mainloop_free: unsafe extern "C" fn(Handle),
    pa_context_new: unsafe extern "C" fn(Handle, *const c_char) -> Handle,
    pa_context_connect: unsafe extern "C" fn(Handle, *const c_char, c_int, *const c_void) -> c_int,
    pa_context_get_state: unsafe extern "C" fn(Handle) -> c_int,
    pa_context_errno: unsafe extern "C" fn(Handle) -> c_int,
    pa_context_disconnect: unsafe extern "C" fn(Handle),
    pa_context_unref: unsafe extern "C" fn(Handle),
    pa_context_get_sink_info_by_name: unsafe extern "C" fn(Handle, *const c_char, InfoCallback, Handle) -> Handle,
    pa_cvolume_scale: unsafe extern "C" fn(*mut ChannelVolume, u32) -> *mut ChannelVolume,
    pa_context_set_sink_volume_by_name: unsafe extern "C" fn(Handle, *const c_char, *const ChannelVolume, SuccessCallback, Handle) -> Handle,
    pa_context_set_sink_mute_by_name: unsafe extern "C" fn(Handle, *const c_char, c_int, SuccessCallback, Handle) -> Handle,
    pa_operation_get_state: unsafe extern "C" fn(Handle) -> c_int,
    pa_operation_cancel: unsafe extern "C" fn(Handle),
    pa_operation_unref: unsafe extern "C" fn(Handle),
}

struct Connection {
    api: &'static Pulse,
    mainloop: Handle,
    context: Handle,
    deadline: Instant,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: The mainloop is owned here. Its context may still be null if creation
        // failed, and all operations have been released before this point.
        unsafe {
            if !self.context.is_null() {
                (self.api.pa_context_disconnect)(self.context);
                (self.api.pa_context_unref)(self.context);
            }
            (self.api.pa_mainloop_free)(self.mainloop);
        }
    }
}

struct Operation<'a> {
    connection: &'a Connection,
    handle: Handle,
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let api = self.connection.api;
        // SAFETY: This is the operation's one owned reference. Cancellation prevents a
        // later iteration from calling back into stack storage after a timeout.
        unsafe {
            if (api.pa_operation_get_state)(self.handle) == PA_OPERATION_RUNNING {
                (api.pa_operation_cancel)(self.handle);
            }
            (api.pa_operation_unref)(self.handle);
        }
    }
}

struct Sink {
    name: CString,
    description: Option<String>,
    volume: ChannelVolume,
    muted: bool,
}

#[derive(Default)]
struct Reply {
    sink: Option<Sink>,
    failed: bool,
}

unsafe extern "C" fn sink_info(_: Handle, info: *const SinkInfo, end: c_int, data: Handle) {
    // SAFETY: sink() supplies an exclusive Reply until the operation is released. A data
    // record and its strings are valid only during this callback, so copy them here.
    unsafe {
        let reply = &mut *data.cast::<Reply>();
        if end != 0 {
            reply.failed = end < 0;
            return;
        }
        if info.is_null() || (*info).name.is_null() {
            return;
        }
        let channels = (*info).volume.channels;
        if !(1..=32).contains(&channels) {
            return;
        }
        // The unused slots of the C array need not have been initialized.
        let mut volume = ChannelVolume {
            channels,
            values: [0; 32],
        };
        ptr::copy_nonoverlapping(
            ptr::addr_of!((*info).volume.values).cast::<u32>(),
            volume.values.as_mut_ptr(),
            usize::from(channels),
        );
        reply.sink = Some(Sink {
            name: CStr::from_ptr((*info).name).to_owned(),
            description: (!(*info).description.is_null()).then(|| {
                CStr::from_ptr((*info).description)
                    .to_string_lossy()
                    .into_owned()
            }),
            volume,
            muted: (*info).mute != 0,
        });
    }
}

unsafe extern "C" fn success(_: Handle, ok: c_int, data: Handle) {
    // SAFETY: change() keeps this bool exclusively available until the operation is released.
    unsafe { *data.cast::<bool>() = ok != 0 };
}

impl Connection {
    fn open() -> LevelResult<Self> {
        static API: OnceLock<Option<Pulse>> = OnceLock::new();
        let deadline = Instant::now() + TIMEOUT;
        let api = API
            .get_or_init(Pulse::load)
            .as_ref()
            .ok_or_else(no_server)?;
        // SAFETY: Each allocation is checked before use. The guard owns the loop as
        // soon as it exists. Null server and spawn arguments use the session defaults.
        unsafe {
            let mainloop = (api.pa_mainloop_new)();
            if mainloop.is_null() {
                return Err(no_server());
            }
            let mut connection = Self {
                api,
                mainloop,
                context: ptr::null_mut(),
                deadline,
            };
            let loop_api = (api.pa_mainloop_get_api)(mainloop);
            if loop_api.is_null() {
                return Err(no_server());
            }
            connection.context = (api.pa_context_new)(loop_api, c"skydive".as_ptr());
            let context = connection.context;
            if context.is_null()
                || (api.pa_context_connect)(
                    context,
                    ptr::null(),
                    PA_CONTEXT_NOAUTOSPAWN,
                    ptr::null(),
                ) < 0
            {
                return Err(no_server());
            }
            loop {
                match (api.pa_context_get_state)(context) {
                    PA_CONTEXT_READY => return Ok(connection),
                    1..=3 => connection.step()?,
                    _ => return Err(no_server()),
                }
            }
        }
    }

    fn check_time(&self) -> LevelResult<()> {
        if Instant::now() >= self.deadline {
            return Err(LevelError::Failed("sound server timed out".into()));
        }
        Ok(())
    }

    fn step(&self) -> LevelResult<()> {
        self.check_time()?;
        // SAFETY: Only this thread drives the loop. No quit status is needed.
        if unsafe { (self.api.pa_mainloop_iterate)(self.mainloop, 0, ptr::null_mut()) } < 0 {
            return Err(no_server());
        }
        std::thread::sleep(
            Duration::from_millis(5).min(self.deadline.saturating_duration_since(Instant::now())),
        );
        Ok(())
    }

    fn failure(&self) -> LevelError {
        // SAFETY: The connection owns the live context throughout both queries.
        unsafe {
            if (self.api.pa_context_get_state)(self.context) != PA_CONTEXT_READY {
                return no_server();
            }
            match (self.api.pa_context_errno)(self.context) {
                PA_ERR_NOENTITY => LevelError::NoDevice("no such sound output"),
                code => LevelError::Failed(format!("sound server returned {code}")),
            }
        }
    }

    fn wait(&self, handle: Handle) -> LevelResult<()> {
        if handle.is_null() {
            return Err(self.failure());
        }
        let operation = Operation {
            connection: self,
            handle,
        };
        loop {
            // SAFETY: The guard owns the handle through the last state query.
            match unsafe { (self.api.pa_operation_get_state)(operation.handle) } {
                PA_OPERATION_RUNNING => self.step()?,
                PA_OPERATION_DONE => return Ok(()),
                _ => return Err(self.failure()),
            }
        }
    }

    fn sink(&self, name: &CStr) -> LevelResult<Sink> {
        self.check_time()?;
        let mut reply = Reply::default();
        // SAFETY: The callback receives a live Reply. wait() cancels any outstanding
        // work and releases the operation before reply can be read or dropped.
        self.wait(unsafe {
            (self.api.pa_context_get_sink_info_by_name)(
                self.context,
                name.as_ptr(),
                sink_info,
                ptr::from_mut(&mut reply).cast(),
            )
        })?;
        if reply.failed {
            return Err(self.failure());
        }
        reply
            .sink
            .ok_or(LevelError::NoDevice("no such sound output"))
    }

    fn change(&self, start: impl FnOnce(Handle) -> Handle) -> LevelResult<()> {
        // Do not dispatch the next change if a previous operation used up the budget.
        self.check_time()?;
        let mut ok = false;
        let handle = start(ptr::from_mut(&mut ok).cast());
        if handle.is_null() {
            return Err(self.failure());
        }
        // From here the request is out, so a missing answer does not mean that nothing changed.
        self.wait(handle).map_err(LevelError::after_change)?;
        if !ok {
            return Err(self.failure());
        }
        Ok(())
    }
}

pub(super) fn output(id: Option<&str>) -> LevelResult<Output> {
    let sink = Connection::open()?.sink(&sink_name(id)?)?;
    let name = sink.name.to_string_lossy().into_owned();
    Ok(Output {
        name: sink.description.or_else(|| Some(name.clone())),
        id: name,
        volume: Some(sink.volume.percent()),
        muted: Some(sink.muted),
    })
}

fn sink_name(id: Option<&str>) -> LevelResult<CString> {
    CString::new(id.unwrap_or("@DEFAULT_SINK@"))
        .map_err(|_| LevelError::NoDevice("no such sound output"))
}

pub(super) fn set_output(id: &str, volume: Option<u16>, muted: Option<bool>) -> LevelResult<()> {
    let connection = Connection::open()?;
    let mut sink = connection.sink(&sink_name(Some(id))?)?;
    let api = connection.api;
    if let Some(value) = volume {
        let target = (u32::from(value) * PA_VOLUME_NORM + 50) / 100;
        // SAFETY: The copied volume has a checked channel count. Scaling in place
        // preserves the balance.
        if unsafe { (api.pa_cvolume_scale)(&mut sink.volume, target) }.is_null() {
            return Err(LevelError::Failed("could not scale sound volume".into()));
        }
    }
    let mute = |value: c_int| {
        // SAFETY: The copied sink name and change's result slot outlive the operation.
        connection.change(|data| unsafe {
            (api.pa_context_set_sink_mute_by_name)(
                connection.context,
                sink.name.as_ptr(),
                value,
                success,
                data,
            )
        })
    };
    let set_mute = || mute(1);
    let set_volume = || {
        // SAFETY: As above, and the scaled record stays live through the callback.
        connection.change(|data| unsafe {
            (api.pa_context_set_sink_volume_by_name)(
                connection.context,
                sink.name.as_ptr(),
                &sink.volume,
                success,
                data,
            )
        })
    };
    let clear_mute = || mute(0);
    // Keep the output quiet while changing the level in either direction.
    in_order([
        (muted == Some(true)).then_some(&set_mute),
        volume.is_some().then_some(&set_volume),
        (muted == Some(false)).then_some(&clear_mute),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn reports_the_loudest_active_channel_even_above_normal() {
        let mut volume = ChannelVolume {
            channels: 2,
            values: [0; 32],
        };
        volume.values[0] = PA_VOLUME_NORM / 2;
        volume.values[1] = PA_VOLUME_NORM * 3 / 2;
        volume.values[2] = PA_VOLUME_NORM * 2;
        assert_eq!(volume.percent(), 150);
        volume.channels = 1;
        assert_eq!(volume.percent(), 50);
    }

    #[test]
    fn sink_prefix_matches_the_c_layout() {
        let pointer = size_of::<*const c_char>();
        assert_eq!(size_of::<SampleSpec>(), 12);
        assert_eq!(size_of::<ChannelMap>(), 132);
        assert_eq!(size_of::<ChannelVolume>(), 132);
        assert_eq!(offset_of!(ChannelVolume, values), 4);
        assert_eq!(offset_of!(SinkInfo, name), 0);
        assert_eq!(offset_of!(SinkInfo, index), pointer);
        assert_eq!(offset_of!(SinkInfo, description), 2 * pointer);
        assert_eq!(offset_of!(SinkInfo, sample_spec), 3 * pointer);
        assert_eq!(offset_of!(SinkInfo, channel_map), 3 * pointer + 12);
        assert_eq!(offset_of!(SinkInfo, owner_module), 3 * pointer + 144);
        assert_eq!(offset_of!(SinkInfo, volume), 3 * pointer + 148);
        assert_eq!(offset_of!(SinkInfo, mute), 3 * pointer + 280);
    }
}
