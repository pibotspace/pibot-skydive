//! A guarded batch from Rust: `cargo run -p skydive-core --example guarded_batch [pid]`.
//!
//! Presses nothing: it runs a pause, and a pointer move to (5, 5) that is refused unless the app
//! under the point has the pid given. Keep your hands off mouse and keyboard while it runs,
//! because your input stops a batch.

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn main() -> skydive_core::Result<()> {
    use skydive_core::engine::Engine;

    // Pids of your own overlay windows go here; the hit test looks through them.
    let mut engine = Engine::new(Vec::new());
    // Only these processes may be acted on; without a grant everything is refused.
    engine.set_granted_pids(std::env::args().nth(1).and_then(|pid| pid.parse().ok()));
    // Listens for the person's input, which stops a batch. On macOS this fails without the
    // Input Monitoring permission.
    engine.start()?;
    println!("{}", engine.batch(r#"[{"type":"wait","ms":10}]"#)?.run()?);
    println!(
        "{}",
        engine.batch(r#"[{"type":"move","x":5,"y":5}]"#)?.run()?
    );
    engine.stop();
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn main() {}
