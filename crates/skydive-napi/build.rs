fn main() {
    napi_build::setup();
    // Platforms with an input guard backend (listener, injector, probe).
    println!("cargo::rustc-check-cfg=cfg(skydive_guard)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!(os.as_str(), "macos" | "windows" | "linux") {
        println!("cargo::rustc-cfg=skydive_guard");
    }
}
