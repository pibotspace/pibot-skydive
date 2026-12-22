//! Action types executed by the input guard.

use std::time::Duration;

/// A point in global desktop coordinates, in logical points (pt).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// Mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Keyboard modifiers held during a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    /// Command on macOS, Windows key on Windows.
    pub meta: bool,
}

/// One step of an action batch.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Move the pointer without pressing any button.
    MoveTo(Point),
    /// Click `count` times (1 = single, 2 = double) at `at`.
    Click {
        at: Point,
        button: MouseButton,
        count: u8,
    },
    /// Press at `from`, move to `to`, release.
    Drag {
        from: Point,
        to: Point,
        button: MouseButton,
    },
    /// Scroll at `at`, in lines. Positive `dy` moves the content toward its end
    /// (down), positive `dx` toward the right.
    Scroll { at: Point, dx: i32, dy: i32 },
    /// Press and release one key. `key` uses W3C `KeyboardEvent.key` values,
    /// e.g. "Enter", "Tab", "a".
    Key { key: String, modifiers: Modifiers },
    /// Type a Unicode string.
    TypeText(String),
    /// Pause; handled by the runner and interruptible by the fuse.
    Wait(Duration),
}
