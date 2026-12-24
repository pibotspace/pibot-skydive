//! Pure-Rust core of PiBot Skydive: realtime capture and input guard.
//!
//! This crate is dependency-free with respect to Node/napi; it is loaded via
//! the `skydive-napi` bindings.

pub mod capture;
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
