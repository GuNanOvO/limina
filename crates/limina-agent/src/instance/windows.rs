//! Named-object single-instance behavior for the Windows tray agent.
//!
//! A named mutex marks the primary agent for the interactive session, and a
//! named pipe carries the launch request (`show`/`pair`/`layout`/`settings`)
//! from a second invocation. The secondary also grants the primary foreground
//! rights, so the revealed window can actually be raised. Both names are
//! session-scoped (`Local\` / `\\.\pipe\`) and use only the session id, so
//! nothing machine-specific is embedded.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    SetLastError,
};
use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_INBOUND, ReadFile};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};

use super::{ClaimDisposition, MutexClaim, Request, claim_disposition, classify_mutex_creation};
use crate::model::Action;

pub(crate) enum Instance {
    Primary(Primary),
    Secondary,
    Unavailable,
}

/// Handles that keep the primary claim alive for the process lifetime.
pub(crate) struct Primary {
    _mutex: OwnedHandle,
    pipe: Option<OwnedHandle>,
}

fn session_tag() -> u32 {
    limina_ipc::current_session_id().unwrap_or(0)
}

/// Name of the mutex that claims the primary slot for this session.
fn mutex_name() -> String {
    format!("Local\\limina-agent-{}-mutex", session_tag())
}

/// Path of the pipe a secondary invocation uses to reach the primary.
fn pipe_path() -> String {
    format!(r"\\.\pipe\limina-agent-{}", session_tag())
}

pub(crate) fn claim(request: Request) -> Instance {
    let mutex_name = wide(&mutex_name());
    // CreateMutexW signals "already existed" through the thread's last-error
    // value and fails with ERROR_ACCESS_DENIED when a higher-integrity
    // instance owns the same-session mutex.
    // SAFETY: SetLastError only writes this thread's last-error value.
    unsafe {
        SetLastError(0);
    }
    // SAFETY: `mutex_name` is a valid NUL-terminated UTF-16 string and the
    // default security attributes are requested with null pointers.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    // SAFETY: `CreateMutexW` just returned; its last-error value classifies
    // whether a handle was created or an existing/denied object was seen.
    let last_error = unsafe { GetLastError() };
    let mutex_claim = classify_mutex_creation(!handle.is_null(), last_error);
    if !handle.is_null() && !matches!(mutex_claim, MutexClaim::Created) {
        // The existing-object and failed paths do not keep this handle.
        // SAFETY: the handle was returned by CreateMutexW and is not stored.
        unsafe {
            CloseHandle(handle as HANDLE);
        }
    }
    match mutex_claim {
        MutexClaim::Created => {
            let mutex = OwnedHandle(handle as usize);
            let pipe = OwnedHandle::create_pipe(&wide(&pipe_path()));
            let disposition = claim_disposition(MutexClaim::Created, pipe.is_some());
            match disposition {
                ClaimDisposition::PrimaryWithPipe => Instance::Primary(Primary {
                    _mutex: mutex,
                    pipe,
                }),
                ClaimDisposition::PrimaryWithoutPipe => {
                    tracing::warn!(
                        "limina-agent could not create its single-instance pipe; keeping the mutex so a second agent cannot start"
                    );
                    Instance::Primary(Primary {
                        _mutex: mutex,
                        pipe: None,
                    })
                }
                ClaimDisposition::Existing | ClaimDisposition::Failed => {
                    // The disposition is derived from Created above; retain
                    // the mutex rather than ever dropping it into a second
                    // primary.
                    Instance::Primary(Primary {
                        _mutex: mutex,
                        pipe: None,
                    })
                }
            }
        }
        MutexClaim::AlreadyExists | MutexClaim::AccessDenied => {
            let activated = signal_primary(request);
            if !activated && mutex_claim == MutexClaim::AccessDenied && request.action().is_some() {
                show_already_running_notice();
            }
            Instance::Secondary
        }
        MutexClaim::Failed(error) => {
            tracing::error!(
                error,
                "limina-agent could not create its single-instance mutex; refusing to start another window"
            );
            Instance::Unavailable
        }
    }
}

/// Ask the primary to reveal a window and hand it foreground permission.
fn signal_primary(request: Request) -> bool {
    let path = pipe_path();
    for _ in 0..40 {
        let mut pipe = match OpenOptions::new().write(true).open(&path) {
            Ok(pipe) => pipe,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    "the existing limina-agent belongs to a higher-integrity instance; cannot activate its pipe"
                );
                return false;
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let mut server = 0u32;
        // SAFETY: `pipe` is an open client handle for this named pipe.
        let has_server =
            unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut server) }
                != 0;
        let _ = pipe.write_all(request.as_str().as_bytes());
        if has_server {
            // SAFETY: the id names the primary agent the user just started;
            // foreground permission is the only right granted here.
            unsafe { AllowSetForegroundWindow(server) };
        }
        return true;
    }
    tracing::warn!("the running limina-agent did not accept a show request");
    false
}

fn show_already_running_notice() {
    let title = wide("Limina");
    let text = wide(
        "Limina is already running with administrator permissions in this session. Use the existing window or tray icon.",
    );
    // SAFETY: both strings are NUL-terminated and live for the call; a modal
    // information notice is the only available way to explain the denial.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub(crate) fn serve(primary: Primary, actions: UnboundedSender<Action>) {
    let Primary { _mutex, pipe } = primary;
    let Some(pipe) = pipe else {
        // The mutex must stay owned for the process lifetime even when the
        // activation pipe could not be created.
        std::mem::forget(_mutex);
        return;
    };
    thread::spawn(move || {
        let _keep_mutex = _mutex;
        let handle = pipe.0 as HANDLE;
        let _keep_pipe = pipe;
        let mut buffer = [0u8; 64];
        loop {
            // SAFETY: `handle` is a live server instance created by `claim`.
            let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
            if connected == 0 {
                // SAFETY: `ConnectNamedPipe` just reported failure.
                let error = unsafe { GetLastError() };
                match error {
                    // The client connected before the server accepted it.
                    ERROR_PIPE_CONNECTED => {}
                    // The client connected before `ConnectNamedPipe` and has
                    // already closed. Its bytes may still be buffered, so
                    // fall through to ReadFile instead of dropping the
                    // request; the trailing disconnect handles the empty case.
                    ERROR_NO_DATA => {}
                    _ => {
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                }
            }
            let mut read = 0u32;
            // SAFETY: the buffer is valid for `buffer.len()` bytes and the
            // instance is connected in byte mode.
            let ok = unsafe {
                ReadFile(
                    handle,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 && read > 0 {
                if let Some(request) = Request::from_bytes(&buffer[..read as usize]) {
                    if let Some(action) = request.action() {
                        let _ = actions.send(action);
                    }
                }
            }
            // SAFETY: `handle` is a live server instance.
            unsafe { DisconnectNamedPipe(handle) };
        }
    });
}

/// Encode a Windows kernel object name as a NUL-terminated UTF-16 string.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Kernel handle closed exactly once on drop. Stored as an integer so the
/// handle can move to the listener thread; Windows handles are plain
/// pointer-sized values, not thread-bound.
struct OwnedHandle(usize);

impl OwnedHandle {
    fn create_pipe(name: &[u16]) -> Option<Self> {
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        // SAFETY: `name` is a valid NUL-terminated UTF-16 string and the
        // default security attributes are requested with a null pointer.
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND,
                mode,
                1,
                0,
                4096,
                0,
                std::ptr::null(),
            )
        };
        (handle != INVALID_HANDLE_VALUE).then_some(Self(handle as usize))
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
