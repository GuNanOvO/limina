//! Windows integrity and secure-desktop policy.
//! Pure comparisons stay platform neutral so Linux tests cover the decision
//! table; Win32 token/desktop queries live in the `win32` submodule.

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
}

#[cfg(not(target_os = "windows"))]
mod rid {
    // Mirrors of the Windows SDK values above, used only by the pure tests.
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
}

use rid::{HIGH, LOW, MEDIUM, SYSTEM};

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
    } else {
        Integrity::System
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

/// Fail-closed capture policy. A secure or unreadable input desktop, an
/// unknown own integrity, or any unreadable foreground-process query blocks
/// capture. A missing foreground window is allowed because it is a normal
/// desktop state, not a failed query.
pub fn block_reason(
    desktop: DesktopQuery,
    own: Option<Integrity>,
    foreground: ForegroundQuery,
) -> Option<String> {
    match desktop {
        DesktopQuery::Named(name) if secure_desktop(&name) => {
            return Some(format!("secure desktop: {name}"));
        }
        DesktopQuery::AccessDenied => {
            return Some("secure desktop (access denied)".to_owned());
        }
        DesktopQuery::Unavailable => {
            return Some("input desktop unavailable".to_owned());
        }
        DesktopQuery::Named(_) => {}
    }
    let Some(own) = own else {
        return Some("helper token integrity unavailable".to_owned());
    };
    match foreground {
        ForegroundQuery::NoWindow => None,
        ForegroundQuery::AccessDenied => {
            Some("foreground window has higher integrity or protected process".to_owned())
        }
        ForegroundQuery::Unavailable => Some("foreground window integrity unavailable".to_owned()),
        ForegroundQuery::Known(foreground) => blocks_capture(Some(own), Some(foreground))
            .then(|| "foreground window has higher integrity".to_owned()),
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
    match &desktop {
        DesktopQuery::Named(name) if secure_desktop(name) => {
            if !allow_secure_desktop {
                return Some(format!("secure desktop: {name}"));
            }
            if own != Some(Integrity::System) {
                return Some("privileged helper is not LocalSystem".to_owned());
            }
            match foreground {
                ForegroundQuery::NoWindow => None,
                ForegroundQuery::AccessDenied => {
                    Some("foreground window is inaccessible or protected".to_owned())
                }
                ForegroundQuery::Unavailable => {
                    Some("foreground window integrity unavailable".to_owned())
                }
                ForegroundQuery::Known(foreground) if blocks_capture(own, Some(foreground)) => {
                    Some("foreground window has higher integrity".to_owned())
                }
                ForegroundQuery::Known(_) => None,
            }
        }
        _ => block_reason(desktop, own, foreground),
    }
}

#[cfg(target_os = "windows")]
pub use win32::{
    attach_input_desktop, attach_input_desktop_checked, attach_input_desktop_for_release,
    capture_block_reason, capture_block_reason_privileged, current_input_desktop_name,
    restore_default_desktop,
};

#[cfg(not(target_os = "windows"))]
pub fn capture_block_reason() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GENERIC_ALL, HANDLE, HWND,
    };
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
    };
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
        DesktopQuery, ForegroundQuery, Integrity, block_reason, block_reason_privileged,
        integrity_from_rid, secure_desktop,
    };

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

    pub fn capture_block_reason() -> Option<String> {
        let desktop = input_desktop_query();
        // A secure desktop is already decisive; skip token queries that would
        // only fail on the Winlogon desktop.
        if let DesktopQuery::Named(name) = &desktop {
            if secure_desktop(name) {
                return block_reason(desktop, None, ForegroundQuery::NoWindow);
            }
        }
        block_reason(desktop, current_integrity(), foreground_query())
    }

    pub fn capture_block_reason_privileged(allow_secure_desktop: bool) -> Option<String> {
        let desktop = input_desktop_query();
        let secure = matches!(&desktop, DesktopQuery::Named(name) if secure_desktop(name));
        if secure && !allow_secure_desktop {
            return block_reason(desktop, None, ForegroundQuery::NoWindow);
        }
        // Foreground-window queries are per-desktop. On an opted-in secure
        // desktop, attach the runtime thread first so the integrity check sees
        // the actual Winlogon/UAC foreground; failure stays fail-closed.
        if secure || allow_secure_desktop {
            if let Err(err) = attach_input_desktop() {
                return Some(format!("input desktop unavailable: {err}"));
            }
        }
        block_reason_privileged(
            desktop,
            current_integrity(),
            foreground_query(),
            allow_secure_desktop,
        )
    }

    const DESKTOP_ACCESS: u32 = GENERIC_ALL;

    /// Attach the calling thread to the current input desktop when it differs
    /// from the thread's desktop (Default <-> Winlogon/UAC). Staying on the
    /// already-current desktop avoids a redundant switch before every frame.
    /// Failure is returned so callers skip SendInput and fail closed.
    pub fn attach_input_desktop() -> io::Result<()> {
        // SAFETY: GENERIC_ALL is requested for the current input desktop and
        // the handle is closed on every exit path.
        let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_ACCESS) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both handles are live desktop handles.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        let same = match (desktop_name(desktop), desktop_name(current)) {
            (Ok(input), Ok(current)) => input.eq_ignore_ascii_case(&current),
            _ => false,
        };
        if same {
            // SAFETY: the handle came from OpenInputDesktop.
            unsafe { CloseDesktop(desktop) };
            return Ok(());
        }
        // SAFETY: `desktop` is a live desktop handle.
        let ok = unsafe { SetThreadDesktop(desktop) };
        let error = io::Error::last_os_error();
        // SAFETY: SetThreadDesktop does not transfer handle ownership.
        unsafe { CloseDesktop(desktop) };
        if ok == 0 { Err(error) } else { Ok(()) }
    }

    pub fn current_input_desktop_name() -> Option<String> {
        match input_desktop_query() {
            DesktopQuery::Named(name) => Some(name),
            _ => None,
        }
    }

    /// Attach before injection only when the current input desktop is allowed
    /// by the secure-desktop opt-in. This closes the window between the
    /// 250 ms security tick and a SendInput call racing a desktop switch.
    pub fn attach_input_desktop_checked(allow_secure_desktop: bool) -> io::Result<()> {
        if let DesktopQuery::Named(name) = input_desktop_query() {
            if secure_desktop(&name) && !allow_secure_desktop {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("secure desktop access disabled: {name}"),
                ));
            }
        }
        attach_input_desktop()
    }

    /// Attach before a release when the privileged helper owns the current
    /// input desktop. When secure-desktop injection is disabled, keep the
    /// thread on the desktop where the keys/buttons were originally injected
    /// instead of sending a stray release onto Winlogon/UAC.
    pub fn attach_input_desktop_for_release(allow_secure_desktop: bool) -> io::Result<()> {
        if !allow_secure_desktop {
            if let DesktopQuery::Named(name) = input_desktop_query() {
                if secure_desktop(&name) {
                    return Ok(());
                }
            }
        }
        attach_input_desktop()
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
        DesktopQuery, ForegroundQuery, Integrity, block_reason, block_reason_privileged,
        blocks_capture, integrity_from_rid, secure_desktop,
    };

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
            (0x5000, false, Integrity::System),
        ] {
            assert_eq!(
                integrity_from_rid(rid, ui_access),
                expected,
                "rid={rid:#x} ui_access={ui_access}"
            );
        }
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
