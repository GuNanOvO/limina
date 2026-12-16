//! Windows platform surface.
//! Display geometry is platform neutral so Linux CI can test seam
//! suppression, DPI conversion, and absolute coordinate normalization. The
//! low-level hook and injection backend is Windows only.

pub mod display;
pub mod security;

#[cfg(target_os = "windows")]
mod capture;
#[cfg(target_os = "windows")]
mod hook;
#[cfg(target_os = "windows")]
mod inject;
#[cfg(target_os = "windows")]
mod presence;

#[cfg(target_os = "windows")]
pub use capture::Capture;
#[cfg(target_os = "windows")]
pub use hook::{Backend, WindowsBackend, WindowsMonitorEvent};
#[cfg(target_os = "windows")]
pub use inject::Injector;
#[cfg(target_os = "windows")]
pub use presence::local_input_present;

/// Current process handle count for lightweight diagnostics.
#[cfg(target_os = "windows")]
pub fn process_handle_count() -> Option<u32> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0u32;
    // SAFETY: the current-process pseudo-handle is always valid and `count`
    // is an initialized output buffer.
    (unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) } != 0).then_some(count)
}
