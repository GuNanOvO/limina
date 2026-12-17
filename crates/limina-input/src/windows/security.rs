//! Windows integrity and secure-desktop policy.
//! Pure comparisons stay platform neutral so Linux tests cover the decision
//! table; Win32 token/desktop queries live in the `win32` submodule.

use std::time::{Duration, Instant};

/// Token integrity levels relevant to UIPI. Ordering is policy, not SID
/// numeric order: higher levels can block injection from lower ones.
/// `MediumPlus` is a Medium token carrying `TokenUIAccess`, which can still
/// receive input a plain Medium process cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Integrity {
    Low,
    Medium,
    MediumPlus,
    High,
    System,
    Protected,
}

// Windows SDK integrity boundaries. The Windows target uses the canonical
// `windows_sys` constants; the platform-neutral test build mirrors them so the
// pure decision table is exercisable on Linux without a Win32 dependency.
#[cfg(target_os = "windows")]
mod rid {
    /// `SECURITY_MANDATORY_LOW_RID`.
    pub const LOW: u32 =
        windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_LOW_RID as u32;
    /// `SECURITY_MANDATORY_MEDIUM_RID`.
    pub const MEDIUM: u32 =
        windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_MEDIUM_RID as u32;
    /// `SECURITY_MANDATORY_HIGH_RID`.
    pub const HIGH: u32 =
        windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_HIGH_RID as u32;
    /// `SECURITY_MANDATORY_SYSTEM_RID`.
    pub const SYSTEM: u32 =
        windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_SYSTEM_RID as u32;
    /// `SECURITY_MANDATORY_PROTECTED_PROCESS_RID`.
    pub const PROTECTED: u32 =
        windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_PROTECTED_PROCESS_RID as u32;
}

#[cfg(not(target_os = "windows"))]
mod rid {
    // Mirrors of the Windows SDK values above, used only by the pure tests.
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
    pub const PROTECTED: u32 = 0x5000;
}

use rid::{HIGH, LOW, MEDIUM, PROTECTED, SYSTEM};

/// Map a token integrity RID onto the policy level.
///
/// Untrusted RIDs below `SECURITY_MANDATORY_LOW_RID` fold into `Low`; a Medium
/// token with `TokenUIAccess` is `MediumPlus`. This is pure so the boundary
/// table stays covered on every platform.
pub fn integrity_from_rid(rid: u32, ui_access: bool) -> Integrity {
    if rid < LOW {
        // Untrusted folds into Low.
        Integrity::Low
    } else if rid < MEDIUM {
        // Low integrity range [LOW, MEDIUM).
        Integrity::Low
    } else if rid < HIGH {
        if ui_access {
            Integrity::MediumPlus
        } else {
            Integrity::Medium
        }
    } else if rid < SYSTEM {
        Integrity::High
    } else if rid < PROTECTED {
        Integrity::System
    } else {
        Integrity::Protected
    }
}

/// A higher foreground integrity blocks lower-integrity injection. Unknown
/// levels do not decide here; `block_reason` converts unknown Win32 query
/// outcomes into a fail-closed reason.
pub fn blocks_capture(own: Option<Integrity>, foreground: Option<Integrity>) -> bool {
    match (own, foreground) {
        (Some(own), Some(foreground)) => foreground > own,
        _ => false,
    }
}

/// The interactive desktop is named `Default`; Winlogon/UAC secure desktops
/// are not. An empty name is treated as unknown, not as secure.
pub fn secure_desktop(name: &str) -> bool {
    !name.is_empty() && !name.eq_ignore_ascii_case("Default")
}

/// Result of querying the input desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopQuery {
    /// The desktop name was read successfully.
    Named(String),
    /// `OpenInputDesktop` failed with `ERROR_ACCESS_DENIED`.
    AccessDenied,
    /// Any other failure: the desktop cannot be named, so the state is unknown.
    Unavailable,
}

/// Result of querying the foreground window's integrity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundQuery {
    /// No foreground window exists; this is a normal desktop state.
    NoWindow,
    /// The foreground process integrity was read.
    Known(Integrity),
    /// `OpenProcess`/`OpenProcessToken` failed with `ERROR_ACCESS_DENIED`.
    AccessDenied,
    /// Any other query failure: the foreground integrity is unknown.
    Unavailable,
}

/// Policy result for one capture-security observation. Deterministic
/// boundaries (`Blocked`) fail closed immediately. A transient
/// `ForegroundQuery::Unavailable` is retried once before being confirmed as
/// blocked so a single destroyed-window race does not tear down live leases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureDecision {
    Ready,
    Blocked(String),
    Transient(String),
}

impl CaptureDecision {
    pub fn reason(self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::Blocked(reason) | Self::Transient(reason) => Some(reason),
        }
    }

    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }
}

/// Resolve a transient query failure with one immediate retry. Only two
/// consecutive transient failures confirm a block; a deterministic boundary
/// or ready result from the retry wins. Non-transient first results never call
/// `retry`.
pub fn confirm_transient(
    first: CaptureDecision,
    retry: impl FnOnce() -> CaptureDecision,
) -> CaptureDecision {
    match first {
        CaptureDecision::Transient(_) => match retry() {
            CaptureDecision::Transient(reason) => CaptureDecision::Blocked(reason),
            other => other,
        },
        other => other,
    }
}

#[derive(Debug, Clone)]
struct PendingTransient {
    first: CaptureDecision,
    retry_at: Instant,
}

/// Persistent state for one delayed transient confirmation.
///
/// The Windows helper loop races request handling against `next_event` in a
/// `select!`; any future that sleeps while holding the retry state can be
/// dropped by a concurrent request. Keeping the pending confirmation here
/// makes cancellation harmless: request handling can interrupt the wait and
/// the same pending retry resumes on the next loop turn.
#[derive(Debug, Default)]
pub struct TransientConfirmation {
    pending: Option<PendingTransient>,
}

impl TransientConfirmation {
    /// Begin a new observation if no transient confirmation is pending.
    /// Returns `Some` when the decision is final immediately.
    pub fn begin(
        &mut self,
        first: CaptureDecision,
        now: Instant,
        delay: Duration,
    ) -> Option<CaptureDecision> {
        if self.pending.is_some() {
            return None;
        }
        if first.is_transient() {
            self.pending = Some(PendingTransient {
                first,
                retry_at: now + delay,
            });
            None
        } else {
            Some(first)
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.retry_at)
    }

    /// Remove and return the pending first decision once its retry deadline
    /// has passed. Callers pass it to `confirm_transient` with their own
    /// evaluator, avoiding a borrow of both the state and the caller.
    pub fn take_due(&mut self, now: Instant) -> Option<CaptureDecision> {
        let due = self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.retry_at);
        if !due {
            return None;
        }
        self.pending.take().map(|pending| pending.first)
    }

    /// Resolve the pending confirmation once its retry deadline has passed.
    /// Returns `None` before the deadline or when nothing is pending.
    pub fn resolve_if_due(
        &mut self,
        now: Instant,
        retry: impl FnOnce() -> CaptureDecision,
    ) -> Option<CaptureDecision> {
        let first = self.take_due(now)?;
        Some(confirm_transient(first, retry))
    }
}

/// Combine the result of an impersonated `LockWorkStation` attempt with the
/// mandatory `RevertToSelf` call. A failed revert must never be hidden by a
/// lock failure or by the token handle being closed.
pub fn lock_after_impersonation(
    locked: std::io::Result<()>,
    reverted: std::io::Result<()>,
) -> std::io::Result<()> {
    match (locked, reverted) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(err)) => Err(err),
        (Err(err), Ok(())) => Err(err),
        (Err(locked), Err(revert)) => Err(std::io::Error::other(format!(
            "LockWorkStation failed ({locked}); RevertToSelf failed ({revert})"
        ))),
    }
}

/// Pure capture policy decision. See [`block_reason`] for the fail-closed view.
pub fn capture_decision_from_parts(
    desktop: DesktopQuery,
    own: Option<Integrity>,
    foreground: ForegroundQuery,
) -> CaptureDecision {
    match desktop {
        DesktopQuery::Named(name) if name.is_empty() => {
            return CaptureDecision::Blocked("input desktop name unavailable".to_owned());
        }
        DesktopQuery::Named(name) if secure_desktop(&name) => {
            return CaptureDecision::Blocked(format!("secure desktop: {name}"));
        }
        DesktopQuery::AccessDenied => {
            return CaptureDecision::Blocked("secure desktop (access denied)".to_owned());
        }
        DesktopQuery::Unavailable => {
            return CaptureDecision::Blocked("input desktop unavailable".to_owned());
        }
        DesktopQuery::Named(_) => {}
    }
    let Some(own) = own else {
        return CaptureDecision::Blocked("helper token integrity unavailable".to_owned());
    };
    match foreground {
        ForegroundQuery::NoWindow => CaptureDecision::Ready,
        ForegroundQuery::AccessDenied => CaptureDecision::Blocked(
            "foreground window has higher integrity or protected process".to_owned(),
        ),
        ForegroundQuery::Unavailable => {
            CaptureDecision::Transient("foreground window integrity unavailable".to_owned())
        }
        ForegroundQuery::Known(foreground) => {
            if blocks_capture(Some(own), Some(foreground)) {
                CaptureDecision::Blocked("foreground window has higher integrity".to_owned())
            } else {
                CaptureDecision::Ready
            }
        }
    }
}

/// Fail-closed capture policy. A secure or unreadable input desktop, an
/// unknown own integrity, or any unreadable foreground-process query blocks
/// capture. A missing foreground window is allowed because it is a normal
/// desktop state, not a failed query. Transient `Unavailable` results are
/// still mapped to a block here; callers that can retry use
/// [`capture_decision_from_parts`] / [`confirm_transient`].
pub fn block_reason(
    desktop: DesktopQuery,
    own: Option<Integrity>,
    foreground: ForegroundQuery,
) -> Option<String> {
    capture_decision_from_parts(desktop, own, foreground).reason()
}

/// Pure privileged-helper capture policy decision.
pub fn capture_decision_privileged_from_parts(
    desktop: DesktopQuery,
    own: Option<Integrity>,
    foreground: ForegroundQuery,
    allow_secure_desktop: bool,
) -> CaptureDecision {
    match &desktop {
        DesktopQuery::Named(name) if secure_desktop(name) => {
            if !allow_secure_desktop {
                return CaptureDecision::Blocked(format!("secure desktop: {name}"));
            }
            if own != Some(Integrity::System) {
                return CaptureDecision::Blocked("privileged helper is not LocalSystem".to_owned());
            }
            match foreground {
                ForegroundQuery::NoWindow => CaptureDecision::Ready,
                ForegroundQuery::AccessDenied => CaptureDecision::Blocked(
                    "foreground window is inaccessible or protected".to_owned(),
                ),
                ForegroundQuery::Unavailable => {
                    CaptureDecision::Transient("foreground window integrity unavailable".to_owned())
                }
                ForegroundQuery::Known(foreground) if blocks_capture(own, Some(foreground)) => {
                    CaptureDecision::Blocked("foreground window has higher integrity".to_owned())
                }
                ForegroundQuery::Known(_) => CaptureDecision::Ready,
            }
        }
        _ => capture_decision_from_parts(desktop, own, foreground),
    }
}

/// Policy for the explicitly privileged Windows helper. A secure desktop is
/// allowed only when the node opted in via remote unlock, the helper token is
/// System, and the foreground integrity query is known (fail closed).
pub fn block_reason_privileged(
    desktop: DesktopQuery,
    own: Option<Integrity>,
    foreground: ForegroundQuery,
    allow_secure_desktop: bool,
) -> Option<String> {
    capture_decision_privileged_from_parts(desktop, own, foreground, allow_secure_desktop).reason()
}

#[cfg(target_os = "windows")]
pub use win32::{
    attach_input_desktop_checked_with, capture_block_reason, capture_block_reason_privileged,
    capture_decision, capture_decision_privileged, lock_workstation, restore_default_desktop,
};

#[cfg(not(target_os = "windows"))]
pub fn capture_block_reason() -> Option<String> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn capture_decision() -> CaptureDecision {
    CaptureDecision::Ready
}

#[cfg(not(target_os = "windows"))]
pub fn capture_decision_privileged(_allow_secure_desktop: bool) -> CaptureDecision {
    CaptureDecision::Ready
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, GENERIC_ALL, GetLastError,
        HANDLE, HWND, LUID,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
        ImpersonateLoggedOnUser, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, RevertToSelf,
        SE_PRIVILEGE_ENABLED, SE_TCB_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_MANDATORY_LABEL,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
    };
    use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
        OpenDesktopW, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::{
        CaptureDecision, DesktopQuery, ForegroundQuery, Integrity, capture_decision_from_parts,
        capture_decision_privileged_from_parts, integrity_from_rid, lock_after_impersonation,
        secure_desktop,
    };

    // Win32_System_Shutdown is not enabled in the workspace feature set, so
    // declare the small user32 entry point directly. The function has no
    // preconditions and returns BOOL.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn LockWorkStation() -> i32;
    }

    fn access_denied(err: &io::Error) -> bool {
        err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
    }

    fn close(handle: HANDLE) {
        if !handle.is_null() {
            // SAFETY: every caller passes a handle it owns from OpenProcess,
            // OpenProcessToken, or OpenInputDesktop.
            unsafe { CloseHandle(handle) };
        }
    }

    fn token_ui_access(token: HANDLE) -> Result<bool, bool> {
        let mut value = 0u32;
        let mut length = 0u32;
        // SAFETY: `token` is live and `value` is a writable u32; Win32 writes
        // one DWORD BOOL for TokenUIAccess.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUIAccess,
                (&mut value as *mut u32).cast(),
                std::mem::size_of_val(&value) as u32,
                &mut length,
            )
        };
        if ok == 0 {
            Err(access_denied(&io::Error::last_os_error()))
        } else {
            Ok(value != 0)
        }
    }

    /// `Err(true)` means access denied; `Err(false)` means any other failure.
    fn integrity_from_token(token: HANDLE) -> Result<Integrity, bool> {
        let mut length = 0u32;
        // SAFETY: first call only queries the required buffer length.
        unsafe { GetTokenInformation(token, TokenIntegrityLevel, null_mut(), 0, &mut length) };
        if length == 0 {
            return Err(access_denied(&io::Error::last_os_error()));
        }
        let mut buffer = vec![0usize; (length as usize).div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: the buffer is at least `length` bytes and word aligned;
        // GetTokenInformation writes a TOKEN_MANDATORY_LABEL on success.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        };
        if ok == 0 {
            return Err(access_denied(&io::Error::last_os_error()));
        }
        // SAFETY: the successful call wrote a TOKEN_MANDATORY_LABEL at the
        // start of the buffer, whose Label.Sid is valid while `buffer` lives.
        let label = unsafe { &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
        // SAFETY: the SID came from the token query above.
        let count = unsafe { *GetSidSubAuthorityCount(label.Label.Sid) };
        if count == 0 {
            return Err(false);
        }
        // SAFETY: the integrity level is the last subauthority of the SID.
        let level = unsafe { *GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)) };
        // Only a Medium token's UIAccess bit changes the policy level; querying
        // it for other levels would add a failure mode for no decision gain.
        let ui_access = if (super::MEDIUM..super::HIGH).contains(&level) {
            token_ui_access(token)?
        } else {
            false
        };
        Ok(integrity_from_rid(level, ui_access))
    }

    fn process_integrity(process: HANDLE) -> Result<Integrity, bool> {
        let mut token = null_mut();
        // SAFETY: `process` is a valid process handle and `token` is writable.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(access_denied(&io::Error::last_os_error()));
        }
        let integrity = integrity_from_token(token);
        close(token);
        integrity
    }

    fn current_integrity() -> Option<Integrity> {
        // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        process_integrity(process).ok()
    }

    fn foreground_query() -> ForegroundQuery {
        // SAFETY: GetForegroundWindow has no preconditions; a null result has
        // no owning process.
        let window: HWND = unsafe { GetForegroundWindow() };
        if window.is_null() {
            return ForegroundQuery::NoWindow;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is writable and the window handle is valid.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        if pid == 0 {
            // The window was destroyed between the two calls. This is a
            // normal transient desktop state, not an unreadable integrity
            // level; blocking here would tear down live leases for one tick.
            return ForegroundQuery::NoWindow;
        }
        // SAFETY: OpenProcess with query-limited access does not require
        // injection rights; the returned handle is closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return if access_denied(&io::Error::last_os_error()) {
                ForegroundQuery::AccessDenied
            } else {
                ForegroundQuery::Unavailable
            };
        }
        let integrity = process_integrity(process);
        close(process);
        match integrity {
            Ok(integrity) => ForegroundQuery::Known(integrity),
            Err(true) => ForegroundQuery::AccessDenied,
            Err(false) => ForegroundQuery::Unavailable,
        }
    }

    fn desktop_name(desktop: HDESK) -> io::Result<String> {
        let mut needed = 0u32;
        // SAFETY: first call queries the name buffer length.
        unsafe {
            GetUserObjectInformationW(desktop, UOI_NAME, null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u16; (needed as usize).div_ceil(2)];
        // SAFETY: the buffer is `needed` bytes and the desktop handle is live.
        let ok = unsafe {
            GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        Ok(String::from_utf16_lossy(&buffer[..length]))
    }

    fn input_desktop_name() -> io::Result<String> {
        // SAFETY: DESKTOP_READOBJECTS is the minimum access needed to read
        // the desktop object name.
        let desktop: HDESK = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        let name = desktop_name(desktop);
        // SAFETY: the desktop handle came from OpenInputDesktop.
        unsafe { CloseDesktop(desktop) };
        name
    }

    fn input_desktop_query() -> DesktopQuery {
        match input_desktop_name() {
            Ok(name) => DesktopQuery::Named(name),
            Err(err) if access_denied(&err) => DesktopQuery::AccessDenied,
            Err(_) => DesktopQuery::Unavailable,
        }
    }

    pub fn capture_decision() -> CaptureDecision {
        let desktop = input_desktop_query();
        // A secure desktop is already decisive; skip token queries that would
        // only fail on the Winlogon desktop.
        if let DesktopQuery::Named(name) = &desktop {
            if secure_desktop(name) {
                return capture_decision_from_parts(desktop, None, ForegroundQuery::NoWindow);
            }
        }
        capture_decision_from_parts(desktop, current_integrity(), foreground_query())
    }

    pub fn capture_decision_privileged(allow_secure_desktop: bool) -> CaptureDecision {
        // The helper attaches to the current input desktop before calling this
        // check, so the foreground query below runs on the same desktop named
        // by this single OpenInputDesktop handle.
        let desktop = input_desktop_query();
        capture_decision_privileged_from_parts(
            desktop,
            current_integrity(),
            foreground_query(),
            allow_secure_desktop,
        )
    }

    pub fn capture_block_reason() -> Option<String> {
        capture_decision().reason()
    }

    pub fn capture_block_reason_privileged(allow_secure_desktop: bool) -> Option<String> {
        capture_decision_privileged(allow_secure_desktop).reason()
    }

    fn lock_workstation_direct() -> io::Result<()> {
        // SAFETY: LockWorkStation takes no arguments and returns BOOL.
        if unsafe { LockWorkStation() } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Enable or disable `SeTcbPrivilege` on the current process token for
    /// the narrow `WTSQueryUserToken` section of the lock fallback. The
    /// privileged helper keeps this one privilege in its restricted token
    /// solely for the session-user lock fallback; all other optional
    /// privileges are deleted at launch.
    fn set_se_tcb_privilege(enabled: bool) -> io::Result<()> {
        // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        let mut token: HANDLE = null_mut();
        // SAFETY: `token` is a writable HANDLE slot and `process` is valid.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES, &mut token) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        // SAFETY: `luid` is writable and SE_TCB_NAME is a static UTF-16
        // NUL-terminated privilege name.
        let lookup = unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_TCB_NAME, &mut luid) };
        if lookup == 0 {
            let error = io::Error::last_os_error();
            close(token);
            return Err(error);
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: if enabled { SE_PRIVILEGE_ENABLED } else { 0 },
            }],
        };
        // SAFETY: the struct contains one LUID_AND_ATTRIBUTES and the token
        // handle has TOKEN_ADJUST_PRIVILEGES access.
        let adjusted =
            unsafe { AdjustTokenPrivileges(token, 0, &privileges, 0, null_mut(), null_mut()) };
        let mut result = Ok(());
        if adjusted == 0 {
            result = Err(io::Error::last_os_error());
        } else {
            // SAFETY: GetLastError reads the calling thread's last error.
            let code = unsafe { GetLastError() };
            if code == ERROR_NOT_ALL_ASSIGNED {
                result = Err(io::Error::from_raw_os_error(code as i32));
            }
        }
        close(token);
        result
    }

    fn revert_to_self() -> io::Result<()> {
        let mut last_error = None;
        for _ in 0..3 {
            // SAFETY: RevertToSelf has no arguments and returns BOOL.
            if unsafe { RevertToSelf() } != 0 {
                return Ok(());
            }
            last_error = Some(io::Error::last_os_error());
            std::thread::yield_now();
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("RevertToSelf failed")))
    }

    fn lock_workstation_as_session_user() -> io::Result<()> {
        let mut session = 0u32;
        // SAFETY: ProcessIdToSessionId writes one u32 into the provided slot.
        if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // The privileged helper's restricted token retains only SeTcb for
        // this fallback. Enable it only around the token query and restore
        // the token's previous disabled state immediately afterwards.
        set_se_tcb_privilege(true)?;
        let mut token: HANDLE = null_mut();
        // SAFETY: token is a writable HANDLE slot; success returns an owned
        // primary token for the active user of this session.
        let queried = unsafe { WTSQueryUserToken(session, &mut token) };
        let query_error = if queried == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        let disable_result = set_se_tcb_privilege(false);
        if let Some(error) = query_error {
            let _ = disable_result;
            return Err(error);
        }
        if let Err(error) = disable_result {
            close(token);
            return Err(error);
        }
        // SAFETY: token is a live token handle from WTSQueryUserToken.
        if unsafe { ImpersonateLoggedOnUser(token) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: token is owned by this function.
            close(token);
            return Err(error);
        }
        let locked = lock_workstation_direct();
        let reverted = revert_to_self();
        // SAFETY: token is owned by this function. Closing it never ends an
        // impersonation, so the revert result is combined explicitly below.
        close(token);
        lock_after_impersonation(locked, reverted)
    }

    /// Lock the interactive workstation from the session helper. The calling
    /// thread is moved to `WinSta0\Default` first; if the restricted
    /// LocalSystem helper token cannot lock directly, the session user's token
    /// is impersonated for the call and reverted immediately.
    pub fn lock_workstation() -> io::Result<()> {
        ensure_default_desktop()?;
        match lock_workstation_direct() {
            Ok(()) => Ok(()),
            Err(direct_error) => match lock_workstation_as_session_user() {
                Ok(()) => Ok(()),
                Err(fallback_error) => Err(io::Error::other(format!(
                    "LockWorkStation failed ({direct_error}); session-user fallback failed ({fallback_error})"
                ))),
            },
        }
    }

    fn ensure_default_desktop() -> io::Result<()> {
        // SAFETY: GetThreadDesktop returns the current thread's desktop handle
        // which must not be closed.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        if !current.is_null() {
            if let Ok(name) = desktop_name(current) {
                if name.eq_ignore_ascii_case("Default") {
                    return Ok(());
                }
            }
        }
        restore_default_desktop()
    }

    const DESKTOP_ACCESS: u32 = GENERIC_ALL;

    /// Open the input desktop once, validate its policy, optionally release
    /// state on the old desktop through `before_switch`, then attach the same
    /// handle to the calling thread. Checking the name and switching on the
    /// same handle removes the query/reopen race at a desktop transition.
    pub fn attach_input_desktop_checked_with<F: FnOnce(&str)>(
        allow_secure_desktop: bool,
        before_switch: F,
    ) -> io::Result<String> {
        // SAFETY: GENERIC_ALL is requested for the current input desktop and
        // the handle is closed on every exit path.
        let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_ACCESS) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        let name = match desktop_name(desktop) {
            Ok(name) => name,
            Err(err) => {
                // SAFETY: the handle came from OpenInputDesktop.
                unsafe { CloseDesktop(desktop) };
                return Err(err);
            }
        };
        if secure_desktop(&name) && !allow_secure_desktop {
            // SAFETY: the handle came from OpenInputDesktop.
            unsafe { CloseDesktop(desktop) };
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("secure desktop access disabled: {name}"),
            ));
        }
        // SAFETY: both handles are live desktop handles.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        let same = desktop_name(current)
            .map(|current| current.eq_ignore_ascii_case(&name))
            .unwrap_or(false);
        if same {
            // SAFETY: the handle came from OpenInputDesktop.
            unsafe { CloseDesktop(desktop) };
            return Ok(name);
        }
        before_switch(&name);
        // SAFETY: `desktop` is a live desktop handle; SetThreadDesktop does
        // not transfer ownership.
        let ok = unsafe { SetThreadDesktop(desktop) };
        let error = io::Error::last_os_error();
        // SAFETY: the handle came from OpenInputDesktop.
        unsafe { CloseDesktop(desktop) };
        if ok == 0 { Err(error) } else { Ok(name) }
    }

    /// Best-effort restore of the interactive default desktop on helper
    /// teardown. The caller ignores failure because the process is exiting or
    /// about to rebind and the next privileged injection revalidates.
    pub fn restore_default_desktop() -> io::Result<()> {
        let name: Vec<u16> = "Default\0".encode_utf16().collect();
        // SAFETY: `name` is NUL-terminated and the access mask is desktop
        // rights only.
        let desktop = unsafe { OpenDesktopW(name.as_ptr(), 0, 0, DESKTOP_ACCESS) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `desktop` is a live desktop handle.
        let ok = unsafe { SetThreadDesktop(desktop) };
        let error = io::Error::last_os_error();
        // SAFETY: SetThreadDesktop does not transfer handle ownership.
        unsafe { CloseDesktop(desktop) };
        if ok == 0 { Err(error) } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CaptureDecision, DesktopQuery, ForegroundQuery, Integrity, TransientConfirmation,
        block_reason, block_reason_privileged, blocks_capture, capture_decision_from_parts,
        capture_decision_privileged_from_parts, confirm_transient, integrity_from_rid,
        lock_after_impersonation, secure_desktop,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn transient_foreground_unavailable_requires_confirmation() {
        let default = || DesktopQuery::Named("Default".to_owned());
        let transient = capture_decision_from_parts(
            default(),
            Some(Integrity::Medium),
            ForegroundQuery::Unavailable,
        );
        assert!(transient.is_transient());
        let mut retries = 0;
        let recovered = confirm_transient(transient.clone(), || {
            retries += 1;
            capture_decision_from_parts(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::Known(Integrity::Medium),
            )
        });
        assert_eq!(retries, 1);
        assert_eq!(recovered, CaptureDecision::Ready);

        let confirmed = confirm_transient(transient.clone(), || {
            capture_decision_from_parts(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::Unavailable,
            )
        });
        assert!(matches!(confirmed, CaptureDecision::Blocked(_)));

        // Deterministic boundaries fail closed immediately with no retry.
        let mut immediate_retries = 0;
        let winlogon = capture_decision_from_parts(
            DesktopQuery::Named("Winlogon".to_owned()),
            Some(Integrity::Medium),
            ForegroundQuery::NoWindow,
        );
        let blocked = confirm_transient(winlogon, || {
            immediate_retries += 1;
            CaptureDecision::Ready
        });
        assert!(matches!(blocked, CaptureDecision::Blocked(_)));
        assert_eq!(immediate_retries, 0);

        let high = capture_decision_from_parts(
            default(),
            Some(Integrity::Medium),
            ForegroundQuery::Known(Integrity::High),
        );
        let blocked = confirm_transient(high, || {
            immediate_retries += 1;
            CaptureDecision::Ready
        });
        assert!(matches!(blocked, CaptureDecision::Blocked(_)));
        assert_eq!(immediate_retries, 0);

        let denied = capture_decision_from_parts(
            default(),
            Some(Integrity::Medium),
            ForegroundQuery::AccessDenied,
        );
        let blocked = confirm_transient(denied, || {
            immediate_retries += 1;
            CaptureDecision::Ready
        });
        assert!(matches!(blocked, CaptureDecision::Blocked(_)));
        assert_eq!(immediate_retries, 0);
    }

    #[test]
    fn privileged_transient_secure_desktop_unavailable_is_confirmable() {
        let desktop = || DesktopQuery::Named("Winlogon".to_owned());
        let first = capture_decision_privileged_from_parts(
            desktop(),
            Some(Integrity::System),
            ForegroundQuery::Unavailable,
            true,
        );
        assert!(first.is_transient());
        let resolved = confirm_transient(first, || {
            capture_decision_privileged_from_parts(
                desktop(),
                Some(Integrity::System),
                ForegroundQuery::Known(Integrity::System),
                true,
            )
        });
        assert_eq!(resolved, CaptureDecision::Ready);
        let high = capture_decision_privileged_from_parts(
            desktop(),
            Some(Integrity::System),
            ForegroundQuery::Known(Integrity::Protected),
            true,
        );
        assert!(matches!(high, CaptureDecision::Blocked(_)));
        let denied = capture_decision_privileged_from_parts(
            desktop(),
            Some(Integrity::System),
            ForegroundQuery::AccessDenied,
            true,
        );
        assert!(matches!(denied, CaptureDecision::Blocked(_)));
    }

    #[test]
    fn privileged_secure_desktop_requires_opt_in_and_system_integrity() {
        let secure = || DesktopQuery::Named("Winlogon".to_owned());
        assert_eq!(
            block_reason_privileged(
                secure(),
                Some(Integrity::System),
                ForegroundQuery::Known(Integrity::System),
                false
            ),
            Some("secure desktop: Winlogon".to_owned())
        );
        assert_eq!(
            block_reason_privileged(
                secure(),
                Some(Integrity::High),
                ForegroundQuery::Known(Integrity::System),
                true
            ),
            Some("privileged helper is not LocalSystem".to_owned())
        );
        assert!(
            block_reason_privileged(
                secure(),
                Some(Integrity::System),
                ForegroundQuery::AccessDenied,
                true
            )
            .is_some()
        );
        assert_eq!(
            block_reason_privileged(
                secure(),
                Some(Integrity::System),
                ForegroundQuery::Known(Integrity::System),
                true
            ),
            None
        );
    }

    #[test]
    fn higher_foreground_integrity_blocks_capture() {
        assert!(blocks_capture(
            Some(Integrity::Medium),
            Some(Integrity::High)
        ));
        assert!(blocks_capture(
            Some(Integrity::Low),
            Some(Integrity::Medium)
        ));
        assert!(!blocks_capture(
            Some(Integrity::High),
            Some(Integrity::Medium)
        ));
        assert!(!blocks_capture(
            Some(Integrity::Medium),
            Some(Integrity::Medium)
        ));
        assert!(blocks_capture(
            Some(Integrity::Medium),
            Some(Integrity::MediumPlus)
        ));
        assert!(blocks_capture(
            Some(Integrity::MediumPlus),
            Some(Integrity::High)
        ));
        assert!(!blocks_capture(
            Some(Integrity::MediumPlus),
            Some(Integrity::Medium)
        ));
        assert!(!blocks_capture(None, Some(Integrity::High)));
        assert!(!blocks_capture(Some(Integrity::Low), None));
    }

    #[test]
    fn integrity_rid_boundaries_follow_the_sdk_levels() {
        for (rid, ui_access, expected) in [
            (0x0000, false, Integrity::Low),
            (0x0fff, false, Integrity::Low),
            (0x1000, false, Integrity::Low),
            (0x1fff, false, Integrity::Low),
            (0x2000, false, Integrity::Medium),
            (0x2100, false, Integrity::Medium),
            (0x2100, true, Integrity::MediumPlus),
            (0x2fff, true, Integrity::MediumPlus),
            (0x3000, false, Integrity::High),
            (0x3fff, false, Integrity::High),
            (0x4000, false, Integrity::System),
            (0x5000, false, Integrity::Protected),
            (0x5000, true, Integrity::Protected),
        ] {
            assert_eq!(
                integrity_from_rid(rid, ui_access),
                expected,
                "rid={rid:#x} ui_access={ui_access}"
            );
        }
    }

    #[test]
    fn transient_confirmation_survives_interleaved_observations() {
        let mut state = TransientConfirmation::default();
        let start = Instant::now();
        let transient = CaptureDecision::Transient("foreground unavailable".to_owned());
        assert!(
            state
                .begin(transient.clone(), start, Duration::from_millis(30))
                .is_none()
        );
        assert!(state.is_pending());
        assert_eq!(state.deadline(), Some(start + Duration::from_millis(30)));

        // A concurrent request or tick can poll before the deadline without
        // losing the pending retry or starting a second evaluation.
        assert!(
            state
                .begin(
                    CaptureDecision::Ready,
                    start + Duration::from_millis(10),
                    Duration::from_millis(30)
                )
                .is_none()
        );
        assert!(
            state
                .resolve_if_due(start + Duration::from_millis(29), || CaptureDecision::Ready)
                .is_none()
        );
        assert!(state.is_pending());

        assert_eq!(
            state.resolve_if_due(start + Duration::from_millis(30), || {
                CaptureDecision::Ready
            }),
            Some(CaptureDecision::Ready)
        );
        assert!(!state.is_pending());
        assert!(
            state
                .resolve_if_due(start + Duration::from_millis(40), || CaptureDecision::Ready)
                .is_none()
        );

        // Two consecutive transient observations still confirm the block.
        assert!(
            state
                .begin(transient.clone(), start, Duration::from_millis(30))
                .is_none()
        );
        assert_eq!(
            state.resolve_if_due(start + Duration::from_millis(30), || {
                CaptureDecision::Transient("still unavailable".to_owned())
            }),
            Some(CaptureDecision::Blocked("still unavailable".to_owned()))
        );

        // Deterministic decisions do not enter the retry state.
        assert_eq!(
            state.begin(CaptureDecision::Ready, start, Duration::from_millis(30)),
            Some(CaptureDecision::Ready)
        );
        assert!(!state.is_pending());
    }

    #[test]
    fn lock_and_revert_results_never_hide_a_failed_revert() {
        assert!(lock_after_impersonation(Ok(()), Ok(())).is_ok());
        assert_eq!(
            lock_after_impersonation(Err(std::io::Error::other("lock failed")), Ok(()))
                .expect_err("lock failure is reported")
                .to_string(),
            "lock failed"
        );
        let revert_only =
            lock_after_impersonation(Ok(()), Err(std::io::Error::other("revert failed")))
                .expect_err("revert failure is reported");
        assert!(revert_only.to_string().contains("revert failed"));

        let combined = lock_after_impersonation(
            Err(std::io::Error::other("lock failed")),
            Err(std::io::Error::other("revert failed")),
        )
        .expect_err("both failures are reported")
        .to_string();
        assert!(combined.contains("lock failed"));
        assert!(combined.contains("revert failed"));
    }

    #[test]
    fn failed_queries_fail_closed() {
        let default = || DesktopQuery::Named("Default".to_owned());
        assert_eq!(
            block_reason(
                DesktopQuery::AccessDenied,
                Some(Integrity::Medium),
                ForegroundQuery::NoWindow
            ),
            Some("secure desktop (access denied)".to_owned())
        );
        assert!(
            block_reason(
                DesktopQuery::Unavailable,
                Some(Integrity::Medium),
                ForegroundQuery::NoWindow
            )
            .is_some()
        );
        assert!(
            block_reason(
                DesktopQuery::Named(String::new()),
                Some(Integrity::Medium),
                ForegroundQuery::NoWindow
            )
            .is_some(),
            "an empty desktop name is unknown and must fail closed"
        );
        assert!(
            block_reason_privileged(
                DesktopQuery::Named(String::new()),
                Some(Integrity::System),
                ForegroundQuery::Known(Integrity::System),
                true
            )
            .is_some(),
            "privileged capture must also fail closed on an empty desktop name"
        );
        assert!(block_reason(default(), None, ForegroundQuery::NoWindow).is_some());
        assert!(
            block_reason(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::AccessDenied
            )
            .is_some()
        );
        assert!(
            block_reason(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::Unavailable
            )
            .is_some()
        );
        // A missing foreground window and equal/lower integrity stay allowed.
        assert_eq!(
            block_reason(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::NoWindow
            ),
            None
        );
        assert_eq!(
            block_reason(
                default(),
                Some(Integrity::High),
                ForegroundQuery::Known(Integrity::Medium)
            ),
            None
        );
        assert!(
            block_reason(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::Known(Integrity::High)
            )
            .is_some()
        );
        assert!(
            block_reason(
                default(),
                Some(Integrity::Medium),
                ForegroundQuery::Known(Integrity::MediumPlus)
            )
            .is_some()
        );
    }

    #[test]
    fn only_non_default_desktops_are_secure() {
        assert!(!secure_desktop("Default"));
        assert!(!secure_desktop("default"));
        assert!(!secure_desktop(""));
        assert!(secure_desktop("Winlogon"));
        assert!(secure_desktop("Secure Desktop"));
    }
}
