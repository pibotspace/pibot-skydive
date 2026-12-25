//! Error and result types for skydive-core.

/// Errors returned by skydive-core.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The requested capability is not supported on this platform.
    #[error("unsupported on this platform: {0}")]
    Unsupported(&'static str),

    /// The operation requires a system permission that was not granted.
    #[error("permission denied: {0}")]
    PermissionDenied(&'static str),

    /// Injecting a synthetic input event failed.
    #[error("injection failed: {0}")]
    InjectionFailed(String),

    /// Text was sent, but the focused field does not show it (or cannot be read), or a click was
    /// sent and the app lost the front or was too busy meanwhile. It may still have arrived: the
    /// host looks before it goes on and does not send it again blindly.
    #[error("not confirmed: {0}")]
    Unconfirmed(&'static str),

    /// The physical-input listener could not be started or crashed.
    #[error("listener failed: {0}")]
    ListenerFailed(String),

    /// An action was refused by the safety policy.
    #[error("policy denied: {0}")]
    PolicyDenied(String),

    /// The engine cannot take this request in its present state.
    #[error("{0}")]
    NotReady(&'static str),

    /// A message from the host could not be parsed or failed validation.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// A background action that only the foreground can do (a double click, a free drag, a
    /// shortcut): the host decides whether to borrow the foreground for it.
    #[error("needs foreground: {0}")]
    NeedsForeground(String),
    /// Bad frame geometry or capture configuration.
    #[error("capture failed: {0}")]
    Capture(String),
}

/// Result alias used across skydive-core.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn unsupported_display() {
        assert_eq!(
            Error::Unsupported("capture").to_string(),
            "unsupported on this platform: capture"
        );
    }

    #[test]
    fn permission_denied_display() {
        assert_eq!(
            Error::PermissionDenied("accessibility").to_string(),
            "permission denied: accessibility"
        );
    }

    #[test]
    fn injection_failed_display() {
        assert_eq!(
            Error::InjectionFailed("boom".to_string()).to_string(),
            "injection failed: boom"
        );
    }

    #[test]
    fn listener_failed_display() {
        assert_eq!(
            Error::ListenerFailed("x".to_string()).to_string(),
            "listener failed: x"
        );
    }

    #[test]
    fn policy_denied_display() {
        assert_eq!(
            Error::PolicyDenied("no window".to_string()).to_string(),
            "policy denied: no window"
        );
    }

    #[test]
    fn protocol_display() {
        assert_eq!(
            Error::Protocol("x".to_string()).to_string(),
            "protocol error: x"
        );
    }

    #[test]
    fn capture_display() {
        assert_eq!(
            Error::Capture("x".to_string()).to_string(),
            "capture failed: x"
        );
    }
}
