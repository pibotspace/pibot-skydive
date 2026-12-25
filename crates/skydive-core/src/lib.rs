//! Pure-Rust core of PiBot Skydive: realtime capture and input guard.
//!
//! It knows nothing of Node: `skydive-napi` is the Node module over it, and `skydive-cli` the
//! `skydive` program for hosts in other languages.

pub mod capture;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub mod engine;
pub mod input_guard;
pub mod levels;
pub mod protocol;

mod error;
pub use error::{Error, Result};

/// Returns the version of skydive-core.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_matches_package_version() {
        assert_eq!(crate::version(), "0.1.0");
    }
}
