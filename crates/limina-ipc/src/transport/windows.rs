//! Windows named-pipe transport.
//! Pipes are byte mode with a DACL that grants access only to the active
//! interactive user and to LocalSystem. If the interactive user SID, the
//! system SID, or the security descriptor cannot be obtained, binding fails
//! closed; there is no fallback to a default (world-accessible) descriptor.
//! The interactive user's ACE omits `FILE_CREATE_PIPE_INSTANCE`, so only the
//! LocalSystem daemon can create additional instances. Per-user endpoints,
//! used by session helpers and a portable node, narrow the DACL further to the
//! current user plus SYSTEM. Before using a service connection, clients verify
//! that the server process token (or, when a medium-integrity client cannot
//! query it, the pipe object's owner) is LocalSystem, so an unprivileged
//! first-instance squatter is rejected too. Per-user endpoints verify the
//! server image instead.

#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
    ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W, GetSecurityInfo,
    NO_MULTIPLE_TRUSTEE, SDDL_REVISION_1, SE_KERNEL_OBJECT, SET_ACCESS, SetEntriesInAclW,
    TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    WinVerifyTrust,
};
use windows_sys::Win32::Security::{
    ACL, CreateRestrictedToken, CreateWellKnownSid, DuplicateTokenEx, EqualSid,
    GetTokenInformation, InitializeSecurityDescriptor, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_CHANGE_NOTIFY_NAME, SE_TCB_NAME,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SecurityImpersonation,
    SetSecurityDescriptorDacl, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
    TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenElevation,
    TokenGroups, TokenPrimary, TokenPrivileges, TokenSessionId, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_APPEND_DATA, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    WaitNamedPipeW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_SESSION_INFOW, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSQueryUserToken, WTSSessionInfoEx,
};
use windows_sys::Win32::System::SystemServices::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateEventW,
    CreateProcessAsUserW, CreateProcessW, GetCurrentProcess, GetExitCodeProcess, OpenProcess,
    OpenProcessToken, PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, ResetEvent, ResumeThread, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};

use super::command_line::append_arg;
use super::sddl::SERVICE_CONTROL_SDDL;
use super::{BoxStream, ControlConnection, PeerIdentity};

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
const CONNECT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);
/// Exit code used by a headless clipboard worker that found another worker
/// already owning the session mutex.
pub const CLIPBOARD_WORKER_DUPLICATE_EXIT_CODE: u32 = 17;
const CLIENT_OPEN_FLAGS: u32 =
    FILE_FLAG_OVERLAPPED | SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT;
// FILE_APPEND_DATA has the same value as FILE_CREATE_PIPE_INSTANCE. Clients
// must not receive it, or they could arm an instance of this pipe name and
// squat the endpoint. Since the DACL omits it, clients must also request the
// specific rights instead of GENERIC_WRITE.
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | (FILE_GENERIC_WRITE & !FILE_APPEND_DATA);
// Write-only clients (the service's clipboard shutdown notifier) must not
// receive FILE_APPEND_DATA either: it aliases FILE_CREATE_PIPE_INSTANCE.
const CLIENT_WRITE_ACCESS: u32 = FILE_GENERIC_WRITE & !FILE_APPEND_DATA;
// The daemon creates every instance, which requires FILE_CREATE_PIPE_INSTANCE
// (included in the specific FILE_GENERIC_WRITE mask).
const SERVER_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
const SECURITY_DESCRIPTOR_REVISION_1: u32 = 1;
/// Owner LocalSystem; only LocalSystem may connect or create pipe instances.
const PRIVILEGED_HELPER_SDDL: &str = "O:SYD:(A;;GA;;;SY)";

/// Listening control endpoint backed by a Windows named pipe.
pub struct ControlListener {
    path: PathBuf,
    pending: Option<NamedPipeServer>,
    audience: PipeAudience,
}

impl ControlListener {
    pub(super) async fn bind(path: &Path) -> io::Result<Self> {
        let pending = create_pipe_instance(path, true, PipeAudience::Interactive)?;
        Ok(Self {
            path: path.to_path_buf(),
            pending: Some(pending),
            audience: PipeAudience::Interactive,
        })
    }

    /// Accept a connection and capture the client process identity.
    pub async fn accept(&mut self) -> io::Result<ControlConnection> {
        let server = match self.pending.take() {
            Some(server) => server,
            None => create_pipe_instance(&self.path, false, self.audience)?,
        };
        // Keep a listening instance available for the next client while this
        // one connects. If instance creation fails the current accept still
        // proceeds; the next accept retries and surfaces the error.
        if let Ok(next) = create_pipe_instance(&self.path, false, self.audience) {
            self.pending = Some(next);
        }
        server.connect().await?;
        let peer = client_identity(&server);
        Ok(ControlConnection::new(Box::new(server), peer))
    }

    /// Endpoint path this listener was bound to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Bind a per-user pipe that only the current user and SYSTEM may connect to.
/// Session helpers and the portable node run in the user's session, so this is
/// the narrowest DACL that still permits service control.
pub async fn bind_current_user(path: &Path) -> io::Result<ControlListener> {
    let pending = create_pipe_instance(path, true, PipeAudience::CurrentUser)?;
    Ok(ControlListener {
        path: path.to_path_buf(),
        pending: Some(pending),
        audience: PipeAudience::CurrentUser,
    })
}

/// Bind the privileged helper endpoint; only LocalSystem may connect or create
/// additional instances (owner `SY`, DACL `(A;;GA;;;SY)`).
pub async fn bind_system_only(path: &Path) -> io::Result<ControlListener> {
    let pending = create_pipe_instance(path, true, PipeAudience::SystemOnly)?;
    Ok(ControlListener {
        path: path.to_path_buf(),
        pending: Some(pending),
        audience: PipeAudience::SystemOnly,
    })
}

pub fn current_session_id() -> Option<u32> {
    let mut session = 0u32;
    // SAFETY: ProcessIdToSessionId writes one u32 into the provided slot.
    (unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } != 0).then_some(session)
}

/// One JSON-line `ClipboardEvent::Shutdown` request for a clipboard worker.
fn clipboard_shutdown_line() -> &'static [u8] {
    b"{\"event\":\"shutdown\"}\n"
}

/// Ask a per-session clipboard worker to exit gracefully by writing one JSON
/// `Shutdown` event line to its dedicated shutdown pipe. Connection attempts
/// and `WaitNamedPipeW` waits are bounded by `timeout`. The client requests
/// identification-only SQOS, and the server process id must match the worker
/// spawned for the session so a pre-created pipe cannot spoof the endpoint.
pub fn send_clipboard_shutdown(
    pipe_name: &Path,
    timeout: Duration,
    expected_server_pid: u32,
) -> io::Result<()> {
    let name = wide(pipe_name.as_os_str());
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
    let handle = loop {
        // SAFETY: `name` is NUL-terminated and the remaining arguments open a
        // synchronous, non-inheritable client handle with write-only access.
        // CLIENT_WRITE_ACCESS omits FILE_CREATE_PIPE_INSTANCE.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                CLIENT_WRITE_ACCESS,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break handle;
        }
        let error = io::Error::last_os_error();
        let remaining = deadline.saturating_duration_since(Instant::now());
        match error.raw_os_error() {
            Some(code) if code == ERROR_PIPE_BUSY as i32 => {
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "clipboard shutdown pipe is busy",
                    ));
                }
                let millis = u32::try_from(remaining.as_millis())
                    .unwrap_or(u32::MAX)
                    .max(1);
                // SAFETY: `name` is NUL-terminated; the wait is bounded by the
                // caller's timeout.
                if unsafe { WaitNamedPipeW(name.as_ptr(), millis) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Some(code) if code == ERROR_FILE_NOT_FOUND as i32 && !remaining.is_zero() => {
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            _ => return Err(error),
        }
    };
    let handle = OwnedHandle::new(handle)?;
    let mut server_pid = 0u32;
    // SAFETY: `handle` is a connected pipe client handle and `server_pid` is
    // a writable u32 slot.
    if unsafe { GetNamedPipeServerProcessId(handle.raw(), &mut server_pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if server_pid != expected_server_pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "clipboard shutdown pipe server pid {server_pid} does not match expected {expected_server_pid}"
            ),
        ));
    }
    let payload = clipboard_shutdown_line();
    let mut offset = 0usize;
    while let Some(remaining) = payload.get(offset..) {
        if remaining.is_empty() {
            break;
        }
        let length = u32::try_from(remaining.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "shutdown request is too large")
        })?;
        let mut written = 0u32;
        // SAFETY: `handle` is a valid synchronous pipe handle and `remaining`
        // stays alive for the duration of the write.
        let sent = unsafe {
            WriteFile(
                handle.raw(),
                remaining.as_ptr(),
                length,
                &mut written,
                null_mut(),
            )
        };
        if sent == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = usize::try_from(written).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "shutdown write count overflowed",
            )
        })?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "clipboard shutdown pipe closed while writing",
            ));
        }
        offset = offset.saturating_add(written);
    }
    Ok(())
}

pub(super) async fn connect_stream(path: &Path) -> io::Result<BoxStream> {
    let name = wide(path.as_os_str());
    let deadline = Instant::now()
        .checked_add(CONNECT_BUSY_TIMEOUT)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    loop {
        // SAFETY: `name` is NUL-terminated; the remaining arguments open an
        // overlapped byte-mode client without inheritance. CLIENT_ACCESS
        // omits FILE_CREATE_PIPE_INSTANCE.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                CLIENT_ACCESS,
                0,
                null(),
                OPEN_EXISTING,
                CLIENT_OPEN_FLAGS,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: CreateFileW returned a fresh overlapped pipe client
            // handle. Tokio's from_raw_handle consumes ownership even when it
            // reports an error, so the handle is closed exactly once.
            let client = unsafe { NamedPipeClient::from_raw_handle(handle as RawHandle) }?;
            // The handle refers to the server instance we opened, so the
            // reported server PID cannot be changed by re-binding the name
            // after the fact.
            verify_server_is_local_system(client.as_raw_handle() as HANDLE)?;
            return Ok(Box::new(client));
        }
        let err = io::Error::last_os_error();
        let busy = err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32);
        if !busy || Instant::now() >= deadline {
            return Err(err);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Verify that `path` has a valid Authenticode signature. This is an
/// allowlist-independent check for the release service/helper/CLI binaries.
pub fn verify_authenticode(path: &Path) -> io::Result<()> {
    let path_wide = wide(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path_wide.as_ptr(),
        hFile: null_mut(),
        pgKnownSubject: null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        pPolicyCallbackData: null_mut(),
        pSIPClientData: null_mut(),
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        hWVTStateData: null_mut(),
        pwszURLReference: null_mut(),
        dwProvFlags: 0,
        dwUIContext: 0,
        pSignatureSettings: null_mut(),
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: all structures point at live, correctly sized values for the
    // duration of the call.
    let status = unsafe {
        WinVerifyTrust(
            null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: closing the verification state uses the same live structure.
    let _ = unsafe {
        WinVerifyTrust(
            null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "executable is not Authenticode-signed or the signature is invalid: {} ({status:#x})",
                path.display()
            ),
        ))
    }
}

pub(super) async fn connect_user_stream(
    path: &Path,
    expected_exe: &Path,
    expected_session: Option<u32>,
) -> io::Result<BoxStream> {
    connect_verified_stream(path, expected_exe, expected_session, false, false).await
}

/// Connect to a privileged helper pipe. The server must run with a LocalSystem
/// token, in the requested interactive session, from the expected helper image
/// (and carry a valid Authenticode signature when the service requires one).
pub(super) async fn connect_privileged_stream(
    path: &Path,
    expected_exe: &Path,
    expected_session: Option<u32>,
    require_signature: bool,
) -> io::Result<BoxStream> {
    connect_verified_stream(
        path,
        expected_exe,
        expected_session,
        true,
        require_signature,
    )
    .await
}

async fn connect_verified_stream(
    path: &Path,
    expected_exe: &Path,
    expected_session: Option<u32>,
    require_system: bool,
    require_signature: bool,
) -> io::Result<BoxStream> {
    let name = wide(path.as_os_str());
    let deadline = Instant::now()
        .checked_add(CONNECT_BUSY_TIMEOUT)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    loop {
        // SAFETY: same arguments as connect_stream; this client intentionally
        // does not require a LocalSystem server unless `require_system`.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                CLIENT_ACCESS,
                0,
                null(),
                OPEN_EXISTING,
                CLIENT_OPEN_FLAGS,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: CreateFileW returned a fresh overlapped pipe handle.
            let client = unsafe { NamedPipeClient::from_raw_handle(handle as RawHandle) }?;
            let raw = client.as_raw_handle() as HANDLE;
            if require_system {
                verify_server_is_local_system(raw)?;
            }
            verify_server_image(raw, expected_exe, expected_session)?;
            if require_signature {
                verify_authenticode(expected_exe)?;
            }
            return Ok(Box::new(client));
        }
        let err = io::Error::last_os_error();
        let busy = err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32);
        if !busy || Instant::now() >= deadline {
            return Err(err);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn verify_server_image(
    pipe: HANDLE,
    expected: &Path,
    expected_session: Option<u32>,
) -> io::Result<()> {
    let mut server_pid = 0u32;
    // SAFETY: `pipe` is a connected client handle and the out slot is valid.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if let Some(expected_session) = expected_session {
        let mut server_session = 0u32;
        // SAFETY: ProcessIdToSessionId writes one u32 into the provided slot.
        if unsafe { ProcessIdToSessionId(server_pid, &mut server_session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if server_session != expected_session {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "per-user pipe server is in session {server_session}, expected {expected_session}"
                ),
            ));
        }
    }
    let Some(image) = process_image(server_pid) else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "helper server image unavailable",
        ));
    };
    let image = std::fs::canonicalize(&image).unwrap_or(image);
    let expected = std::fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
    if image == expected {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "helper pipe server is {}, expected {}",
                image.display(),
                expected.display()
            ),
        ))
    }
}

fn create_pipe_instance(
    path: &Path,
    first: bool,
    audience: PipeAudience,
) -> io::Result<NamedPipeServer> {
    let name = wide(path.as_os_str());
    let mut security = PipeSecurity::new(audience)?;
    let attributes = security.attributes();
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `name` is NUL-terminated, and `attributes` points at a valid
    // security descriptor that stays alive until CreateNamedPipeW returns.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            pipe_mode,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            &attributes,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("CreateNamedPipeW({}): {err}", path.display()),
        ));
    }
    // SAFETY: CreateNamedPipeW returned a new overlapped byte-mode server
    // handle; Tokio takes ownership and closes it exactly once. Tokio's
    // from_raw_handle consumes the handle even when it reports an error.
    unsafe { NamedPipeServer::from_raw_handle(handle as RawHandle) }
}

#[derive(Clone, Copy)]
enum PipeAudience {
    /// Service control: any interactive user may connect, but only SYSTEM may
    /// create pipe instances.
    Interactive,
    /// Per-user endpoint: only the server's own user and SYSTEM.
    CurrentUser,
    /// Privileged helper endpoint: LocalSystem only.
    SystemOnly,
}

/// DACL and security descriptor granting the configured audience client
/// access and LocalSystem full pipe access.
struct PipeSecurity {
    descriptor: SECURITY_DESCRIPTOR,
    // Keeps the LocalAlloc'd ACL alive until CreateNamedPipeW copies the
    // security descriptor.
    _acl: Option<LocalAcl>,
    // SDDL-built descriptor used for the service control pipe.
    _sddl: Option<LocalSddl>,
}

impl PipeSecurity {
    fn new(audience: PipeAudience) -> io::Result<Self> {
        let own_token = process_token()?;
        let own_user = TokenUserSid::from_token(own_token.raw())?;
        let system_sid = local_system_sid()?;
        let system_sid_ptr: PSID = system_sid.as_ptr().cast_mut().cast();

        // SAFETY: both SIDs are valid and alive for this call.
        let running_as_system = unsafe { EqualSid(own_user.sid(), system_sid_ptr) } != 0;
        if matches!(audience, PipeAudience::SystemOnly) && !running_as_system {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "privileged helper pipe requires a LocalSystem process",
            ));
        }
        if matches!(
            audience,
            PipeAudience::Interactive | PipeAudience::SystemOnly
        ) && running_as_system
        {
            // Build the service-control/privileged-helper DACL from SDDL. The
            // ACL API rejected the interactive well-known group on some
            // Windows builds with ERROR_INVALID_PARAMETER, even with the group
            // trustee type. 0x12019B is CLIENT_ACCESS: generic read/write
            // without FILE_CREATE_PIPE_INSTANCE. SYSTEM gets full control, and
            // O:SY pins the owner so clients denied access to the service
            // process can still identify it through the pipe owner.
            let sddl = if matches!(audience, PipeAudience::SystemOnly) {
                PRIVILEGED_HELPER_SDDL
            } else {
                SERVICE_CONTROL_SDDL
            };
            let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
            // SAFETY: the SDDL is NUL-terminated and the out pointer is valid.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if descriptor.is_null() {
                return Err(io::Error::other("SDDL descriptor is empty"));
            }
            return Ok(Self {
                descriptor: SECURITY_DESCRIPTOR::default(),
                _acl: None,
                _sddl: Some(LocalSddl(descriptor)),
            });
        }
        let mut entries = Vec::with_capacity(2);
        // A development daemon, a portable node, or a per-session helper
        // running as the target user shares its token with its clients. The
        // pipe is reachable only by that user and SYSTEM. The service is
        // SYSTEM.
        entries.push(explicit_access(own_user.sid(), SERVER_ACCESS));
        // SAFETY: both SIDs are valid and alive for this call.
        if unsafe { EqualSid(own_user.sid(), system_sid_ptr) } == 0 {
            entries.push(explicit_access(system_sid_ptr, SERVER_ACCESS));
        }
        let mut acl = null_mut();
        // SAFETY: the entries reference valid SIDs; SetEntriesInAclW
        // allocates the returned ACL with LocalAlloc, owned by LocalAcl.
        let result =
            unsafe { SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), null(), &mut acl) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let acl = LocalAcl(acl);
        if acl.0.is_null() {
            return Err(io::Error::other("control pipe ACL is empty"));
        }

        let mut descriptor = SECURITY_DESCRIPTOR::default();
        // SAFETY: the descriptor is writable stack memory.
        if unsafe {
            InitializeSecurityDescriptor(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                SECURITY_DESCRIPTOR_REVISION_1,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `acl` is a valid ACL kept alive by `acl` until the pipe is
        // created; the descriptor does not outlive it.
        if unsafe {
            SetSecurityDescriptorDacl(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                1,
                acl.0,
                0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            descriptor,
            _acl: Some(acl),
            _sddl: None,
        })
    }

    fn attributes(&mut self) -> SECURITY_ATTRIBUTES {
        let descriptor = self._sddl.as_ref().map_or(
            (&mut self.descriptor as *mut SECURITY_DESCRIPTOR).cast(),
            |sddl| sddl.0,
        );
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        }
    }
}

/// ACL allocated by SetEntriesInAclW and freed with LocalFree.
struct LocalAcl(*mut ACL);

impl Drop for LocalAcl {
    fn drop(&mut self) {
        // SAFETY: SetEntriesInAclW allocated this ACL with LocalAlloc and it
        // is freed exactly once.
        let _ = unsafe { LocalFree(self.0.cast()) };
    }
}

fn cancelled_overlapped_outcome(completed: bool, transferred: u32) -> io::Result<usize> {
    // Even when GetOverlappedResult reports failure after CancelIoEx, the
    // transfer counter still reports bytes that were actually moved. Those
    // bytes are already consumed from the pipe/stream, so discarding them
    // would desynchronize the line protocol. Only a zero transfer is a pure
    // timeout.
    let _ = completed;
    if transferred > 0 {
        Ok(transferred as usize)
    } else {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "control pipe I/O timed out",
        ))
    }
}

/// A security descriptor allocated by the SDDL conversion API.
struct LocalSddl(PSECURITY_DESCRIPTOR);

impl Drop for LocalSddl {
    fn drop(&mut self) {
        // SAFETY: the SDDL conversion allocated this descriptor with
        // LocalAlloc and it is freed exactly once.
        let _ = unsafe { LocalFree(self.0) };
    }
}

fn explicit_access(sid: PSID, access: u32) -> EXPLICIT_ACCESS_W {
    explicit_access_for(sid, access, TRUSTEE_IS_USER)
}

fn explicit_access_for(sid: PSID, access: u32, trustee_type: i32) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: SET_ACCESS,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: trustee_type,
            ptstrName: sid.cast(),
        },
    }
}

/// Word-aligned copy of a token's `TOKEN_USER`, keeping its SID alive.
struct TokenUserSid {
    buffer: Vec<usize>,
}

impl TokenUserSid {
    fn from_token(token: HANDLE) -> io::Result<Self> {
        let mut length = 0u32;
        // SAFETY: first call only queries the required buffer length.
        unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut length) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        // SAFETY: the buffer is at least `length` bytes, word aligned, and
        // GetTokenInformation writes a TOKEN_USER into it on success.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buffer })
    }

    fn sid(&self) -> PSID {
        // SAFETY: `from_token` succeeded, so the buffer starts with a
        // TOKEN_USER written by GetTokenInformation.
        unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

fn process_token() -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle, and `token`
    // points at a writable HANDLE slot.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    OwnedHandle::new(token)
}

/// Whether this process's token user is LocalSystem.
pub fn process_is_local_system() -> bool {
    let token = match process_token() {
        Ok(token) => token,
        Err(_) => return false,
    };
    let user = match TokenUserSid::from_token(token.raw()) {
        Ok(user) => user,
        Err(_) => return false,
    };
    let system = match local_system_sid() {
        Ok(sid) => sid,
        Err(_) => return false,
    };
    // SAFETY: both SIDs are valid for the duration of the call.
    unsafe { EqualSid(user.sid(), system.as_ptr().cast_mut().cast()) != 0 }
}

const SID_WORDS: usize = SECURITY_MAX_SID_SIZE as usize / size_of::<u32>();

#[cfg(test)]
pub(super) fn can_serve_system_pipe() -> bool {
    process_is_local_system() && active_session_id().is_some()
}

/// SID of the user logged on to the active console session.
fn well_known_sid(kind: i32) -> io::Result<[u32; SID_WORDS]> {
    let mut sid = [0u32; SID_WORDS];
    let mut length = SECURITY_MAX_SID_SIZE;
    // SAFETY: `sid` is SECURITY_MAX_SID_SIZE bytes and `length` is its size
    // in bytes.
    if unsafe { CreateWellKnownSid(kind, null_mut(), sid.as_mut_ptr().cast(), &mut length) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

fn local_system_sid() -> io::Result<[u32; SID_WORDS]> {
    well_known_sid(WinLocalSystemSid)
}

/// Whether the process token for `pid` is elevated (High integrity with the
/// Administrators token enabled, or LocalSystem).
pub fn process_is_elevated(pid: u32) -> io::Result<bool> {
    // SAFETY: OpenProcess returns a new handle owned by `process`.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let process = OwnedHandle::new(process)?;
    let mut token = null_mut();
    // SAFETY: `process` has query-limited access; `token` is a writable slot.
    if unsafe { OpenProcessToken(process.raw(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle::new(token)?;
    let user = TokenUserSid::from_token(token.raw())?;
    let system_sid = local_system_sid()?;
    // SAFETY: both SIDs are valid for the duration of the call.
    if unsafe { EqualSid(user.sid(), system_sid.as_ptr().cast_mut().cast()) } != 0 {
        return Ok(true);
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0u32;
    // SAFETY: the caller-owned token is live and the output buffer is sized
    // for TOKEN_ELEVATION.
    if unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let admin_sid = well_known_sid(WinBuiltinAdministratorsSid)?;
    let admin_sid_ptr: PSID = admin_sid.as_ptr().cast_mut().cast();
    let mut groups_length = 0u32;
    // SAFETY: first call only queries the required buffer length.
    unsafe { GetTokenInformation(token.raw(), TokenGroups, null_mut(), 0, &mut groups_length) };
    if groups_length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut groups_buffer = vec![0usize; (groups_length as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the buffer is at least `groups_length` bytes and word aligned;
    // GetTokenInformation writes a TOKEN_GROUPS into it on success.
    if unsafe {
        GetTokenInformation(
            token.raw(),
            TokenGroups,
            groups_buffer.as_mut_ptr().cast(),
            groups_length,
            &mut groups_length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if groups_buffer.len() < size_of::<TOKEN_GROUPS>().div_ceil(size_of::<usize>()) {
        return Err(io::Error::other("token groups buffer is too small"));
    }
    let groups = groups_buffer.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: `groups` points into the live TOKEN_GROUPS buffer, and each
    // GroupCount entry was copied by GetTokenInformation above.
    let enabled_admin = unsafe {
        let group_count = (*groups).GroupCount as usize;
        (0..group_count).any(|index| {
            let group = &*(*groups).Groups.as_ptr().add(index);
            EqualSid(group.Sid, admin_sid_ptr) != 0
                && (group.Attributes & SE_GROUP_ENABLED as u32) != 0
                && (group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY as u32) == 0
        })
    };
    Ok(elevation.TokenIsElevated != 0 && enabled_admin)
}

/// Whether the process token for `pid` belongs to LocalSystem.
fn server_token_is_local_system(pid: u32) -> io::Result<bool> {
    // SAFETY: OpenProcess returns a new handle owned by `server`.
    let server = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let server = OwnedHandle::new(server)?;
    let mut token = null_mut();
    // SAFETY: `server` holds PROCESS_QUERY_LIMITED_INFORMATION, which permits
    // opening its token for TOKEN_QUERY; `token` is a writable HANDLE slot.
    if unsafe { OpenProcessToken(server.raw(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle::new(token)?;
    let user = TokenUserSid::from_token(token.raw())?;
    let system_sid = local_system_sid()?;
    // SAFETY: both SIDs are valid for the duration of the call.
    Ok(unsafe { EqualSid(user.sid(), system_sid.as_ptr().cast_mut().cast()) } != 0)
}

/// Whether the pipe object is owned by LocalSystem.
fn pipe_owner_is_local_system(pipe: HANDLE) -> io::Result<bool> {
    let system_sid = local_system_sid()?;
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `pipe` is a connected client handle opened with READ_CONTROL
    // (part of CLIENT_ACCESS); the output pointers are writable. On success
    // Windows allocates `descriptor`, which is freed below.
    let result = unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32));
    }
    if owner.is_null() {
        // SAFETY: GetSecurityInfo allocated `descriptor` with LocalAlloc; it
        // is freed exactly once here.
        let _ = unsafe { LocalFree(descriptor) };
        return Err(io::Error::other("control pipe has no owner"));
    }
    // SAFETY: `owner` points into the descriptor returned above.
    let owned_by_system = unsafe { EqualSid(owner, system_sid.as_ptr().cast_mut().cast()) } != 0;
    // SAFETY: GetSecurityInfo allocated `descriptor` with LocalAlloc; it is
    // freed exactly once here.
    let _ = unsafe { LocalFree(descriptor) };
    Ok(owned_by_system)
}

fn server_not_local_system(server_pid: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("control pipe server pid {server_pid} is not LocalSystem"),
    )
}

/// Reject a pipe server that is not the LocalSystem daemon.
/// A local process can create another instance of the pipe name, so the DACL
/// alone does not authenticate the server. `SECURITY_IDENTIFICATION` on the
/// client prevents that server from impersonating this process; this check
/// ensures it is the privileged daemon instead. Any query or identity failure
/// is an error, never an accept.
fn verify_server_is_local_system(pipe: HANDLE) -> io::Result<()> {
    let mut server_pid = 0u32;
    // SAFETY: `pipe` is a connected client handle for the instance just
    // opened, and `server_pid` is a writable u32 slot.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    match server_token_is_local_system(server_pid) {
        Ok(true) => Ok(()),
        Ok(false) => Err(server_not_local_system(server_pid)),
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            // A medium-integrity client cannot open a SYSTEM service process
            // or its token. The pipe object's owner is the creating process's
            // token user, and only SYSTEM holds FILE_CREATE_PIPE_INSTANCE in
            // the production DACL, so a SYSTEM owner identifies the expected
            // server just as well.
            if pipe_owner_is_local_system(pipe)? {
                Ok(())
            } else {
                Err(server_not_local_system(server_pid))
            }
        }
        Err(error) => Err(error),
    }
}

fn client_identity(server: &NamedPipeServer) -> PeerIdentity {
    let mut pid = 0u32;
    // SAFETY: the handle is a connected server instance for this client.
    if unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as HANDLE, &mut pid) } == 0 {
        return PeerIdentity::default();
    }
    let exe = process_image(pid);
    let mut session_id = 0u32;
    // SAFETY: ProcessIdToSessionId writes one u32 into the provided slot.
    let session_id = if unsafe { ProcessIdToSessionId(pid, &mut session_id) } != 0 {
        Some(session_id)
    } else {
        None
    };
    PeerIdentity {
        pid: Some(pid),
        uid: None,
        exe,
        session_id,
    }
}

pub fn active_sessions() -> Vec<u32> {
    let mut sessions: *mut WTS_SESSION_INFOW = null_mut();
    let mut count = 0u32;
    // SAFETY: the out parameters are valid; WTS owns the returned array.
    let ok = unsafe { WTSEnumerateSessionsW(null_mut(), 0, 1, &mut sessions, &mut count) };
    let mut active = Vec::new();
    if ok != 0 && !sessions.is_null() {
        for index in 0..count as usize {
            // SAFETY: WTS allocated `count` initialized entries.
            let session = unsafe { &*sessions.add(index) };
            if session.State == WTSActive && session.SessionId != 0 {
                active.push(session.SessionId);
            }
        }
        // SAFETY: WTSEnumerateSessionsW allocated this array.
        unsafe { WTSFreeMemory(sessions.cast()) };
    }
    active.sort_unstable();
    active.dedup();
    active
}

fn preferred_active_session(sessions: Vec<u32>, console: u32) -> Option<u32> {
    if console != u32::MAX && sessions.contains(&console) {
        Some(console)
    } else {
        sessions.into_iter().next()
    }
}

pub fn active_session_id() -> Option<u32> {
    let sessions = active_sessions();
    // SAFETY: WTSGetActiveConsoleSessionId has no preconditions and returns
    // 0xFFFFFFFF when no active console session exists.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    preferred_active_session(sessions, console)
}

fn session_lock_state(flags: u32) -> Option<bool> {
    match flags {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        // UNKNOWN (0xFFFF_FFFF) or an unexpected value must fail closed;
        // treating it as unlocked would open the lock gate.
        _ => None,
    }
}

/// Whether the session's input desktop is locked. `None` means the query is
/// unavailable and callers must fail closed.
pub fn session_locked(session: u32) -> Option<bool> {
    let mut buffer: *mut u16 = null_mut();
    let mut bytes = 0u32;
    // SAFETY: the out parameters are valid; WTS owns the returned buffer.
    let ok = unsafe {
        WTSQuerySessionInformationW(
            null_mut(),
            session,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    };
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let result = if bytes as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: the buffer is at least a full WTSINFOEXW; `read_unaligned`
        // avoids assuming 8-byte alignment on a `*mut u16` WTS buffer.
        let info = unsafe { std::ptr::read_unaligned(buffer.cast::<WTSINFOEXW>()) };
        if info.Level == 1 {
            // SAFETY: Level 1 selects the level-1 arm of the union.
            let flags = unsafe { info.Data.WTSInfoExLevel1.SessionFlags } as u32;
            session_lock_state(flags)
        } else {
            None
        }
    } else {
        None
    };
    // SAFETY: WTSQuerySessionInformationW allocated this buffer.
    unsafe { WTSFreeMemory(buffer.cast()) };
    result
}

/// Kill-on-close Job Object that owns every per-session helper process.
/// Dropping this handle (service exit, including panic unwinding) makes the
/// kernel terminate any helper still in the job, so a crashed service cannot
/// leave orphaned hooks holding the interactive desktop.
pub struct HelperJob {
    job: OwnedHandle,
}

// SAFETY: the job handle is an owned kernel object that may be moved to
// another thread; the receiving thread owns the only close action.
unsafe impl Send for HelperJob {}
// SAFETY: the job handle is an owned kernel object that may be referenced from
// any thread; Win32 job APIs accept the raw handle without mutable aliasing.
unsafe impl Sync for HelperJob {}

impl HelperJob {
    pub fn new() -> io::Result<Self> {
        // SAFETY: an unnamed job object with default security attributes.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        let job = OwnedHandle::new(job)?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `limits` is a fully initialized extended limit structure
        // for the requested information class.
        let configured = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { job })
    }

    /// Launch an executable as the logged-on user in an interactive session
    /// and assign it to this kill-on-close job object.
    pub fn spawn_session_process(
        &self,
        exe: &Path,
        args: &[OsString],
        session: u32,
    ) -> io::Result<SessionHelper> {
        spawn_session_process(self, exe, args, session)
    }

    /// Launch an executable from the current process token and assign it to
    /// this kill-on-close job object.
    pub fn spawn_process_in_job(&self, exe: &Path, args: &[OsString]) -> io::Result<SessionHelper> {
        spawn_process_in_job(self, exe, args)
    }

    /// Terminate every process still assigned to this job object.
    pub fn terminate_processes(&self) -> io::Result<()> {
        // SAFETY: the job handle is owned by this object and remains valid for
        // the duration of the call.
        let terminated = unsafe { TerminateJobObject(self.job.raw(), 1) };
        if terminated == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// A helper process started in an interactive session.
/// The retained process handle means liveness checks, bounded waits, and
/// termination cannot hit a recycled PID.
pub struct SessionHelper {
    pid: u32,
    process: OwnedHandle,
    pipe: PathBuf,
    privileged: bool,
}

impl SessionHelper {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Named pipe owned by this helper instance.
    pub fn pipe(&self) -> &Path {
        &self.pipe
    }

    /// Whether this helper was launched in privileged LocalSystem mode.
    pub fn privileged(&self) -> bool {
        self.privileged
    }

    /// Whether the process is still running.
    pub fn is_alive(&self) -> bool {
        // SAFETY: the retained handle refers to a live process object.
        unsafe { WaitForSingleObject(self.process.raw(), 0) == WAIT_TIMEOUT }
    }

    /// Wait up to `timeout` for the process to exit. Returns `true` when it
    /// has exited; `false` means the bounded wait elapsed.
    pub fn wait_for_exit(&self, timeout: Duration) -> bool {
        let millis = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        // SAFETY: the retained handle refers to a live process object.
        unsafe { WaitForSingleObject(self.process.raw(), millis) == WAIT_OBJECT_0 }
    }

    /// Terminate the process. Safe to call after it already exited.
    pub fn terminate(&self) {
        // SAFETY: CreateProcessAsUserW grants full process access on the
        // retained handle.
        let _ = unsafe { TerminateProcess(self.process.raw(), 1) };
    }

    /// Exit code of the process once it has terminated.
    pub fn exit_code(&self) -> Option<u32> {
        let mut code = 0u32;
        // SAFETY: the retained handle refers to a live process object and the
        // out slot is valid.
        let ok = unsafe { GetExitCodeProcess(self.process.raw(), &mut code) };
        (ok != 0).then_some(code)
    }
}

/// Environment block returned by `CreateEnvironmentBlock`, freed exactly
/// once on every exit path.
struct EnvironmentBlock(*mut c_void);

impl Drop for EnvironmentBlock {
    fn drop(&mut self) {
        // SAFETY: the pointer came from CreateEnvironmentBlock.
        let _ = unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

#[allow(clippy::too_many_arguments)]
fn helper_command_line(
    helper: &Path,
    pipe: &Path,
    session: Option<u32>,
    require_exe: Option<&Path>,
    require_pid: Option<u32>,
    require_signature: bool,
    privileged: bool,
    allow_secure_desktop: bool,
) -> Vec<u16> {
    let mut arguments: Vec<OsString> = vec![
        helper.as_os_str().to_owned(),
        OsString::from("--pipe"),
        pipe.as_os_str().to_owned(),
    ];
    if let Some(session) = session {
        arguments.push(OsString::from("--session"));
        arguments.push(OsString::from(session.to_string()));
    }
    if let Some(exe) = require_exe {
        arguments.push(OsString::from("--require-exe"));
        arguments.push(exe.as_os_str().to_owned());
    }
    if let Some(pid) = require_pid {
        arguments.push(OsString::from("--require-pid"));
        arguments.push(OsString::from(pid.to_string()));
    }
    if require_signature {
        arguments.push(OsString::from("--require-signature"));
    }
    if privileged {
        arguments.push(OsString::from("--privileged"));
        if allow_secure_desktop {
            arguments.push(OsString::from("--allow-secure-desktop"));
        }
    }
    let mut command: Vec<u16> = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if index > 0 {
            command.push(u16::from(b' '));
        }
        append_arg(&mut command, &wide_units(argument.as_os_str()));
    }
    command.push(0);
    command
}

fn close_helper_thread(handle: HANDLE) {
    if !handle.is_null() {
        // SAFETY: CreateProcessAsUserW/CreateProcessW returned this owned
        // thread handle.
        unsafe { CloseHandle(handle) };
    }
}

fn attach_helper_to_job(
    job: &HelperJob,
    process_info: PROCESS_INFORMATION,
    kind: &str,
    pipe: &Path,
    privileged: bool,
) -> io::Result<SessionHelper> {
    let pid = process_info.dwProcessId;
    let process = match OwnedHandle::new(process_info.hProcess) {
        Ok(process) => process,
        Err(error) => {
            close_helper_thread(process_info.hThread);
            return Err(error);
        }
    };
    // Assign while the helper is still suspended, so it cannot spawn a child
    // or observe the desktop before it is inside the kill-on-close job.
    // SAFETY: the job and process handles are live.
    if unsafe { AssignProcessToJobObject(job.job.raw(), process.raw()) } == 0 {
        let error = io::Error::last_os_error();
        // SAFETY: the helper is suspended and must not outlive a failed
        // assignment.
        let _ = unsafe { TerminateProcess(process.raw(), 1) };
        close_helper_thread(process_info.hThread);
        return Err(io::Error::new(
            error.kind(),
            format!("cannot assign the {kind} helper to the job object: {error}"),
        ));
    }
    if process_info.hThread.is_null() {
        // SAFETY: the helper is still suspended and unusable.
        let _ = unsafe { TerminateProcess(process.raw(), 1) };
        return Err(io::Error::other("helper process has no thread handle"));
    }
    // SAFETY: the thread belongs to the process just created; the process
    // handle keeps it alive until here.
    let resumed = unsafe { ResumeThread(process_info.hThread) };
    close_helper_thread(process_info.hThread);
    if resumed == u32::MAX {
        let error = io::Error::last_os_error();
        // SAFETY: the helper is still suspended and unusable.
        let _ = unsafe { TerminateProcess(process.raw(), 1) };
        return Err(error);
    }
    Ok(SessionHelper {
        pid,
        process,
        pipe: pipe.to_path_buf(),
        privileged,
    })
}

/// Build a NUL-terminated command line from an executable and its arguments.
fn process_command_line(exe: &OsStr, args: &[OsString]) -> Vec<u16> {
    let mut command: Vec<u16> = Vec::new();
    let arguments = std::iter::once(exe).chain(args.iter().map(OsString::as_os_str));
    for (index, argument) in arguments.enumerate() {
        if index > 0 {
            command.push(u16::from(b' '));
        }
        append_arg(&mut command, &wide_units(argument));
    }
    command.push(0);
    command
}

/// Create a process in an interactive session with the logged-on user's
/// token, environment, and default desktop. The process starts suspended so
/// the caller can assign it to a job before it runs.
fn create_process_as_session_user(
    exe: &Path,
    command: &mut [u16],
    session: u32,
) -> io::Result<PROCESS_INFORMATION> {
    if session == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "interactive session is required",
        ));
    }
    let mut token = null_mut();
    // SAFETY: WTSQueryUserToken returns a new primary token for the session.
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle::new(token)?;

    // A service starts with the LocalSystem environment. The child must see
    // the target user's profile and APPDATA instead.
    let mut environment = null_mut();
    // SAFETY: the token is a primary user token; the returned block is
    // released by EnvironmentBlock.
    if unsafe { CreateEnvironmentBlock(&mut environment, token.raw(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let environment = EnvironmentBlock(environment);
    let application = wide(exe.as_os_str());
    let mut desktop = wide(OsStr::new(r"winsta0\default"));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..STARTUPINFOW::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // SAFETY: all buffers are NUL-terminated and live for the call; the
    // returned process/thread handles are owned or closed by the caller.
    let created = unsafe {
        CreateProcessAsUserW(
            token.raw(),
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            environment.0.cast_const(),
            null(),
            &startup,
            &mut process_info,
        )
    };
    // Capture the error before DestroyEnvironmentBlock can overwrite it.
    let create_error = io::Error::last_os_error();
    drop(environment);
    if created == 0 {
        return Err(create_error);
    }
    Ok(process_info)
}

/// Start the per-session helper with the active user's token. The service
/// runs as LocalSystem in Session 0; this is the only process that must cross
/// into an interactive session. The helper is assigned to `job` before this
/// returns, and a failed assignment terminates it instead of leaving an
/// unmanaged process behind.
pub fn spawn_session_helper(
    job: &HelperJob,
    helper: &Path,
    pipe: &Path,
    session: u32,
    require_exe: Option<&Path>,
    require_pid: Option<u32>,
    require_signature: bool,
) -> io::Result<SessionHelper> {
    let mut command = helper_command_line(
        helper,
        pipe,
        Some(session),
        require_exe,
        require_pid,
        require_signature,
        false,
        false,
    );
    let process_info = create_process_as_session_user(helper, &mut command, session)?;
    attach_helper_to_job(job, process_info, "session", pipe, false)
}

/// Launch an arbitrary executable as the logged-on user in an interactive
/// session and assign it to `job` before it starts running. The returned
/// `SessionHelper` retains the process handle; its `pipe` is empty because no
/// control pipe is attached to this generic launch.
pub fn spawn_session_process(
    job: &HelperJob,
    exe: &Path,
    args: &[OsString],
    session: u32,
) -> io::Result<SessionHelper> {
    let mut command = process_command_line(exe.as_os_str(), args);
    let process_info = create_process_as_session_user(exe, &mut command, session)?;
    attach_helper_to_job(job, process_info, "session", Path::new(""), false)
}

/// Launch an executable from the current process token and assign it to
/// `job` before it starts running. The returned `SessionHelper` retains the
/// process handle; its `pipe` is empty because no control pipe is attached.
pub fn spawn_process_in_job(
    job: &HelperJob,
    exe: &Path,
    args: &[OsString],
) -> io::Result<SessionHelper> {
    let mut command = process_command_line(exe.as_os_str(), args);
    let application = wide(exe.as_os_str());
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..STARTUPINFOW::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // SAFETY: all buffers are NUL-terminated and live for the call; the
    // returned process/thread handles are owned or closed by the caller.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            null(),
            null(),
            &startup,
            &mut process_info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    attach_helper_to_job(job, process_info, "session", Path::new(""), false)
}

fn helper_privilege_is_retained(
    entry: &LUID_AND_ATTRIBUTES,
    keep: &[windows_sys::Win32::Foundation::LUID],
) -> bool {
    !keep
        .iter()
        .any(|kept| kept.LowPart == entry.Luid.LowPart && kept.HighPart == entry.Luid.HighPart)
}

/// Build the delete-privilege list for the privileged session helper.
///
/// The helper runs as a restricted LocalSystem token in the interactive
/// session. Every optional administrative privilege is deleted except:
/// - `SeChangeNotifyPrivilege`, required for ordinary path traversal; and
/// - `SeTcbPrivilege`, required narrowly by the `WTSQueryUserToken` session
///   lock fallback when direct `LockWorkStation` fails. The fallback enables
///   it only around that call and disables it immediately afterwards; no
///   other helper operation consults it.
fn privileged_helper_privileges_to_delete(primary: HANDLE) -> io::Result<Vec<LUID_AND_ATTRIBUTES>> {
    let mut length = 0u32;
    // SAFETY: first call queries the required buffer length only.
    unsafe { GetTokenInformation(primary, TokenPrivileges, null_mut(), 0, &mut length) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the word-aligned buffer is at least `length` bytes and the
    // token handle has TOKEN_QUERY access.
    if unsafe {
        GetTokenInformation(
            primary,
            TokenPrivileges,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful TokenPrivileges query wrote a TOKEN_PRIVILEGES
    // header followed by `PrivilegeCount` LUID_AND_ATTRIBUTES entries.
    let privileges = unsafe { &*buffer.as_ptr().cast::<TOKEN_PRIVILEGES>() };
    let count = privileges.PrivilegeCount as usize;
    // SAFETY: the buffer length returned by Windows covers all entries; the
    // fixed array in TOKEN_PRIVILEGES is the first entry's storage.
    let entries = unsafe { std::slice::from_raw_parts(privileges.Privileges.as_ptr(), count) };
    let mut tcb = windows_sys::Win32::Foundation::LUID {
        LowPart: 0,
        HighPart: 0,
    };
    let mut change_notify = windows_sys::Win32::Foundation::LUID {
        LowPart: 0,
        HighPart: 0,
    };
    // SAFETY: both names are static NUL-terminated UTF-16 strings and the
    // output LUIDs are writable stack slots.
    let tcb_ok = unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_TCB_NAME, &mut tcb) };
    if tcb_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: same contract as the SeTcb lookup above.
    let change_ok = unsafe {
        LookupPrivilegeValueW(std::ptr::null(), SE_CHANGE_NOTIFY_NAME, &mut change_notify)
    };
    if change_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let keep = [tcb, change_notify];
    Ok(entries
        .iter()
        .filter(|entry| helper_privilege_is_retained(entry, &keep))
        .map(|entry| LUID_AND_ATTRIBUTES {
            Luid: entry.Luid,
            Attributes: 0,
        })
        .collect())
}

/// Start the privileged per-session helper from the LocalSystem service. The
/// service token is duplicated as a primary token, assigned to `session`, and
/// used with `CreateProcessAsUserW`; the helper listens on a SYSTEM-only pipe.
/// The process starts suspended, joins the kill-on-close job, then resumes.
#[allow(clippy::too_many_arguments)]
pub fn spawn_privileged_session_helper(
    job: &HelperJob,
    helper: &Path,
    pipe: &Path,
    session: u32,
    require_exe: Option<&Path>,
    require_pid: Option<u32>,
    require_signature: bool,
    allow_secure_desktop: bool,
) -> io::Result<SessionHelper> {
    if session == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "privileged helper must run in an interactive session",
        ));
    }
    if !process_is_local_system() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "privileged helper launch requires a LocalSystem service",
        ));
    }
    let mut own_token = null_mut();
    // SAFETY: the current process pseudo-handle is valid and `own_token` is a
    // writable HANDLE slot.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut own_token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let own_token = OwnedHandle::new(own_token)?;
    let mut primary = null_mut();
    // SAFETY: `own_token` is a live process token; the duplicate is returned in
    // `primary` and owned below.
    if unsafe {
        DuplicateTokenEx(
            own_token.raw(),
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let primary = OwnedHandle::new(primary)?;
    // Delete every optional privilege from the child while keeping its
    // LocalSystem identity and session. SeChangeNotify stays for ordinary
    // path traversal; SeTcb is retained narrowly for the remote-lock
    // session-user fallback and is only enabled around WTSQueryUserToken.
    // Input injection and desktop switching need the interactive session,
    // not the service's administrative privileges.
    let delete_privileges = privileged_helper_privileges_to_delete(primary.raw())?;
    let delete_count = u32::try_from(delete_privileges.len())
        .map_err(|_| io::Error::other("token privilege count overflow"))?;
    let mut restricted = null_mut();
    // SAFETY: `primary` is a live primary token; the delete array and counts
    // describe the unnecessary optional privileges enumerated above.
    if unsafe {
        CreateRestrictedToken(
            primary.raw(),
            0,
            0,
            null(),
            delete_count,
            delete_privileges.as_ptr(),
            0,
            null(),
            &mut restricted,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let token = OwnedHandle::new(restricted)?;
    let session_value = session;
    // SAFETY: TokenSessionId reads one DWORD from `session_value`.
    if unsafe {
        SetTokenInformation(
            token.raw(),
            TokenSessionId,
            (&session_value as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut environment = null_mut();
    // SAFETY: `token` is a primary token; the returned block is released by
    // EnvironmentBlock.
    if unsafe { CreateEnvironmentBlock(&mut environment, token.raw(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let environment = EnvironmentBlock(environment);
    let mut command = helper_command_line(
        helper,
        pipe,
        Some(session),
        require_exe,
        require_pid,
        require_signature,
        true,
        allow_secure_desktop,
    );
    let application = wide(helper.as_os_str());
    let mut desktop = wide(OsStr::new(r"winsta0\default"));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..STARTUPINFOW::default()
    };
    let mut process_info = PROCESS_INFORMATION::default();
    // SAFETY: all buffers are NUL-terminated and live for the call; the
    // returned process/thread handles are owned or closed below.
    let created = unsafe {
        CreateProcessAsUserW(
            token.raw(),
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            environment.0.cast_const(),
            null(),
            &startup,
            &mut process_info,
        )
    };
    let create_error = io::Error::last_os_error();
    drop(environment);
    if created == 0 {
        return Err(create_error);
    }
    attach_helper_to_job(job, process_info, "privileged session", pipe, true)
}

pub fn process_alive(pid: u32) -> bool {
    // SAFETY: OpenProcess returns a new handle closed by OwnedHandle.
    let process = unsafe { OpenProcess(0x0010_0000, 0, pid) };
    let Ok(process) = OwnedHandle::new(process) else {
        return false;
    };
    // SAFETY: the handle has SYNCHRONIZE access.
    unsafe { WaitForSingleObject(process.raw(), 0) == WAIT_TIMEOUT }
}

pub fn terminate_process(pid: u32) {
    // SAFETY: OpenProcess returns a new handle closed by OwnedHandle.
    let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    let Ok(process) = OwnedHandle::new(process) else {
        return;
    };
    // SAFETY: the handle was opened for PROCESS_TERMINATE.
    let _ = unsafe { windows_sys::Win32::System::Threading::TerminateProcess(process.raw(), 1) };
}

fn process_image(pid: u32) -> Option<PathBuf> {
    // SAFETY: OpenProcess returns a new handle that OwnedHandle closes.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let process = OwnedHandle::new(process).ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    // SAFETY: the buffer is valid for `length` UTF-16 code units.
    let result = unsafe {
        QueryFullProcessImageNameW(
            process.raw(),
            PROCESS_NAME_WIN32,
            buffer.as_mut_ptr(),
            &mut length,
        )
    };
    if result == 0 || length == 0 {
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&buffer[..length as usize]));
    std::fs::canonicalize(path).ok()
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// UTF-16 code units without the terminator, for command-line quoting.
fn wide_units(value: &OsStr) -> Vec<u16> {
    value.encode_wide().collect()
}

/// Whether a read failed because the other end closed the pipe.
fn is_disconnect(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code)
            if code == ERROR_BROKEN_PIPE as i32 || code == ERROR_PIPE_NOT_CONNECTED as i32
    )
}

/// Kernel handle owned by a Rust value and closed exactly once.
struct OwnedHandle(HANDLE);

// SAFETY: a kernel handle is just a process-wide reference to a kernel
// object that may be moved between threads; CloseHandle still runs once.
unsafe impl Send for OwnedHandle {}
// SAFETY: methods only read the handle value and pass it to thread-safe Win32
// APIs; sharing an immutable handle reference across threads has no data race.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: OwnedHandle owns a live kernel handle; it is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Blocking named-pipe client with bounded overlapped reads and writes.
pub(super) struct BlockingStream {
    pipe: OwnedHandle,
    event: OwnedHandle,
    timeout: Duration,
}

impl BlockingStream {
    fn open(path: &Path, timeout: Duration) -> io::Result<Self> {
        let name = wide(path.as_os_str());
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        let handle = loop {
            // SAFETY: `name` is NUL-terminated and the remaining arguments
            // request a synchronous-lifetime overlapped byte-mode client
            // handle without inheritance.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    CLIENT_ACCESS,
                    0,
                    null(),
                    OPEN_EXISTING,
                    CLIENT_OPEN_FLAGS,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                break handle;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
                return Err(error);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "control pipe is busy",
                ));
            }
            let millis = remaining.as_millis().min(u32::MAX as u128) as u32;
            // SAFETY: `name` is NUL-terminated; the wait is bounded.
            if unsafe { WaitNamedPipeW(name.as_ptr(), millis.max(1)) } == 0 {
                return Err(io::Error::last_os_error());
            }
        };
        let pipe = OwnedHandle::new(handle)?;
        // SAFETY: creates an unnamed manual-reset event owned by `event`.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        let event = OwnedHandle::new(event)?;
        Ok(Self {
            pipe,
            event,
            timeout,
        })
    }

    pub(super) fn connect(path: &Path, timeout: Duration) -> io::Result<Self> {
        let stream = Self::open(path, timeout)?;
        verify_server_is_local_system(stream.pipe.raw())?;
        Ok(stream)
    }

    pub(super) fn connect_user(
        path: &Path,
        expected_exe: &Path,
        expected_session: Option<u32>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let stream = Self::open(path, timeout)?;
        verify_server_image(stream.pipe.raw(), expected_exe, expected_session)?;
        Ok(stream)
    }

    /// Explicit custom endpoints may be served by either the verified
    /// LocalSystem service or a verified per-user portable node. Try the
    /// service identity first and, only for an identity rejection, verify the
    /// same already-opened pipe as a per-user node server.
    pub(super) fn connect_verified(
        path: &Path,
        user_exe: &Path,
        user_session: Option<u32>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let stream = Self::open(path, timeout)?;
        match verify_server_is_local_system(stream.pipe.raw()) {
            Ok(()) => Ok(stream),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                let Some(user_session) = user_session else {
                    return Err(error);
                };
                verify_server_image(stream.pipe.raw(), user_exe, Some(user_session))
                    .map_err(|_| error)?;
                Ok(stream)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.timeout = timeout;
        Ok(())
    }

    pub(super) fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.overlapped(buffer.as_mut_ptr(), buffer.len(), false)
    }

    pub(super) fn write_all(&mut self, mut buffer: &[u8]) -> io::Result<()> {
        while !buffer.is_empty() {
            let written = self.overlapped(buffer.as_ptr().cast_mut(), buffer.len(), true)?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "control pipe closed while writing",
                ));
            }
            buffer = &buffer[written..];
        }
        Ok(())
    }

    fn overlapped(&mut self, buffer: *mut u8, length: usize, write: bool) -> io::Result<usize> {
        let length = u32::try_from(length)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "control I/O is too large"))?;
        let mut overlapped = OVERLAPPED {
            hEvent: self.event.raw(),
            ..OVERLAPPED::default()
        };
        // SAFETY: `event` is a valid manual-reset event owned by this stream.
        if unsafe { ResetEvent(self.event.raw()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut transferred = 0u32;
        // SAFETY: `buffer` is valid for `length` bytes for the duration of
        // the operation, `overlapped` is zeroed except for the event handle,
        // and both handles are owned by this stream.
        let started = unsafe {
            if write {
                WriteFile(
                    self.pipe.raw(),
                    buffer,
                    length,
                    &mut transferred,
                    &mut overlapped,
                )
            } else {
                ReadFile(
                    self.pipe.raw(),
                    buffer,
                    length,
                    &mut transferred,
                    &mut overlapped,
                )
            }
        };
        if started != 0 {
            return Ok(transferred as usize);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            if !write && is_disconnect(&error) {
                return Ok(0);
            }
            return Err(error);
        }
        let millis = self.timeout.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: the event and overlapped structure describe the pending
        // pipe operation.
        let wait = unsafe { WaitForSingleObject(self.event.raw(), millis.max(1)) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: cancel the pending operation and wait for it to finish
            // before `overlapped` is dropped.
            unsafe { CancelIoEx(self.pipe.raw(), &overlapped) };
            let mut transferred_after_cancel = 0u32;
            // SAFETY: the overlapped operation remains valid until this
            // blocking completion check returns.
            let completed = unsafe {
                GetOverlappedResult(
                    self.pipe.raw(),
                    &overlapped,
                    &mut transferred_after_cancel,
                    1,
                )
            } != 0;
            return cancelled_overlapped_outcome(completed, transferred_after_cancel);
        }
        // SAFETY: the event was signaled, so the operation has completed and
        // GetOverlappedResult fills in the transferred byte count.
        if unsafe { GetOverlappedResult(self.pipe.raw(), &overlapped, &mut transferred, 0) } == 0 {
            let error = io::Error::last_os_error();
            if !write && is_disconnect(&error) {
                return Ok(0);
            }
            return Err(error);
        }
        Ok(transferred as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_shutdown_line_matches_shutdown_event() {
        let line = std::str::from_utf8(clipboard_shutdown_line()).expect("ASCII shutdown line");
        assert_eq!(line, "{\"event\":\"shutdown\"}\n");
        let event: crate::ClipboardEvent =
            serde_json::from_str(line.trim_end()).expect("shutdown event JSON");
        assert_eq!(event, crate::ClipboardEvent::Shutdown);
        assert_eq!(
            format!(
                "{}\n",
                serde_json::to_string(&crate::ClipboardEvent::Shutdown).expect("json")
            ),
            line
        );
    }

    #[tokio::test]
    async fn shutdown_client_writes_shutdown_line_to_user_pipe() {
        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            let _ = connection.read_line(&mut line).await.expect("read line");
            line
        });
        let send_path = path.clone();
        let expected_pid = std::process::id();
        tokio::task::spawn_blocking(move || {
            send_clipboard_shutdown(&send_path, Duration::from_secs(2), expected_pid)
        })
        .await
        .expect("blocking send")
        .expect("send shutdown");
        let line = server.await.expect("server");
        assert_eq!(line, "{\"event\":\"shutdown\"}\n");
    }

    #[test]
    fn cancelled_overlapped_transfer_preserves_partial_bytes() {
        assert_eq!(
            cancelled_overlapped_outcome(true, 17).expect("partial read is data"),
            17
        );
        assert_eq!(
            cancelled_overlapped_outcome(true, 1).expect("one byte is data"),
            1
        );
        assert_eq!(
            cancelled_overlapped_outcome(false, 9)
                .expect("partial bytes survive a failed completion"),
            9
        );
        assert_eq!(
            cancelled_overlapped_outcome(true, 0)
                .expect_err("zero transferred bytes is a timeout")
                .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn privileged_helper_retains_only_tcb_and_change_notify() {
        let keep = [
            windows_sys::Win32::Foundation::LUID {
                LowPart: 10,
                HighPart: 0,
            },
            windows_sys::Win32::Foundation::LUID {
                LowPart: 11,
                HighPart: 0,
            },
        ];
        let entry = |low| LUID_AND_ATTRIBUTES {
            Luid: windows_sys::Win32::Foundation::LUID {
                LowPart: low,
                HighPart: 0,
            },
            Attributes: 0,
        };
        assert!(!helper_privilege_is_retained(&entry(10), &keep));
        assert!(!helper_privilege_is_retained(&entry(11), &keep));
        assert!(helper_privilege_is_retained(&entry(12), &keep));
    }

    #[test]
    fn token_user_sid_is_readable() {
        let token = process_token().expect("process token");
        let user = TokenUserSid::from_token(token.raw()).expect("token user");
        assert!(!user.sid().is_null());
        local_system_sid().expect("LocalSystem SID");
    }

    #[test]
    fn unknown_session_lock_state_fails_closed() {
        assert_eq!(session_lock_state(WTS_SESSIONSTATE_LOCK), Some(true));
        assert_eq!(session_lock_state(WTS_SESSIONSTATE_UNLOCK), Some(false));
        assert_eq!(session_lock_state(u32::MAX), None);
        assert_eq!(session_lock_state(7), None);
    }

    #[test]
    fn helper_job_drop_terminates_assigned_child() {
        let job = HelperJob::new().expect("job object");
        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| OsString::from("cmd.exe"));
        let mut command_text = OsString::from("\"");
        command_text.push(&comspec);
        command_text.push("\" /c ping -n 30 127.0.0.1 >nul");
        let mut command = wide(&command_text);
        let application = wide(&comspec);
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..STARTUPINFOW::default()
        };
        let mut process_info = PROCESS_INFORMATION::default();
        // SAFETY: all buffers live through CreateProcessW; the child starts
        // suspended and is assigned to the kill-on-close job before resume.
        let created = unsafe {
            windows_sys::Win32::System::Threading::CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                null(),
                null(),
                &startup,
                &mut process_info,
            )
        };
        assert_ne!(
            created,
            0,
            "CreateProcessW failed: {}",
            io::Error::last_os_error()
        );
        let child = attach_helper_to_job(
            &job,
            process_info,
            "test",
            Path::new(r"\\.\pipe\limina-test-helper"),
            false,
        )
        .expect("attach to job");
        assert!(child.is_alive());
        drop(job);
        assert!(
            child.wait_for_exit(Duration::from_secs(5)),
            "closing the kill-on-close job must terminate the helper child"
        );
    }

    #[test]
    fn client_access_cannot_create_pipe_instances() {
        assert_eq!(CLIENT_ACCESS & FILE_APPEND_DATA, 0);
        assert_ne!(SERVER_ACCESS & FILE_APPEND_DATA, 0);
    }

    #[tokio::test]
    async fn service_control_pipe_object_is_owned_by_local_system() {
        if !can_serve_system_pipe() {
            // Only a LocalSystem test process builds the service descriptor.
            return;
        }
        let path = unique_pipe();
        let listener = ControlListener::bind(&path).await.expect("bind");
        let pending = listener.pending.as_ref().expect("pending instance");
        assert!(
            pipe_owner_is_local_system(pending.as_raw_handle() as HANDLE)
                .expect("pipe owner query"),
            "service control pipe must be owned by LocalSystem"
        );
    }

    #[tokio::test]
    async fn client_rejects_non_system_server() {
        if process_is_local_system() {
            // The test process is LocalSystem, so it is a legitimate server
            // and cannot exercise the rejection path.
            return;
        }

        let (path, server) = spawn_non_system_server().await;
        let error = connect_stream(&path)
            .await
            .err()
            .expect("non-LocalSystem server must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            error.to_string().contains("not LocalSystem"),
            "rejection came from the server identity check, got: {error}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn current_user_pipe_accepts_verified_server_image() {
        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let exe = std::env::current_exe().expect("current exe");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let client = connect_user_stream(&path, &exe, current_session_id())
            .await
            .expect("verified per-user server");
        drop(client);
        server.await.expect("server");
    }

    #[tokio::test]
    async fn current_user_pipe_rejects_unexpected_server_image() {
        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let wrong = std::env::current_exe()
            .expect("current exe")
            .with_file_name("limina-node.exe");
        let error = connect_user_stream(&path, &wrong, current_session_id())
            .await
            .err()
            .expect("unexpected server image must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.abort();
    }

    #[tokio::test]
    async fn custom_explicit_pipe_accepts_only_verified_user_server() {
        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let exe = std::env::current_exe().expect("current exe");
        let session = current_session_id();
        let ok_path = path.clone();
        let ok_exe = exe.clone();
        let result = tokio::task::spawn_blocking(move || {
            BlockingStream::connect_verified(&ok_path, &ok_exe, session, Duration::from_secs(2))
                .map(|_stream| ())
        })
        .await
        .expect("blocking task");
        assert!(result.is_ok());
        server.await.expect("server");

        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let wrong = exe.with_file_name("limina-node.exe");
        let error = tokio::task::spawn_blocking(move || {
            BlockingStream::connect_verified(&path, &wrong, session, Duration::from_secs(2))
                .err()
                .expect("wrong server image must be rejected")
        })
        .await
        .expect("blocking task");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.abort();
    }

    #[tokio::test]
    async fn blocking_user_client_verifies_server_image_and_session() {
        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let exe = std::env::current_exe().expect("current exe");
        let session = current_session_id();
        let ok_path = path.clone();
        let ok_exe = exe.clone();
        let client = tokio::task::spawn_blocking(move || {
            crate::transport::BlockingControlClient::connect_user_with_timeout(
                &ok_path,
                &ok_exe,
                session,
                Duration::from_secs(2),
            )
            .map(|_client| ())
        })
        .await
        .expect("blocking task");
        assert!(client.is_ok());
        server.await.expect("server");

        let path = unique_pipe();
        let mut listener = bind_current_user(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            listener.accept().await.expect("accept");
        });
        let wrong = exe.with_file_name("limina-node.exe");
        let error = tokio::task::spawn_blocking(move || {
            crate::transport::BlockingControlClient::connect_user_with_timeout(
                &path,
                &wrong,
                session,
                Duration::from_secs(2),
            )
            .map(|_client| ())
            .expect_err("wrong image must be rejected")
        })
        .await
        .expect("blocking task");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.abort();
    }

    #[tokio::test]
    async fn blocking_client_rejects_non_system_server() {
        if process_is_local_system() {
            return;
        }

        let (path, server) = spawn_non_system_server().await;
        let error = tokio::task::spawn_blocking(move || {
            BlockingStream::connect(&path, Duration::from_secs(2))
                .err()
                .expect("non-LocalSystem server must be rejected")
        })
        .await
        .expect("blocking task");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            error.to_string().contains("not LocalSystem"),
            "rejection came from the server identity check, got: {error}"
        );
        server.abort();
    }

    #[test]
    fn preferred_active_session_uses_console_when_it_is_active() {
        assert_eq!(preferred_active_session(vec![1, 2], 2), Some(2));
        assert_eq!(preferred_active_session(vec![1, 2], u32::MAX), Some(1));
        assert_eq!(preferred_active_session(vec![1, 2], 3), Some(1));
        assert_eq!(preferred_active_session(vec![], 1), None);
    }

    async fn spawn_non_system_server() -> (PathBuf, tokio::task::JoinHandle<()>) {
        let path = unique_pipe();
        let mut listener = ControlListener::bind(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            if let Ok(mut connection) = listener.accept().await {
                let mut line = String::new();
                let _ = connection.read_line(&mut line).await;
            }
        });
        (path, server)
    }

    fn unique_pipe() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        PathBuf::from(format!(
            r"\\.\pipe\limina-ipc-windows-test-{}-{nanos}",
            std::process::id()
        ))
    }
}
