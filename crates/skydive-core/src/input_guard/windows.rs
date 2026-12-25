//! Windows physical-input listener, tagged injector and safety probe.
//!
//! - Listener: `WH_MOUSE_LL` / `WH_KEYBOARD_LL` on a dedicated thread with its own message loop.
//!   Only `dwExtraInfo == INJECT_MAGIC` counts as ours; `LLMHF_INJECTED` from anyone else
//!   (remote desktop, on-screen keyboards, AutoHotkey) still means a person is acting.
//! - Coordinates are **physical pixels of the virtual desktop**. Threads that inject or hit-test
//!   switch to per-monitor DPI awareness v2 first, so Windows neither rescales nor virtualises
//!   them whatever the host process declared.
//! - Windows removes a low-level hook whose callback times out (`LowLevelHooksTimeout`)
//!   without telling the process, and the guard would go blind. Every event we inject is
//!   tagged, so the hook must see each one: a watchdog compares tagged events sent with tagged
//!   events seen, per hook, and when the hook has fallen behind and made no progress for
//!   [`HOOK_STALL_LIMIT`] it trips the fuse with `GuardLost` and reinstalls both hooks.
//!   Pointer moves are not counted: a move to where the cursor already is never reaches the
//!   hook (measured), so buttons, wheel and keys carry the check.
//! - `SendInput` into a window of an elevated process is dropped silently by UIPI (neither the
//!   return value nor `GetLastError` says so), so the injector checks the target first and fails
//!   loudly instead.

use std::cell::RefCell;
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_INVALID_WINDOW_HANDLE, ERROR_SUCCESS,
    ERROR_TIMEOUT, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken, WaitForInputIdle,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD,
    INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE,
    VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LBUTTON, VK_LEFT, VK_LWIN,
    VK_MBUTTON, VK_MENU, VK_NEXT, VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE,
    VK_TAB, VK_UP, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetAncestor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetMessageW,
    GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WindowFromPoint, GA_ROOT, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GW_HWNDNEXT, GW_OWNER,
    HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
    PM_NOREMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WS_CAPTION, WS_EX_TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_NORMAL, WM_IME_CONTROL, WM_NULL,
};

use super::arbiter::{Arbiter, RawEvent, RawKind, Verdict};
use super::background_logic::stands_alone;
use super::fuse::TripReason;
use super::{
    Action, Fuse, Injector, Modifiers, MouseButton, OwnInput, Point, SafetyProbe, INJECT_MAGIC,
};
use crate::{Error, Result};

#[path = "windows_background.rs"]
pub mod background;
pub use background::{
    background_windows, borrow_foreground, returning_foreground, BackgroundInjector, BorrowReport,
    WindowInfo,
};

/// How long [`InputListener::start`] waits for the hook thread to come up.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// `WHEEL_DELTA`: one notch of a mouse wheel.
const WHEEL_DELTA: i32 = 120;
/// The longest a busy app may take to work through a click before the foreground goes back.
const TAKEN_WITHIN: Duration = Duration::from_millis(1000);
/// A window that is about to lose the front loses it within this time after a press (measured).
const FRONT_WATCH: Duration = Duration::from_millis(40);
/// The longest single wait for an answer, so that a person who comes is noticed soon.
const ANSWER_STEP: Duration = Duration::from_millis(50);
/// How long the pointer may take to be where it was sent.
const POINTER_WITHIN: Duration = Duration::from_millis(100);
/// A hook that has not seen our tagged events for this long is considered removed.
pub const HOOK_STALL_LIMIT: Duration = Duration::from_millis(500);
/// How often the watchdog compares sent and seen events.
const WATCHDOG_PERIOD: Duration = Duration::from_millis(50);
/// Thread message asking the hook thread to reinstall its hooks.
const WM_REHOOK: u32 = WM_APP + 1;
/// Thread message dropping the hooks without telling the watchdog (tests only).
const WM_DROP_HOOKS: u32 = WM_APP + 2;

/// Tagged events sent by any injector of this process and seen by the hooks, per hook. Process
/// wide, because the injector and the listener are separate objects.
struct HookTally {
    sent: AtomicU64,
    seen: AtomicU64,
}

static MOUSE_TALLY: HookTally = HookTally {
    sent: AtomicU64::new(0),
    seen: AtomicU64::new(0),
};
static KEY_TALLY: HookTally = HookTally {
    sent: AtomicU64::new(0),
    seen: AtomicU64::new(0),
};
/// Milliseconds a hook callback sleeps before returning (tests only: makes Windows remove the
/// hook for real).
static STALL_HOOK_MS: AtomicU64 = AtomicU64::new(0);

impl HookTally {
    /// Counts one tagged event seen by the hook, never past what was sent: a tagged event that
    /// did not come through an injector of ours must not hide a later shortfall.
    fn note_seen(&self) {
        let sent = self.sent.load(Ordering::Acquire);
        let mut seen = self.seen.load(Ordering::Acquire);
        while seen < sent {
            match self.seen.compare_exchange_weak(
                seen,
                seen + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(now) => seen = now,
            }
        }
    }

    /// Forgets the difference, e.g. after the hooks were (re)installed.
    fn sync(&self) {
        self.seen
            .store(self.sent.load(Ordering::Acquire), Ordering::Release);
    }
}

/// Waits until the hooks have seen every tagged event sent so far, or `within` passes; returns
/// whether they caught up. Windows passes each injected event through the low-level hooks
/// before it routes the event to the front window's thread, so an event the hooks have not
/// seen yet still goes to whichever window is in front when they let it through.
pub(crate) fn wait_hooks_caught_up(within: Duration) -> bool {
    let started = Instant::now();
    loop {
        let caught = [&MOUSE_TALLY, &KEY_TALLY]
            .iter()
            .all(|t| t.seen.load(Ordering::Acquire) >= t.sent.load(Ordering::Acquire));
        if caught {
            return true;
        }
        if started.elapsed() >= within {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until app `pid` has taken in the input in its queue (it waits for more with none
/// pending), at most `within_ms`.
pub(crate) fn wait_input_idle(pid: i32, within_ms: u32) {
    let Ok(pid) = u32::try_from(pid) else { return };
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    if let Ok(process) = unsafe { OpenProcess(access, false, pid) } {
        let _ = unsafe { WaitForInputIdle(process, within_ms) };
        let _ = unsafe { CloseHandle(process) };
    }
}

/// Tagged key events sent so far by any injector of this process.
pub(crate) fn keys_sent() -> u64 {
    KEY_TALLY.sent.load(Ordering::Acquire)
}

/// Tracks one hook's progress for the watchdog.
#[derive(Default)]
pub(crate) struct StallCheck {
    /// When the hook was first seen behind, and how far it had got then.
    behind_since: Option<(Instant, u64)>,
}

impl StallCheck {
    /// Whether the hook has been behind without progress for longer than `limit`.
    pub(crate) fn stalled(&mut self, sent: u64, seen: u64, now: Instant, limit: Duration) -> bool {
        if seen >= sent {
            self.behind_since = None;
            return false;
        }
        match self.behind_since {
            Some((since, at)) if at == seen => now.duration_since(since) > limit,
            _ => {
                self.behind_since = Some((now, seen));
                false
            }
        }
    }
}

/// Windows has no permission for low-level hooks; kept for parity with macOS.
pub fn listen_permission_granted() -> bool {
    true
}

/// Windows has no permission for `SendInput`; kept for parity with macOS.
pub fn post_permission_granted() -> bool {
    true
}

fn per_monitor_dpi() {
    // Per thread and idempotent; the old context is irrelevant to these worker threads.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

// ---------------------------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Counters {
    started: Instant,
    events: AtomicU64,
    self_injected: AtomicU64,
    /// Events other software injected (`LLMHF_INJECTED` / `LLKHF_INJECTED` without our tag);
    /// diagnostics only, they still count as human.
    foreign_injected: AtomicU64,
    /// Milliseconds after `started` of the last human input past the jitter threshold, plus
    /// one; 0 means none yet.
    last_human_ms: AtomicU64,
    /// Times the watchdog found a hook removed and reinstalled both.
    rehooked: AtomicU64,
    /// Human button presses so far, and the screen point of the last one (x high, y low), for
    /// [`ClickWatch`]. The point is written before the count.
    clicks: AtomicU32,
    click_at: AtomicU64,
}

impl Counters {
    fn human_idle(&self) -> Option<Duration> {
        match self.last_human_ms.load(Ordering::Relaxed) {
            0 => None,
            stamp => {
                let at = Duration::from_millis(stamp - 1);
                Some(self.started.elapsed().saturating_sub(at))
            }
        }
    }
}

/// Which window the person last pressed a mouse button in, for the background fuse: a press
/// into the window a background batch works on stops it. The hook only records the point;
/// the window under it is looked up when asked, outside the hook.
#[derive(Debug, Clone)]
pub struct ClickWatch(Arc<Counters>);

impl ClickWatch {
    /// Time since the last human input; `None` when there was none.
    pub fn human_idle(&self) -> Option<Duration> {
        self.0.human_idle()
    }

    /// The number of human presses so far and the top-level window (as a window id) under the
    /// last one; 0 when none.
    pub fn last(&self) -> (u32, u32) {
        let count = self.0.clicks.load(Ordering::Acquire);
        if count == 0 {
            return (0, 0);
        }
        let v = self.0.click_at.load(Ordering::Acquire);
        let p = POINT {
            x: (v >> 32) as u32 as i32,
            y: v as u32 as i32,
        };
        per_monitor_dpi();
        let hit = unsafe { WindowFromPoint(p) };
        let root = unsafe { GetAncestor(hit, GA_ROOT) };
        let root = if root.is_invalid() { hit } else { root };
        (count, root.0 as usize as u32)
    }
}

/// Low-level mouse and keyboard hooks feeding an [`Arbiter`]; dropping it stops them and trips
/// the fuse, because nothing guards injection any more.
#[derive(Debug)]
pub struct InputListener {
    thread_id: u32,
    counters: Arc<Counters>,
    own_input: OwnInput,
    thread: Option<JoinHandle<()>>,
    watchdog_stop: Arc<AtomicBool>,
    watchdog: Option<JoinHandle<()>>,
}

struct HookState {
    arbiter: Arbiter,
    counters: Arc<Counters>,
    last_pt: Option<POINT>,
}

thread_local! {
    // Low-level hook procedures run on the thread that installed them, inside its message
    // loop, so per-thread state needs no locking.
    static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

impl InputListener {
    /// Installs the hooks on a new thread. Fails when either hook cannot be installed.
    pub fn start(arbiter: Arbiter) -> Result<Self> {
        let counters = Arc::new(Counters {
            started: Instant::now(),
            events: AtomicU64::new(0),
            self_injected: AtomicU64::new(0),
            foreign_injected: AtomicU64::new(0),
            last_human_ms: AtomicU64::new(0),
            rehooked: AtomicU64::new(0),
            clicks: AtomicU32::new(0),
            click_at: AtomicU64::new(0),
        });
        let fuse = arbiter.fuse().clone();
        let own_input = arbiter.own_input().clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32>>(1);
        let thread = thread::Builder::new()
            .name("skydive-input-hook".to_string())
            .spawn({
                let counters = Arc::clone(&counters);
                move || run_hook_thread(arbiter, counters, ready_tx)
            })
            .map_err(|e| Error::ListenerFailed(format!("spawn hook thread: {e}")))?;
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(thread_id)) => {
                let watchdog_stop = Arc::new(AtomicBool::new(false));
                let watchdog = thread::Builder::new()
                    .name("skydive-hook-watchdog".to_string())
                    .spawn({
                        let stop = Arc::clone(&watchdog_stop);
                        let counters = Arc::clone(&counters);
                        move || run_watchdog(thread_id, fuse, counters, stop)
                    });
                let mut listener = Self {
                    thread_id,
                    counters,
                    own_input,
                    thread: Some(thread),
                    watchdog_stop,
                    watchdog: None,
                };
                match watchdog {
                    Ok(w) => {
                        listener.watchdog = Some(w);
                        Ok(listener)
                    }
                    Err(e) => {
                        listener.shutdown();
                        Err(Error::ListenerFailed(format!("spawn hook watchdog: {e}")))
                    }
                }
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(Error::ListenerFailed(
                "hook thread did not start".to_string(),
            )),
        }
    }

    pub fn events_seen(&self) -> u64 {
        self.counters.events.load(Ordering::Relaxed)
    }

    /// Which window the person last clicked (see [`ClickWatch`]).
    pub fn click_watch(&self) -> ClickWatch {
        ClickWatch(Arc::clone(&self.counters))
    }

    pub fn self_injected_seen(&self) -> u64 {
        self.counters.self_injected.load(Ordering::Relaxed)
    }

    /// The host's steps that another program carries out (see [`OwnInput`]).
    pub fn own_input(&self) -> OwnInput {
        self.own_input.clone()
    }

    /// Events injected by other software; they were treated as human input.
    pub fn foreign_injected_seen(&self) -> u64 {
        self.counters.foreign_injected.load(Ordering::Relaxed)
    }

    /// Time since the last human input past the jitter threshold, if any.
    pub fn human_idle(&self) -> Option<Duration> {
        self.counters.human_idle()
    }

    /// Times the watchdog found a hook removed by the system and reinstalled the hooks (each
    /// time the fuse tripped with `GuardLost`).
    pub fn reenable_count(&self) -> u64 {
        self.counters.rehooked.load(Ordering::Relaxed)
    }

    /// Tagged events (mouse sent, mouse seen, keyboard sent, keyboard seen) as the watchdog
    /// counts them. Diagnostics and tests only.
    #[doc(hidden)]
    pub fn hook_tallies() -> (u64, u64, u64, u64) {
        let load = |a: &AtomicU64| a.load(Ordering::Acquire);
        (
            load(&MOUSE_TALLY.sent),
            load(&MOUSE_TALLY.seen),
            load(&KEY_TALLY.sent),
            load(&KEY_TALLY.seen),
        )
    }

    /// Removes the hooks behind the watchdog's back, as Windows does with a hook that timed
    /// out. Tests only.
    #[doc(hidden)]
    pub fn simulate_hook_removal(&self) {
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_DROP_HOOKS, WPARAM(0), LPARAM(0)) };
    }

    /// Makes the next hook callbacks sleep `ms` before returning, so Windows removes the hook
    /// for real (`LowLevelHooksTimeout`). Tests only; 0 turns it off.
    #[doc(hidden)]
    pub fn stall_hook_callbacks(ms: u64) {
        STALL_HOOK_MS.store(ms, Ordering::Release);
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.watchdog_stop.store(true, Ordering::Release);
        if let Some(w) = self.watchdog.take() {
            let _ = w.join();
        }
        if let Some(thread) = self.thread.take() {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            let _ = thread.join();
        }
    }
}

impl Drop for InputListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_hook_thread(
    arbiter: Arbiter,
    counters: Arc<Counters>,
    ready: mpsc::SyncSender<Result<u32>>,
) {
    let fuse = arbiter.fuse().clone();
    per_monitor_dpi();
    let mut msg = MSG::default();
    // Creates this thread's message queue so PostThreadMessageW(WM_QUIT) cannot be lost.
    let _ = unsafe { PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE) };
    HOOK.with(|h| {
        *h.borrow_mut() = Some(HookState {
            arbiter,
            counters,
            last_pt: None,
        })
    });
    let (mut mouse, mut keyboard) = match install_hooks() {
        Ok(h) => h,
        Err(err) => {
            HOOK.with(|h| h.borrow_mut().take());
            let _ = ready.send(Err(Error::ListenerFailed(format!(
                "SetWindowsHookExW: {err}"
            ))));
            return;
        }
    };
    MOUSE_TALLY.sync();
    KEY_TALLY.sync();
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    // GetMessageW returns 0 on WM_QUIT and -1 on error; hooks are serviced inside it.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        match msg.message {
            WM_REHOOK => {
                unhook(mouse);
                unhook(keyboard);
                match install_hooks() {
                    Ok((m, k)) => {
                        mouse = m;
                        keyboard = k;
                        MOUSE_TALLY.sync();
                        KEY_TALLY.sync();
                    }
                    // Cannot guard any more: leave the loop, which trips the fuse.
                    Err(_) => {
                        mouse = HHOOK::default();
                        keyboard = HHOOK::default();
                        break;
                    }
                }
            }
            WM_DROP_HOOKS => {
                unhook(mouse);
                unhook(keyboard);
                mouse = HHOOK::default();
                keyboard = HHOOK::default();
            }
            _ => {}
        }
    }

    unhook(mouse);
    unhook(keyboard);
    HOOK.with(|h| h.borrow_mut().take());
    // No guard is running any more: never let injection continue unguarded.
    fuse.trip(TripReason::HostStop);
}

fn install_hooks() -> std::result::Result<(HHOOK, HHOOK), String> {
    let module = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
    let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
    match (mouse, keyboard) {
        (Ok(m), Ok(k)) => Ok((m, k)),
        (m, k) => {
            let err = m.as_ref().err().or(k.as_ref().err()).map(|e| e.to_string());
            for h in [m, k].into_iter().flatten() {
                unhook(h);
            }
            Err(err.unwrap_or_default())
        }
    }
}

fn unhook(h: HHOOK) {
    if !h.is_invalid() {
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
}

/// Trips the fuse and asks the hook thread to reinstall the hooks when a hook stopped seeing
/// our tagged events.
fn run_watchdog(hook_thread: u32, fuse: Fuse, counters: Arc<Counters>, stop: Arc<AtomicBool>) {
    let mut mouse = StallCheck::default();
    let mut keyboard = StallCheck::default();
    while !stop.load(Ordering::Acquire) {
        thread::sleep(WATCHDOG_PERIOD);
        let now = Instant::now();
        let lost = [(&MOUSE_TALLY, &mut mouse), (&KEY_TALLY, &mut keyboard)]
            .into_iter()
            .fold(false, |lost, (tally, check)| {
                let sent = tally.sent.load(Ordering::Acquire);
                let seen = tally.seen.load(Ordering::Acquire);
                check.stalled(sent, seen, now, HOOK_STALL_LIMIT) || lost
            });
        if lost {
            fuse.trip(TripReason::GuardLost);
            counters.rehooked.fetch_add(1, Ordering::Relaxed);
            mouse = StallCheck::default();
            keyboard = StallCheck::default();
            // The hook thread syncs the tallies once the new hooks are in.
            let _ = unsafe { PostThreadMessageW(hook_thread, WM_REHOOK, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Test hook: sleep in the callback so Windows times the hook out.
fn maybe_stall() {
    let ms = STALL_HOOK_MS.load(Ordering::Acquire);
    if ms > 0 {
        thread::sleep(Duration::from_millis(ms));
    }
}

/// Feeds one event to the arbiter; never unwinds into Windows.
fn observe(kind: RawKind, tag: i64, injected_flag: bool) {
    HOOK.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return;
        };
        let Some(state) = slot.as_mut() else {
            return;
        };
        let counters = Arc::clone(&state.counters);
        let tag = state.arbiter.tag_of(tag, injected_flag, Instant::now());
        counters.events.fetch_add(1, Ordering::Relaxed);
        if injected_flag && tag != INJECT_MAGIC {
            counters.foreign_injected.fetch_add(1, Ordering::Relaxed);
        }
        let raw = RawEvent {
            kind,
            tag,
            at: counters.started.elapsed(),
        };
        match catch_unwind(AssertUnwindSafe(|| state.arbiter.on_event(&raw))) {
            Ok(Verdict::SelfInjected) => {
                counters.self_injected.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Verdict::Takeover) => {
                let ms = u64::try_from(raw.at.as_millis()).unwrap_or(u64::MAX - 1);
                counters.last_human_ms.store(ms + 1, Ordering::Relaxed);
            }
            Ok(Verdict::BelowJitter) => {}
            // Fail safe: stop the agent rather than keep injecting without a guard.
            Err(_) => {
                state.arbiter.fuse().trip(TripReason::HostStop);
            }
        }
    });
}

/// Whether the event belongs to a step that another program carries out for the host.
fn own_step(injected_flag: bool) -> bool {
    HOOK.with(|cell| {
        cell.try_borrow().is_ok_and(|slot| {
            slot.as_ref()
                .is_some_and(|s| s.arbiter.own_input().covers(Instant::now(), injected_flag))
        })
    })
}

/// Records a human button press at `pt` for [`ClickWatch`].
fn note_click(pt: POINT) {
    HOOK.with(|cell| {
        let Ok(slot) = cell.try_borrow() else {
            return;
        };
        let Some(state) = slot.as_ref() else {
            return;
        };
        let packed = (u64::from(pt.x as u32) << 32) | u64::from(pt.y as u32);
        state.counters.click_at.store(packed, Ordering::Release);
        state.counters.clicks.fetch_add(1, Ordering::AcqRel);
    });
}

/// Pointer delta since the last observed position, updating it.
fn pointer_delta(pt: POINT) -> (f64, f64) {
    HOOK.with(|cell| {
        let Ok(mut slot) = cell.try_borrow_mut() else {
            return (0.0, 0.0);
        };
        let Some(state) = slot.as_mut() else {
            return (0.0, 0.0);
        };
        let delta = state
            .last_pt
            .map(|p| (f64::from(pt.x - p.x), f64::from(pt.y - p.y)))
            .unwrap_or((0.0, 0.0));
        state.last_pt = Some(pt);
        delta
    })
}

pub(crate) fn mouse_kind(msg: u32, dx: f64, dy: f64) -> Option<RawKind> {
    match msg {
        WM_MOUSEMOVE => Some(RawKind::MouseMove { dx, dy }),
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => Some(RawKind::Button),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(RawKind::Scroll),
        _ => None,
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT valid during the call.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let (dx, dy) = if msg == WM_MOUSEMOVE {
            pointer_delta(info.pt)
        } else {
            (0.0, 0.0)
        };
        if info.dwExtraInfo as i64 == INJECT_MAGIC && msg != WM_MOUSEMOVE {
            MOUSE_TALLY.note_seen();
        }
        if info.dwExtraInfo as i64 != INJECT_MAGIC
            && !own_step(info.flags & LLMHF_INJECTED != 0)
            && matches!(
                msg,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            )
        {
            note_click(info.pt);
        }
        maybe_stall();
        if let Some(kind) = mouse_kind(msg, dx, dy) {
            observe(
                kind,
                info.dwExtraInfo as i64,
                info.flags & LLMHF_INJECTED != 0,
            );
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT valid during the call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if info.dwExtraInfo as i64 == INJECT_MAGIC {
            KEY_TALLY.note_seen();
        }
        maybe_stall();
        if matches!(
            wparam.0 as u32,
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
        ) {
            observe(
                RawKind::Key,
                info.dwExtraInfo as i64,
                info.flags.contains(LLKHF_INJECTED),
            );
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

// ---------------------------------------------------------------------------------------------
// Injector
// ---------------------------------------------------------------------------------------------

/// Timing of injected events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pacing {
    pub between_events: Duration,
    /// Pause between the clicks of a double click (below the system double-click time).
    pub between_clicks: Duration,
    pub drag_steps: u32,
    /// Pause with the button still held at a drag's end, before the release (see the macOS
    /// injector: Chromium left a range thumb short when the release came right behind the
    /// last move).
    pub before_release: Duration,
    /// Pause after pressing and before releasing the modifiers of a shortcut. Apps that read
    /// the keyboard state when they get round to the key (the XAML Notepad) otherwise see the
    /// key after the modifier is already up: measured Ctrl+A arriving as a plain "a".
    pub modifier_settle: Duration,
    /// Pause after a shortcut, Enter or Tab: it usually starts a command in the app (select all,
    /// copy, new paragraph), and keys typed right after it raced that (measured: "skydive" as
    /// "ksydive" after Ctrl+A).
    pub after_shortcut: Duration,
    /// UTF-16 units per SendInput while typing (a surrogate pair always goes whole). The XAML
    /// Notepad dropped and reordered characters from batches of 20 and of 4.
    pub type_chunk: usize,
    /// Wait after closing the target's IME before the first key, and before opening it again
    /// so keys still queued in the target are handled with it closed (see `ImeClosed`).
    pub ime_settle: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            between_events: Duration::from_millis(4),
            between_clicks: Duration::from_millis(40),
            drag_steps: 12,
            before_release: Duration::from_millis(40),
            modifier_settle: Duration::from_millis(15),
            after_shortcut: Duration::from_millis(50),
            type_chunk: 1,
            ime_settle: Duration::from_millis(100),
        }
    }
}

/// How long an app may take to answer after a character, before the text goes on without asking.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
/// How long all the answers of a batch may take together, and what every character adds to that.
/// The host gives a batch 15 s and 8 ms a character, of which the typing itself takes up to 7.
const ALL_ANSWERS_WITHIN: Duration = Duration::from_secs(8);
const FOR_A_CHARACTER: Duration = Duration::from_millis(1);
/// One question; short, so that a stop is seen between two of them.
const ONE_QUESTION: Duration = Duration::from_millis(50);
/// An answer that took longer than this came from an app that was at work.
const AT_ONCE: Duration = Duration::from_millis(2);
/// Answers wanted after a character. An app takes a question before the keys that wait for it, and
/// a character is up to three messages (key down, character, key up), so one answer is too few.
const ANSWERS: u32 = 4;

/// The window that has the keyboard: the one with the focus, else the one in front. In a packaged
/// app they belong to different programs, and only the first is the one that takes the text.
fn keyboard_window() -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    match unsafe { GetGUIThreadInfo(0, &mut info) } {
        Ok(()) if !info.hwndFocus.is_invalid() => info.hwndFocus,
        _ => unsafe { GetForegroundWindow() },
    }
}

/// Waits until `window` has dealt with what was sent, by asking it the message that does nothing.
/// A character that is only sent goes to whatever window has the keyboard by the time the app gets
/// round to it: a window that the app itself opens for one character would take the next ones.
/// While it opens that window it does not answer. The person's keys are not touched by this. False
/// when the window refuses the question or takes longer than `within`; `stopped` ends the wait early.
fn has_answered(mut window: HWND, within: Duration, stopped: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    let mut wanted = ANSWERS;
    let mut at_work = false;
    while wanted > 0 {
        if stopped() {
            return true;
        }
        if start.elapsed() >= within {
            return false;
        }
        let asked = Instant::now();
        let answer = unsafe {
            // A time-out does not always set an error; an older one must not be read for it.
            SetLastError(ERROR_SUCCESS);
            SendMessageTimeoutW(
                window,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ONE_QUESTION.as_millis() as u32,
                None,
            )
        };
        if answer.0 != 0 {
            wanted -= 1;
        } else {
            let error = unsafe { GetLastError() };
            if error == ERROR_INVALID_WINDOW_HANDLE {
                // It is gone, perhaps because the app is opening another one: ask what is there.
                window = keyboard_window();
                if window.is_invalid() {
                    return true;
                }
                wanted = ANSWERS;
            } else if error != ERROR_TIMEOUT && error != ERROR_SUCCESS {
                return false;
            }
        }
        if !at_work && (answer.0 == 0 || asked.elapsed() > AT_ONCE) {
            // It was at work, perhaps on a window that is not in front yet: ask anew, once.
            at_work = true;
            wanted = ANSWERS;
        }
        if at_work {
            thread::sleep(Duration::from_millis(1));
        }
    }
    true
}

/// Injects actions with `SendInput`, every event tagged with [`INJECT_MAGIC`].
#[derive(Debug)]
pub struct WinInjector {
    fuse: Fuse,
    pacing: Pacing,
    /// The target window (as an integer) whose IME is closed for the current batch.
    ime: Option<(isize, ImeClosed)>,
    /// See [`Self::typing_into`].
    only: Option<isize>,
    /// See [`Self::borrowing`].
    borrowed: Option<isize>,
    /// The app was too slow to answer: the rest of the batch goes on without asking.
    unasked: bool,
    /// What the answers of the batch have taken so far, and what they may take.
    waited: Duration,
    may_wait: Duration,
}

impl WinInjector {
    pub fn new(fuse: Fuse) -> Self {
        Self::with_pacing(fuse, Pacing::default())
    }

    pub fn with_pacing(fuse: Fuse, pacing: Pacing) -> Self {
        Self {
            fuse,
            pacing,
            ime: None,
            only: None,
            borrowed: None,
            unasked: false,
            waited: Duration::ZERO,
            may_wait: ALL_ANSWERS_WITHIN,
        }
    }

    /// Text goes only into `window`, a top-level window: it, or a window it owns, must be in front
    /// already and stay there. For a text whose start somebody else has typed: with only the app
    /// compared, the rest could end up in another window of the app. After every character the app is
    /// asked for an answer before the next one goes out; one that is too slow is typed into all the
    /// same, and [`Injector::note`] says so.
    pub fn typing_into(mut self, window: u32) -> Self {
        self.only = Some(window as i32 as isize);
        self
    }

    /// For a batch that has borrowed the foreground for `window`: presses only while that window
    /// is in front and under the pointer, and gives the app time to work through each press before
    /// the foreground goes back.
    pub fn borrowing(mut self, window: u32) -> Self {
        self.borrowed = Some(window as i32 as isize);
        self
    }

    /// With a borrowed foreground: what would get a press now, when it may have one. The pointer
    /// must have arrived at `at`, no button may be held, and the borrowed window, or a menu of its
    /// app, must be in front and under the pointer: Windows may name no window in front, or
    /// another one, although the borrow brought ours forward, and a press sent then was lost
    /// (measured). A dialog or another window that has come over the point gets nothing.
    fn aim(&self, at: Point) -> Result<Option<Aimed>> {
        let Some(borrowed) = self.borrowed else {
            return Ok(None);
        };
        let window = HWND(borrowed as *mut core::ffi::c_void);
        let to = to_point(at);
        // Where the pointer really is: that is where the press goes.
        let pointer = || {
            let mut now = POINT::default();
            (unsafe { GetCursorPos(&mut now) }.is_ok()
                && (now.x - to.x).abs() <= 2
                && (now.y - to.y).abs() <= 2
                && !button_held())
            .then_some(now)
        };
        let arriving = Instant::now();
        while pointer().is_none() && arriving.elapsed() < POINTER_WITHIN && !self.tripped() {
            thread::sleep(Duration::from_millis(1));
        }
        let ours = |h: HWND| {
            h == window
                || window_pid(h).is_some()
                    && window_pid(h) == window_pid(window)
                    && unsafe { GetWindowLongW(h, GWL_STYLE) } as u32 & WS_CAPTION.0 != WS_CAPTION.0
        };
        // An app that holds the mouse gets the press wherever the pointer is.
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let free = unsafe { GetGUIThreadInfo(0, &mut info) }.is_ok()
            && (info.hwndCapture.is_invalid() || ours(root_of(info.hwndCapture)));
        let front = unsafe { GetForegroundWindow() };
        pointer()
            .and_then(|now| Some((now, recipient(now)?)))
            .filter(|&(_, top)| free && ours(top) && (front == top || belongs_to(front, window)))
            .map(|(now, top)| {
                let part = unsafe { WindowFromPoint(now) };
                let part = if root_of(part) == top { part } else { top };
                Some(Aimed { top, part })
            })
            .ok_or_else(|| {
                Error::InjectionFailed(
                    "the window did not stay in front under the pointer; nothing was pressed"
                        .to_string(),
                )
            })
    }

    /// With a borrowed foreground: waits until the thread that gets the input came back to its
    /// message queue often enough to have worked through `events`, and fails as unconfirmed when
    /// it does not, or when the app does not keep the front meanwhile: every lost click was lost
    /// with it (measured). A sent message is answered just before the thread fetches its next
    /// event. Success is no proof that the click did anything.
    fn worked_off(&self, aimed: Aimed, events: u32) -> Result<()> {
        let started = Instant::now();
        let borrowed = self
            .borrowed
            .map_or(aimed.top, |w| HWND(w as *mut core::ffi::c_void));
        let kept = || {
            let front = unsafe { GetForegroundWindow() };
            if front == aimed.top || belongs_to(front, borrowed) {
                return Ok(());
            }
            Err(Error::Unconfirmed(
                "sent, but the app lost the front at once, so it may not have got it",
            ))
        };
        let mut asked = aimed.part;
        let mut answers = 0;
        let mut on_time = wait_hooks_caught_up(TAKEN_WITHIN);
        while on_time && (answers <= events || started.elapsed() < FRONT_WATCH) {
            if self.tripped() {
                return Ok(());
            }
            kept()?;
            if !unsafe { IsWindow(Some(asked)) }.as_bool() {
                // A menu goes with its click; then the window that it belongs to is asked.
                if asked == borrowed || aimed.top == borrowed {
                    return Err(Error::Unconfirmed("sent, and what was clicked is gone"));
                }
                asked = borrowed;
                answers = 0;
            }
            let rest = TAKEN_WITHIN.saturating_sub(started.elapsed());
            on_time = !rest.is_zero();
            let step = rest.min(ANSWER_STEP).as_millis().max(1) as u32;
            let answered = unsafe {
                SendMessageTimeoutW(
                    asked,
                    WM_NULL,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_NORMAL,
                    step,
                    None,
                )
            };
            // An app that starts to work has not taken what still waits: count from new.
            answers = if answered.0 == 0 { 0 } else { answers + 1 };
            if answers > events {
                thread::sleep(Duration::from_millis(1));
            }
        }
        if !on_time {
            return Err(Error::Unconfirmed(
                "sent, but the app was too busy to take it in time",
            ));
        }
        kept()
    }

    /// Whether the window of [`Self::typing_into`] is still in front; asked before every character.
    fn window_in_front(&self) -> bool {
        self.only.is_none_or(|window| {
            let front = unsafe { GetForegroundWindow() };
            belongs_to(front, HWND(window as *mut core::ffi::c_void))
        })
    }

    /// An error when it is not; `sent` says whether a part of the text is out.
    fn still_in_front(&self, sent: bool) -> Result<()> {
        if self.window_in_front() {
            return Ok(());
        }
        Err(if sent {
            Error::Unconfirmed("another window came to the front while typing")
        } else {
            Error::PolicyDenied("another window is in front".into())
        })
    }

    fn tripped(&self) -> bool {
        !self.fuse.is_armed()
    }

    fn send(&self, inputs: &[INPUT]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        // Count before sending: the hook may see the events before SendInput returns.
        for input in inputs {
            if input.r#type == INPUT_MOUSE {
                // SAFETY: an INPUT_MOUSE input holds a MOUSEINPUT.
                let flags = unsafe { input.Anonymous.mi.dwFlags };
                if !flags.contains(MOUSEEVENTF_MOVE) {
                    MOUSE_TALLY.sent.fetch_add(1, Ordering::AcqRel);
                }
            } else if input.r#type == INPUT_KEYBOARD {
                KEY_TALLY.sent.fetch_add(1, Ordering::AcqRel);
            }
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            // Events that never went out will never be seen.
            MOUSE_TALLY.sync();
            KEY_TALLY.sync();
            return Err(Error::InjectionFailed(format!(
                "SendInput sent {sent} of {} events: {}",
                inputs.len(),
                windows::core::Error::from_thread()
            )));
        }
        thread::sleep(self.pacing.between_events);
        Ok(())
    }

    /// Closes the target's IME for the rest of the batch (see [`ImeClosed`]); once per target,
    /// since opening and closing it between actions raced and scrambled keys again.
    fn close_ime(&mut self, target: HWND) {
        let id = target.0 as isize;
        if self.ime.as_ref().is_some_and(|(t, _)| *t == id) {
            return;
        }
        // Dropping the previous guard opens the previous target's IME again.
        self.ime = None;
        self.ime = Some((id, ImeClosed::close(target, self.pacing.ime_settle)));
    }

    /// Refuses a target that UIPI would silently drop our input for.
    fn check_target(&self, hwnd: HWND) -> Result<()> {
        if hwnd.is_invalid() {
            return Ok(());
        }
        let Some(pid) = window_pid(hwnd) else {
            return Ok(());
        };
        if process_elevated(pid as u32) == Some(true) && !self_elevated() {
            return Err(Error::InjectionFailed(
                "target window belongs to an elevated (administrator) process".to_string(),
            ));
        }
        Ok(())
    }

    fn check_point(&self, at: Point) -> Result<()> {
        let hwnd = unsafe { WindowFromPoint(to_point(at)) };
        self.check_target(hwnd)
    }

    fn move_to(&self, at: Point) -> Result<()> {
        let (x, y) = absolute(at);
        self.send(&[mouse(
            x,
            y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])
    }

    fn click(&mut self, at: Point, button: MouseButton, count: u8) -> Result<()> {
        self.check_point(at)?;
        self.move_to(at)?;
        let (down, up) = button_flags(button);
        let count = count.max(1);
        let first = self.aim(at)?;
        for n in 1..=count {
            // The first press may have opened a dialog under the pointer or closed the window.
            let now = self.aim(at);
            // Last look before the press: a person who has come since keeps the pointer.
            if self.tripped() {
                return Ok(());
            }
            if !matches!(now, Ok(now) if now.map(|a| a.top) == first.map(|a| a.top)) {
                return Err(if n > 1 {
                    Error::Unconfirmed(
                        "another window came under the pointer after the first press; the others were not sent",
                    )
                } else {
                    Error::InjectionFailed(
                        "another window came under the pointer; nothing was pressed".to_string(),
                    )
                });
            }
            if let Err(e) = self.send(&[mouse(0, 0, 0, down), mouse(0, 0, 0, up)]) {
                if first.is_none() {
                    return Err(e);
                }
                let _ = self.send(&[mouse(0, 0, 0, up)]);
                if let Some(window) = first {
                    let _ = self.worked_off(window, 3);
                }
                return Err(Error::Unconfirmed("only a part of the click was sent"));
            }
            if n < count {
                thread::sleep(self.pacing.between_clicks);
            }
        }
        match first {
            // Once for the pointer's move, twice for each press.
            Some(window) => self.worked_off(window, 1 + 2 * u32::from(count)),
            None => Ok(()),
        }
    }

    fn drag(&mut self, from: Point, to: Point, button: MouseButton) -> Result<()> {
        if self.tripped() {
            return Ok(());
        }
        self.check_point(from)?;
        self.move_to(from)?;
        let aimed = self.aim(from)?;
        if self.tripped() {
            return Ok(());
        }
        let sent = self.drag_pressed(from, to, button);
        let Some(window) = aimed else {
            return sent;
        };
        if sent.is_err() {
            let _ = self.send(&[mouse(0, 0, 0, button_flags(button).1)]);
        }
        let worked = self.worked_off(window, 3 + self.pacing.drag_steps);
        if sent.is_err() {
            return Err(Error::Unconfirmed("only a part of the drag was sent"));
        }
        worked
    }

    /// The part of a drag from press to release, with the pointer at `from` already.
    fn drag_pressed(&self, from: Point, to: Point, button: MouseButton) -> Result<()> {
        let (down, up) = button_flags(button);
        self.send(&[mouse(0, 0, 0, down)])?;
        let steps = self.pacing.drag_steps;
        for i in 1..=steps {
            if self.tripped() {
                // Never leave the button held down.
                return self.send(&[mouse(0, 0, 0, up)]);
            }
            self.move_to(drag_point(from, to, i, steps))?;
        }
        self.move_to(to)?;
        thread::sleep(self.pacing.before_release);
        self.send(&[mouse(0, 0, 0, up)])
    }

    fn scroll(&mut self, at: Point, dx: i32, dy: i32) -> Result<()> {
        self.check_point(at)?;
        self.move_to(at)?;
        let aimed = self.aim(at)?;
        // One event per notch, as a real wheel sends them. Chromium browsers scroll at most about
        // a viewport per wheel event, so a single event carrying 40 notches moved an inner list
        // no further than 5 did (measured in Edge). Real input between notches stops the rest.
        // Positive dy moves the content toward its end: the wheel turns toward the user.
        let notches = [
            (
                dy.signum() * -WHEEL_DELTA,
                dy.unsigned_abs(),
                MOUSEEVENTF_WHEEL,
            ),
            (
                dx.signum() * WHEEL_DELTA,
                dx.unsigned_abs(),
                MOUSEEVENTF_HWHEEL,
            ),
        ];
        for (delta, count, flag) in notches {
            for _ in 0..count {
                // What is under the pointer may close or change with a notch.
                let now = self.aim(at);
                if self.tripped() {
                    return Ok(());
                }
                if !matches!(now, Ok(now) if now.map(|a| a.top) == aimed.map(|a| a.top)) {
                    return Err(Error::Unconfirmed(
                        "another window came under the pointer; the rest was not scrolled",
                    ));
                }
                self.send(&[mouse(0, 0, delta as u32, flag)])?;
            }
        }
        if let Some(window) = aimed {
            return self.worked_off(window, 1 + dx.unsigned_abs() + dy.unsigned_abs());
        }
        Ok(())
    }

    fn key(&mut self, key: &str, modifiers: Modifiers) -> Result<()> {
        let target = unsafe { GetForegroundWindow() };
        self.check_target(target)?;
        self.close_ime(target);
        let (vk, implicit) = virtual_key(key)
            .ok_or_else(|| Error::InjectionFailed(format!("unknown key: {key}")))?;
        let mods = held_modifiers(modifiers, implicit);
        let press = [key_input(vk, false), key_input(vk, true)];
        if mods.is_empty() {
            return self.send(&press);
        }
        let downs: Vec<INPUT> = mods.iter().map(|m| key_input(*m, false)).collect();
        let ups: Vec<INPUT> = mods.iter().rev().map(|m| key_input(*m, true)).collect();
        self.send(&downs)?;
        thread::sleep(self.pacing.modifier_settle);
        let pressed = self.send(&press);
        thread::sleep(self.pacing.modifier_settle);
        // Always release the modifiers, also after a failed press: a held Ctrl would turn the
        // user's next keys into shortcuts.
        let released = self.send(&ups);
        thread::sleep(self.pacing.after_shortcut);
        pressed.and(released)
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        let target = unsafe { GetForegroundWindow() };
        self.check_target(target)?;
        self.still_in_front(false)?;
        self.close_ime(target);
        let mut sent = false;
        // CR LF is one line break, not two Enters.
        let text = text.replace("\r\n", "\n");
        for chunk in utf16_chunks(&text, self.pacing.type_chunk) {
            if self.tripped() {
                return Ok(());
            }
            self.still_in_front(sent)?;
            // Enter and Tab are commands to an editor (new paragraph, focus or indent), like a
            // shortcut: keys right after them raced it ("line2" came out as "inle2").
            let command = chunk.iter().any(|u| matches!(u, 0x0A | 0x0D | 0x09));
            let mut inputs = Vec::with_capacity(chunk.len() * 2);
            for unit in chunk {
                // Many controls ignore a Unicode CR/LF/TAB; send the real keys instead.
                match unit {
                    0x0A | 0x0D => {
                        inputs.push(key_input(VK_RETURN, false));
                        inputs.push(key_input(VK_RETURN, true));
                    }
                    0x09 => {
                        inputs.push(key_input(VK_TAB, false));
                        inputs.push(key_input(VK_TAB, true));
                    }
                    _ => {
                        inputs.push(unicode_input(unit, false));
                        inputs.push(unicode_input(unit, true));
                    }
                }
            }
            let asked = (self.only.is_some() && !self.unasked).then(keyboard_window);
            self.send(&inputs)?;
            sent = true;
            if let Some(window) = asked {
                self.may_wait += FOR_A_CHARACTER;
                let within = ANSWER_WITHIN.min(self.may_wait.saturating_sub(self.waited));
                let start = Instant::now();
                self.unasked = !has_answered(window, within, || self.tripped());
                self.waited += start.elapsed();
            }
            if command {
                thread::sleep(self.pacing.after_shortcut);
            }
        }
        Ok(())
    }
}

impl Injector for WinInjector {
    fn inject(&mut self, action: &Action) -> Result<()> {
        per_monitor_dpi();
        match action {
            Action::MoveTo(p) => self.move_to(*p),
            Action::Click { at, button, count } => self.click(*at, *button, *count),
            Action::Drag { from, to, button } => self.drag(*from, *to, *button),
            Action::Scroll { at, dx, dy } => self.scroll(*at, *dx, *dy),
            Action::Key { key, modifiers } => self.key(key, *modifiers),
            Action::TypeText(text) => self.type_text(text),
            // run_batch never hands Wait to an injector; nothing to send.
            Action::Wait(_) => Ok(()),
        }
    }

    fn end_batch(&mut self) {
        self.ime = None;
    }

    fn note(&self) -> Option<&'static str> {
        self.unasked.then_some(
            "the app was too slow to answer after each character; typed on without waiting",
        )
    }
}

fn to_point(p: Point) -> POINT {
    POINT {
        x: p.x.round() as i32,
        y: p.y.round() as i32,
    }
}

/// Maps a virtual-desktop pixel to SendInput's 0..=65535 absolute range.
fn absolute(p: Point) -> (i32, i32) {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    normalize(p, vx, vy, vw, vh)
}

pub(crate) fn normalize(p: Point, vx: i32, vy: i32, vw: i32, vh: i32) -> (i32, i32) {
    let scale = |v: f64, origin: i32, size: i32| -> i32 {
        let span = f64::from((size - 1).max(1));
        (((v - f64::from(origin)) * 65535.0 / span).round()).clamp(0.0, 65535.0) as i32
    };
    (scale(p.x, vx, vw), scale(p.y, vy, vh))
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC as usize,
            },
        },
    }
}

fn button_flags(b: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match b {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn is_extended(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
            | VK_LWIN
    )
}

fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC as usize,
            },
        },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC as usize,
            },
        },
    }
}

/// Implicit modifiers a character needs on the current layout (from `VkKeyScanW`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Implicit {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
}

pub(crate) fn named_key(key: &str) -> Option<VIRTUAL_KEY> {
    Some(match key {
        "Enter" => VK_RETURN,
        "Tab" => VK_TAB,
        "Space" | " " => VK_SPACE,
        "Backspace" => VK_BACK,
        "Escape" => VK_ESCAPE,
        "Delete" => VK_DELETE,
        "Insert" => VK_INSERT,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        "ArrowLeft" => VK_LEFT,
        "ArrowRight" => VK_RIGHT,
        "ArrowDown" => VK_DOWN,
        "ArrowUp" => VK_UP,
        "Shift" => VK_SHIFT,
        "Control" => VK_CONTROL,
        "Alt" => VK_MENU,
        "Meta" => VK_LWIN,
        _ => {
            let n: u16 = key.strip_prefix('F')?.parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            VIRTUAL_KEY(VK_F1.0 + n - 1)
        }
    })
}

fn virtual_key(key: &str) -> Option<(VIRTUAL_KEY, Implicit)> {
    if let Some(vk) = named_key(key) {
        return Some((vk, Implicit::default()));
    }
    let mut units = key.encode_utf16();
    let (Some(unit), None) = (units.next(), units.next()) else {
        return None;
    };
    let scan = unsafe { VkKeyScanW(unit) };
    if scan == -1 {
        return None;
    }
    let state = (scan as u16 >> 8) as u8;
    Some((
        VIRTUAL_KEY(scan as u16 & 0xFF),
        Implicit {
            shift: state & 1 != 0,
            control: state & 2 != 0,
            alt: state & 4 != 0,
        },
    ))
}

pub(crate) fn held_modifiers(m: Modifiers, implicit: Implicit) -> Vec<VIRTUAL_KEY> {
    let mut keys = Vec::new();
    if m.control || implicit.control {
        keys.push(VK_CONTROL);
    }
    if m.alt || implicit.alt {
        keys.push(VK_MENU);
    }
    if m.shift || implicit.shift {
        keys.push(VK_SHIFT);
    }
    if m.meta {
        keys.push(VK_LWIN);
    }
    keys
}

pub(crate) fn drag_point(from: Point, to: Point, i: u32, steps: u32) -> Point {
    if steps == 0 {
        return to;
    }
    let t = f64::from(i) / f64::from(steps);
    Point {
        x: from.x + (to.x - from.x) * t,
        y: from.y + (to.y - from.y) * t,
    }
}

/// Splits text into UTF-16 chunks of at most `max` units without splitting a surrogate pair.
const IMC_GETOPENSTATUS: usize = 5;
const IMC_SETOPENSTATUS: usize = 6;

/// While alive, the target window's IME is closed; dropping it opens it again.
///
/// A Chinese, Japanese or Korean IME in native mode takes injected keys into its composition
/// and commits them later and out of order (measured with Microsoft Pinyin and the XAML
/// Notepad: "skydive" arrived as "s2kydive" and "skyine2dive", Ctrl+A as a plain "a"). Most
/// Windows users in those languages type with such an IME. The mode is set through the target's
/// default IME window, which works across processes; a target without an IME, with a closed
/// IME or already in alphanumeric mode is left alone.
#[derive(Debug)]
struct ImeClosed {
    /// The target's default IME window, as an integer (an HWND is not Send).
    ime: isize,
    reopen: bool,
    settle: Duration,
}

impl ImeClosed {
    fn close(target: HWND, settle: Duration) -> Self {
        let ime = if target.is_invalid() {
            HWND::default()
        } else {
            unsafe { ImmGetDefaultIMEWnd(target) }
        };
        let mut guard = Self {
            ime: ime.0 as isize,
            reopen: false,
            settle,
        };
        if ime.is_invalid() || guard.control(IMC_GETOPENSTATUS, 0).unwrap_or(0) == 0 {
            return guard;
        }
        // Closing the IME takes it out of the key path; only clearing the native bit of its
        // conversion mode was not enough (measured: "skydive" still came out as "skdyive").
        if guard.control(IMC_SETOPENSTATUS, 0).is_some() {
            guard.reopen = true;
            // The text service leaves the key path asynchronously: the first keys after a
            // 15 ms wait still came out of order.
            thread::sleep(settle);
        }
        guard
    }

    /// One WM_IME_CONTROL request; None when the target did not answer in time.
    fn control(&self, request: usize, value: isize) -> Option<usize> {
        let mut result = 0usize;
        let sent = unsafe {
            SendMessageTimeoutW(
                HWND(self.ime as *mut _),
                WM_IME_CONTROL,
                WPARAM(request),
                LPARAM(value),
                SMTO_ABORTIFHUNG,
                200,
                Some(&mut result),
            )
        };
        (sent.0 != 0).then_some(result)
    }
}

impl Drop for ImeClosed {
    fn drop(&mut self) {
        if self.reopen {
            thread::sleep(self.settle);
            let _ = self.control(IMC_SETOPENSTATUS, 1);
        }
    }
}

pub(crate) fn utf16_chunks(text: &str, max: usize) -> Vec<Vec<u16>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let max = max.max(1);
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let mut end = (start + max).min(units.len());
        // Never split a surrogate pair: end before it, or take it whole if it starts the chunk.
        if end < units.len() && (0xD800..=0xDBFF).contains(&units[end - 1]) {
            if end - 1 > start {
                end -= 1;
            } else {
                end += 1;
            }
        }
        chunks.push(units[start..end].to_vec());
        start = end;
    }
    chunks
}

// ---------------------------------------------------------------------------------------------
// Safety probe
// ---------------------------------------------------------------------------------------------

fn window_pid(hwnd: HWND) -> Option<i32> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid != 0).then_some(pid as i32)
}

/// What a press goes to: the top-level window, and the part of it under the pointer, which may
/// belong to another process.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Aimed {
    top: HWND,
    part: HWND,
}

fn root_of(hwnd: HWND) -> HWND {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.is_invalid() {
        hwnd
    } else {
        root
    }
}

/// The top-level window that gets a press at `p`: one that lets the pointer through, as our own
/// overlay does, is passed over.
fn recipient(p: POINT) -> Option<HWND> {
    let mut hwnd = root_of(unsafe { WindowFromPoint(p) });
    let mut top = true;
    for _ in 0..4096 {
        if hwnd.is_invalid() {
            return None;
        }
        let through =
            unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TRANSPARENT.0 != 0;
        let there = top
            || unsafe { IsWindowVisible(hwnd) }.as_bool()
                && !unsafe { IsIconic(hwnd) }.as_bool()
                && !cloaked(hwnd)
                && frame(hwnd).is_some_and(|r| contains(&r, p));
        if there && !through {
            return Some(hwnd);
        }
        top = false;
        hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok()?;
    }
    None
}

/// Whether a mouse button is down.
fn button_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
}

/// Whether `other` is `window` or one that it owns.
fn belongs_to(other: HWND, window: HWND) -> bool {
    let mut front = other;
    // An owner chain is short; the limit is for one that changes under the walk.
    for _ in 0..16 {
        if front.is_invalid() {
            return false;
        }
        if front == window {
            return true;
        }
        front = unsafe { GetWindow(front, GW_OWNER) }.unwrap_or_default();
    }
    false
}

fn token_elevated(process: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    ok.ok().map(|_| elevation.TokenIsElevated != 0)
}

/// Whether the process runs elevated; `None` when it cannot be opened. A non-elevated process
/// cannot query an elevated one's token, which is itself the answer.
fn process_elevated(pid: u32) -> Option<bool> {
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(p) => p,
        Err(_) => return if self_elevated() { None } else { Some(true) },
    };
    let elevated = token_elevated(process);
    let _ = unsafe { CloseHandle(process) };
    elevated.or_else(|| (!self_elevated()).then_some(true))
}

fn self_elevated() -> bool {
    token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)
}

fn cloaked(hwnd: HWND) -> bool {
    let mut value = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut value as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && value != 0
}

fn frame(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    let dwm = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok() || unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
        Some(rect)
    } else {
        None
    }
}

fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

/// The owner of `window`, that one's owner, and so on. A chain is short; the limit is for one that
/// changes under the walk.
fn owners_of(window: HWND) -> Vec<u32> {
    let next = |h: &HWND| {
        unsafe { GetWindow(*h, GW_OWNER) }
            .ok()
            .filter(|owner| !owner.is_invalid())
    };
    std::iter::successors(next(&window), next)
        .take(16)
        .map(|h| h.0 as usize as u32)
        .collect()
}

/// Hit-testing and focus checks for [`GuardedInjector`](super::GuardedInjector).
#[derive(Debug, Default)]
pub struct WinSafetyProbe {
    overlay_pids: HashSet<i32>,
    /// See [`Self::for_window`].
    meant: Option<u32>,
}

impl WinSafetyProbe {
    /// `overlay_pids`: our own click-through overlays, skipped by hit-testing.
    pub fn new(overlay_pids: impl IntoIterator<Item = i32>) -> Self {
        Self {
            overlay_pids: overlay_pids.into_iter().collect(),
            meant: None,
        }
    }

    /// Pointer input is meant for `window`, a top-level window: a point where one of its dialogs
    /// lies is refused. Its menus and lists are parts of it and stay allowed.
    pub fn for_window(mut self, window: u32) -> Self {
        self.meant = Some(window);
        self
    }

    /// The top-level window under `at`, our own overlays left out.
    fn window_at(&self, at: Point) -> Option<HWND> {
        per_monitor_dpi();
        let p = to_point(at);
        let hit = unsafe { WindowFromPoint(p) };
        if hit.is_invalid() {
            return None;
        }
        let root = unsafe { GetAncestor(hit, GA_ROOT) };
        let root = if root.is_invalid() { hit } else { root };
        if !self.overlay_pids.contains(&window_pid(root)?) {
            return Some(root);
        }
        self.below(root, p)
    }

    /// The next visible top-level window under `p` below `start` in z-order.
    fn below(&self, start: HWND, p: POINT) -> Option<HWND> {
        let mut hwnd = unsafe { GetWindow(start, GW_HWNDNEXT) }.ok()?;
        for _ in 0..4096 {
            if hwnd.is_invalid() {
                return None;
            }
            let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
            let usable = unsafe { IsWindowVisible(hwnd) }.as_bool()
                && !unsafe { IsIconic(hwnd) }.as_bool()
                && ex & WS_EX_TRANSPARENT.0 == 0
                && !cloaked(hwnd);
            if usable && frame(hwnd).is_some_and(|r| contains(&r, p)) {
                if let Some(pid) = window_pid(hwnd) {
                    if !self.overlay_pids.contains(&pid) {
                        return Some(hwnd);
                    }
                }
            }
            hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok()?;
        }
        None
    }
}

/// How long an unreadable focus is asked about again.
const FOCUS_RETRY: Duration = Duration::from_millis(200);
const FOCUS_RETRY_PAUSE: Duration = Duration::from_millis(20);

thread_local! {
    static AUTOMATION: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
}

fn focused_is_password() -> windows::core::Result<bool> {
    AUTOMATION.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            // S_FALSE / RPC_E_CHANGED_MODE just mean COM is already set up on this thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            *slot = Some(unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }?);
        }
        let automation = slot.as_ref().expect("set above");
        let element = unsafe { automation.GetFocusedElement() }?;
        let password: BOOL = unsafe { element.CurrentIsPassword() }?;
        Ok(password.as_bool())
    })
}

impl SafetyProbe for WinSafetyProbe {
    fn window_owner_at(&self, at: Point) -> Option<i32> {
        window_pid(self.window_at(at)?)
    }

    fn other_window_at(&self, at: Point) -> Option<String> {
        let meant = self.meant?;
        let Some(top) = self.window_at(at) else {
            return Some(format!("no window at ({}, {})", at.x, at.y));
        };
        let owners = owners_of(top);
        // Read after the owners: a window that still has a style had its owner then, too.
        let style = unsafe { GetWindowLongW(top, GWL_STYLE) } as u32;
        if style == 0 {
            return Some("the window at that point cannot be read".to_string());
        }
        stands_alone(&owners, meant, style)
            .then(|| format!("a dialog of window {meant} lies over that point"))
    }

    fn frontmost_pid(&self) -> Option<i32> {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            return None;
        }
        window_pid(hwnd)
    }

    /// Fails closed: when UI Automation cannot answer, typing is refused. It is asked again for a
    /// moment first: an element that goes just now, a list of suggestions say, gives an error.
    fn secure_input_active(&self) -> bool {
        let start = Instant::now();
        loop {
            match focused_is_password() {
                Ok(password) => return password,
                // No focused element at all (e.g. the desktop): nothing to type a secret into.
                Err(e) if e.code() == windows::Win32::Foundation::E_FAIL => return false,
                Err(_) if start.elapsed() < FOCUS_RETRY => thread::sleep(FOCUS_RETRY_PAUSE),
                Err(_) => return true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_check_needs_a_shortfall_without_progress_for_the_limit() {
        let limit = Duration::from_millis(500);
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut c = StallCheck::default();
        assert!(!c.stalled(5, 5, at(0), limit), "caught up");
        assert!(!c.stalled(6, 5, at(0), limit), "first seen behind");
        assert!(!c.stalled(6, 5, at(400), limit), "not long enough");
        assert!(
            c.stalled(6, 5, at(501), limit),
            "no progress past the limit"
        );
        let mut c = StallCheck::default();
        assert!(!c.stalled(9, 5, at(0), limit));
        assert!(
            !c.stalled(9, 7, at(400), limit),
            "progress restarts the clock"
        );
        assert!(!c.stalled(9, 7, at(800), limit));
        assert!(c.stalled(9, 7, at(901), limit));
        assert!(!c.stalled(9, 9, at(950), limit), "caught up resets");
    }

    #[test]
    fn normalizes_to_the_absolute_range() {
        assert_eq!(
            normalize(Point { x: 0.0, y: 0.0 }, 0, 0, 1920, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize(
                Point {
                    x: 1919.0,
                    y: 1079.0
                },
                0,
                0,
                1920,
                1080
            ),
            (65535, 65535)
        );
        // A monitor left of the primary one gives a negative virtual-desktop origin.
        assert_eq!(
            normalize(Point { x: -1920.0, y: 0.0 }, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize(
                Point {
                    x: 99999.0,
                    y: -5.0
                },
                0,
                0,
                100,
                100
            ),
            (65535, 0)
        );
    }

    #[test]
    fn maps_named_keys_and_function_keys() {
        assert_eq!(named_key("Enter"), Some(VK_RETURN));
        assert_eq!(named_key(" "), Some(VK_SPACE));
        assert_eq!(named_key("F1"), Some(VK_F1));
        assert_eq!(named_key("F12"), Some(VIRTUAL_KEY(VK_F1.0 + 11)));
        assert_eq!(named_key("F25"), None);
        assert_eq!(named_key("Fx"), None);
        assert_eq!(named_key("a"), None);
    }

    #[test]
    fn modifiers_are_pressed_in_a_fixed_order() {
        let m = Modifiers {
            shift: true,
            control: true,
            alt: false,
            meta: true,
        };
        assert_eq!(
            held_modifiers(m, Implicit::default()),
            vec![VK_CONTROL, VK_SHIFT, VK_LWIN]
        );
        let implicit = Implicit {
            shift: true,
            control: true,
            alt: true,
        };
        assert_eq!(
            held_modifiers(Modifiers::default(), implicit),
            vec![VK_CONTROL, VK_MENU, VK_SHIFT]
        );
    }

    #[test]
    fn mouse_messages_map_to_raw_kinds() {
        assert_eq!(
            mouse_kind(WM_MOUSEMOVE, 2.0, -1.0),
            Some(RawKind::MouseMove { dx: 2.0, dy: -1.0 })
        );
        assert_eq!(mouse_kind(WM_RBUTTONUP, 0.0, 0.0), Some(RawKind::Button));
        assert_eq!(mouse_kind(WM_MOUSEHWHEEL, 0.0, 0.0), Some(RawKind::Scroll));
        assert_eq!(mouse_kind(WM_USER, 0.0, 0.0), None);
    }

    #[test]
    fn chunks_keep_surrogate_pairs_together() {
        let text = "ab😀cd";
        let chunks = utf16_chunks(text, 3);
        assert!(chunks.iter().all(|c| c.len() <= 3));
        let joined: Vec<u16> = chunks.concat();
        assert_eq!(String::from_utf16(&joined).unwrap(), text);
        for c in &chunks {
            assert!(!(0xD800..=0xDBFF).contains(c.last().unwrap()));
        }
        // One unit per chunk, except a surrogate pair, which stays whole.
        let single = utf16_chunks(text, 1);
        assert_eq!(
            single.iter().map(Vec::len).collect::<Vec<_>>(),
            [1, 1, 2, 1, 1]
        );
    }
}
