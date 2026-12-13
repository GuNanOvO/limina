//! Named-object single-instance behavior for the Windows tray agent.
//!
//! A named mutex marks the primary agent for the interactive session, and a
//! named auto-reset event carries the "show" request: a second invocation
//! signals the event, the primary's wait thread wakes and sends
//! `Action::Show`. Both names are per-session (`Local\`) and use only the
//! session id, so nothing machine-specific is embedded.

use std::thread;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, SetLastError, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForSingleObject,
};

use crate::model::Action;

pub(crate) enum Instance {
    Primary(Primary),
    Secondary,
    Unavailable,
}

/// Handles that keep the primary claim alive for the process lifetime.
pub(crate) struct Primary {
    _mutex: OwnedHandle,
    show: OwnedHandle,
}

/// Name shared by a session's agent mutex and show event. The mutex claims
/// the primary slot; the event wakes it from the secondary invocation.
fn instance_name() -> String {
    let session = limina_ipc::current_session_id().unwrap_or(0);
    format!("Local\\limina-agent-{session}")
}

pub(crate) fn claim() -> Instance {
    let name = instance_name();
    let mutex_name = wide(&format!("{name}-mutex"));
    let event_name = wide(&format!("{name}-show"));
    // Create the event before the mutex: a process that sees the mutex can
    // rely on the event already existing, even if it opens it through the
    // create call's ERROR_ALREADY_EXISTS path.
    let Some(show) = OwnedHandle::create_event(&event_name) else {
        return Instance::Unavailable;
    };
    match OwnedHandle::create_mutex(&mutex_name) {
        Some((mutex, true)) => Instance::Primary(Primary {
            _mutex: mutex,
            show,
        }),
        Some((_mutex, false)) => {
            show.set();
            Instance::Secondary
        }
        None => Instance::Unavailable,
    }
}

pub(crate) fn serve(primary: Primary, actions: UnboundedSender<Action>) {
    thread::spawn(move || {
        loop {
            // SAFETY: `show` is a live event handle owned by this thread for
            // as long as the loop runs.
            let wait = unsafe { WaitForSingleObject(primary.show.0 as HANDLE, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let _ = actions.send(Action::Show);
            } else {
                // An unexpected wait failure must not release the mutex and
                // let a second agent claim the session; retry instead.
                thread::sleep(Duration::from_secs(1));
            }
        }
    });
}

/// Encode a Windows kernel object name as a NUL-terminated UTF-16 string.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Kernel handle closed exactly once on drop. Stored as an integer so the
/// handle can move to the notification thread; Windows handles are plain
/// pointer-sized values, not thread-bound.
struct OwnedHandle(usize);

impl OwnedHandle {
    fn create_event(name: &[u16]) -> Option<Self> {
        // SAFETY: `name` is a valid NUL-terminated UTF-16 string and the
        // default security attributes are requested with null pointers.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
        (!handle.is_null()).then_some(Self(handle as usize))
    }

    /// Returns the mutex handle and whether this call created the object.
    fn create_mutex(name: &[u16]) -> Option<(Self, bool)> {
        // CreateEventW may leave ERROR_ALREADY_EXISTS in the thread's last
        // error, so reset it before asking CreateMutexW whether the mutex
        // already existed; otherwise a primary could be taken for a secondary.
        // SAFETY: SetLastError only writes this thread's last-error value.
        unsafe {
            SetLastError(0);
        }
        // SAFETY: `name` is a valid NUL-terminated UTF-16 string and the
        // default security attributes are requested with null pointers.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: `CreateMutexW` just succeeded; the last-error value only
        // distinguishes a newly created mutex from an existing one.
        let created = unsafe { GetLastError() } != ERROR_ALREADY_EXISTS;
        Some((Self(handle as usize), created))
    }

    fn set(&self) {
        // SAFETY: `self.0` is a live event handle owned by this value.
        unsafe {
            SetEvent(self.0 as HANDLE);
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live handle and this is its only owner.
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}
