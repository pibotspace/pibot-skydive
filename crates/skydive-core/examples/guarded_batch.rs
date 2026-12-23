//! A guarded batch from Rust: `cargo run -p skydive-core --example guarded_batch [pid]`.
//!
//! Presses nothing: it runs a pause, and a pointer move to (5, 5) that is refused unless
//! the app under the point has the pid given. Keep your hands off mouse and keyboard while it
//! runs, because your input stops a batch.

use std::time::Duration;

use skydive_core::input_guard::{
    run_batch, Action, Arbiter, Fuse, GuardedInjector, Policy, PolicyHandle,
};
use skydive_core::protocol::{parse_actions, report_json};

#[cfg(target_os = "linux")]
use skydive_core::input_guard::linux::{
    InputListener, LinuxInjector as Injector, LinuxSafetyProbe as Probe,
};
#[cfg(target_os = "macos")]
use skydive_core::input_guard::macos::{
    InputListener, MacInjector as Injector, MacSafetyProbe as Probe,
};
#[cfg(windows)]
use skydive_core::input_guard::windows::{
    InputListener, WinInjector as Injector, WinSafetyProbe as Probe,
};

fn main() -> skydive_core::Result<()> {
    // Trips on the person's input; every batch asks it before each event.
    let fuse = Fuse::new();
    // On macOS this fails without the Input Monitoring permission.
    let listener = InputListener::start(Arbiter::new(fuse.clone()))?;

    // Only these processes may be acted on; the empty policy refuses everything.
    let granted = std::env::args().nth(1).and_then(|pid| pid.parse().ok());
    let policy = PolicyHandle::new(Policy::new(granted));
    // Pids of your own overlay windows go into the probe; it looks through them.
    let mut injector = GuardedInjector::new(Injector::new(fuse.clone()), Probe::new([]), policy);

    let pause = [Action::Wait(Duration::from_millis(10))];
    println!("{}", report_json(&run_batch(&fuse, &mut injector, &pause)));
    // The same actions as JSON, as the other languages send them.
    let step = parse_actions(r#"[{"type":"move","x":5,"y":5}]"#)?;
    println!("{}", report_json(&run_batch(&fuse, &mut injector, &step)));

    listener.stop();
    Ok(())
}
