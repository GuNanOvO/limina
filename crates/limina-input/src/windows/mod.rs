//! Windows platform surface.
//! Display geometry is platform neutral so Linux CI can test seam
//! suppression, DPI conversion, and absolute coordinate normalization. The
//! low-level hook and injection backend is Windows only.

pub mod display;
mod hook_state;
pub mod security;

#[cfg(target_os = "windows")]
mod capture;
#[cfg(target_os = "windows")]
mod hook;
#[cfg(target_os = "windows")]
mod inject;
#[cfg(target_os = "windows")]
mod power;
#[cfg(target_os = "windows")]
mod presence;

#[cfg(target_os = "windows")]
pub use capture::Capture;
#[cfg(target_os = "windows")]
pub use display::is_remote_desktop_session;
#[cfg(target_os = "windows")]
pub use hook::{Backend, WindowsMonitorEvent};
#[cfg(target_os = "windows")]
pub use inject::Injector;
#[cfg(target_os = "windows")]
pub use power::set_idle_inhibit;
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

/// Opt this process into Per-Monitor V2 DPI awareness before it queries
/// displays. Safe to call when the manifest already set awareness.
#[cfg(target_os = "windows")]
pub fn enable_per_monitor_v2() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
        SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    };
    // SAFETY: both calls only change this process's DPI awareness. The
    // manifest may already have fixed it; E_ACCESSDENIED is expected then.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
        }
    }
}
