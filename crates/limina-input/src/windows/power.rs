use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};

/// Hold or release display and system sleep on the calling thread only.
/// `SetThreadExecutionState` is thread-affine; callers must use one OS thread
/// for both setting and clearing the request.
pub fn set_idle_inhibit(enabled: bool) -> bool {
    let flags = if enabled {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: SetThreadExecutionState only changes the execution state of the
    // calling thread and accepts the documented ES_* flag bitmask.
    unsafe { SetThreadExecutionState(flags) != 0 }
}
