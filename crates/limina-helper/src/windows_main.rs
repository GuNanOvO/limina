//! Windows helper entrypoint. The session backend lives in `windows.rs`.

use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
    SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
};

pub(crate) fn run() -> Result<(), Box<dyn std::error::Error>> {
    enable_per_monitor_v2();
    limina_helper::windows::run()
}

/// Opt into Per-Monitor V2 DPI awareness before the backend queries displays.
///
/// The embedded manifest requests the same mode, but manifests are skipped
/// when the host loads the image differently, so the process asks Win32
/// explicitly first. Systems without the context API fall back to plain
/// per-monitor awareness.
#[allow(unsafe_code)]
fn enable_per_monitor_v2() {
    // SAFETY: this runs before any window, display, or GDI object exists, so
    // no window message can observe the awareness change. Both calls only
    // affect this process and report failure through their return value.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            // E_ACCESSDENIED means the process already has a fixed awareness
            // (the manifest or the embedding host); ignoring it is correct.
            let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
        }
    }
}
