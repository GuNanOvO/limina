//! KDE Wayland backend (skeleton).
//! The reference implementation will combine:
//! - a minimal KWin script for cursor position and outer screen bounds;
//! - a session-bus bridge that forwards cursor/edge events only;
//! - a system service that owns evdev capture, `uinput` injection and the
//!   encrypted peer transport.

#![forbid(unsafe_code)]

use limina_core::Result;

/// Axis-aligned bounds of the virtual desktop, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

/// Source of the compositor cursor position.
pub trait CursorSource {
    fn cursor_position(&self) -> Result<(i32, i32)>;
}

/// Source of the virtual desktop bounds.
pub trait ScreenLayout {
    fn outer_bounds(&self) -> Result<Bounds>;
}

/// Placeholder for the KWin-backed implementation.
pub struct KdeBackend;
