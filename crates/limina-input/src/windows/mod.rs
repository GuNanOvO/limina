//! Windows platform surface.
//! Display geometry is platform neutral so Linux CI can test seam
//! suppression, DPI conversion, and absolute coordinate normalization. The
//! low-level hook and injection backend is Windows only.

pub mod display;
pub mod security;

#[cfg(target_os = "windows")]
mod legacy;

#[cfg(target_os = "windows")]
pub use legacy::{Backend, Capture, Injector, WindowsBackend, WindowsMonitorEvent};
