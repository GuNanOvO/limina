//! Windows integrity and secure-desktop policy.
//! Pure comparisons stay platform neutral so Linux tests cover the decision
//! table; Win32 token/desktop queries live in the `win32` submodule.

/// Token integrity levels relevant to UIPI. Ordering is policy, not SID
/// numeric order: higher levels can block injection from lower ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Integrity {
    Low,
    Medium,
    High,
    System,
}

/// A higher foreground integrity blocks lower-integrity injection. Unknown
/// data is fail-open here; the caller can still fail closed on the desktop
/// query or another signal.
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

#[cfg(target_os = "windows")]
pub use win32::capture_block_reason;

#[cfg(not(target_os = "windows"))]
pub fn capture_block_reason() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK, OpenInputDesktop,
        UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::{Integrity, blocks_capture, secure_desktop};

    fn close(handle: HANDLE) {
        if !handle.is_null() {
            // SAFETY: every caller passes a handle it owns from OpenProcess,
            // OpenProcessToken, or OpenInputDesktop.
            unsafe { CloseHandle(handle) };
        }
    }

    fn integrity_from_token(token: HANDLE) -> Option<Integrity> {
        let mut length = 0u32;
        // SAFETY: first call only queries the required buffer length.
        unsafe { GetTokenInformation(token, TokenIntegrityLevel, null_mut(), 0, &mut length) };
        if length == 0 {
            return None;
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
            return None;
        }
        // SAFETY: the successful call wrote a TOKEN_MANDATORY_LABEL at the
        // start of the buffer, whose Label.Sid is valid while `buffer` lives.
        let label = unsafe { &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
        // SAFETY: the SID came from the token query above.
        let count = unsafe { *GetSidSubAuthorityCount(label.Label.Sid) };
        if count == 0 {
            return None;
        }
        // SAFETY: the integrity level is the last subauthority of the SID.
        let level = unsafe { *GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)) };
        Some(match level {
            0x0000..=0x0fff => Integrity::Low,
            0x1000..=0x1fff => Integrity::Medium,
            0x2000..=0x2fff => Integrity::High,
            _ => Integrity::System,
        })
    }

    fn token_integrity(token: HANDLE) -> Option<Integrity> {
        integrity_from_token(token)
    }

    fn process_integrity(process: HANDLE) -> Option<Integrity> {
        let mut token = null_mut();
        // SAFETY: `process` is a valid process handle and `token` is writable.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return None;
        }
        let integrity = token_integrity(token);
        close(token);
        integrity
    }

    fn current_integrity() -> Option<Integrity> {
        // SAFETY: GetCurrentProcess returns a valid pseudo-handle.
        let process = unsafe { GetCurrentProcess() };
        process_integrity(process)
    }

    fn foreground_integrity() -> Option<Integrity> {
        // SAFETY: GetForegroundWindow has no preconditions; a null result has
        // no owning process.
        let window: HWND = unsafe { GetForegroundWindow() };
        if window.is_null() {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is writable and the window handle is valid.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        if pid == 0 {
            return None;
        }
        // SAFETY: OpenProcess with query-limited access does not require
        // injection rights; the returned handle is closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        let integrity = process_integrity(process);
        close(process);
        integrity
    }

    fn input_desktop_name() -> io::Result<String> {
        // SAFETY: DESKTOP_READOBJECTS is the minimum access needed to read
        // the desktop object name.
        let desktop: HDESK = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
        if desktop.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut needed = 0u32;
        // SAFETY: first call queries the name buffer length.
        unsafe {
            GetUserObjectInformationW(desktop, UOI_NAME, null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            // SAFETY: the desktop handle came from OpenInputDesktop.
            unsafe { CloseDesktop(desktop) };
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
        // SAFETY: the desktop handle came from OpenInputDesktop.
        unsafe { CloseDesktop(desktop) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        Ok(String::from_utf16_lossy(&buffer[..length]))
    }

    pub fn capture_block_reason() -> Option<String> {
        if let Ok(name) = input_desktop_name() {
            if secure_desktop(&name) {
                return Some(format!("secure desktop: {name}"));
            }
        }
        let own = current_integrity();
        let foreground = foreground_integrity();
        blocks_capture(own, foreground).then(|| "foreground window has higher integrity".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::{Integrity, blocks_capture, secure_desktop};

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
        assert!(!blocks_capture(None, Some(Integrity::High)));
        assert!(!blocks_capture(Some(Integrity::Low), None));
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
