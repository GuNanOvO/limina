//! Product capability matrix shared by the CLI diagnostic and the desktop UI.
//! This is intentionally static: it describes the product boundary, not the
//! current daemon state. `Available` means the feature is implemented; a
//! platform still needs hardware acceptance before it is called verified.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Platform {
    Linux,
    Windows,
    /// Explicitly unsupported, but kept in the published capability matrix so
    /// diagnostics and the desktop UI can state that macOS is out of scope.
    MacOs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Support {
    /// Implemented; platform-specific hardware acceptance may still be pending.
    Available,
    /// Implemented only with an explicit opt-in or a bounded scope.
    Limited,
    /// Explicitly outside the product boundary.
    Unsupported,
    /// No implementation or no verification claim.
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CapabilityRow {
    pub platform: Platform,
    pub ordinary_desktop: Support,
    pub lock_screen: Support,
    pub uac_secure_desktop: Support,
    pub hardware_verified: bool,
}

pub const CAPABILITY_MATRIX: [CapabilityRow; 3] = [
    CapabilityRow {
        platform: Platform::Linux,
        ordinary_desktop: Support::Available,
        lock_screen: Support::Limited,
        uac_secure_desktop: Support::Unsupported,
        hardware_verified: false,
    },
    CapabilityRow {
        platform: Platform::Windows,
        ordinary_desktop: Support::Available,
        lock_screen: Support::Limited,
        uac_secure_desktop: Support::Limited,
        hardware_verified: false,
    },
    CapabilityRow {
        platform: Platform::MacOs,
        ordinary_desktop: Support::Unsupported,
        lock_screen: Support::Unsupported,
        uac_secure_desktop: Support::Unsupported,
        hardware_verified: false,
    },
];

pub fn capability_matrix() -> &'static [CapabilityRow; 3] {
    &CAPABILITY_MATRIX
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows() -> &'static CapabilityRow {
        CAPABILITY_MATRIX
            .iter()
            .find(|row| row.platform == Platform::Windows)
            .expect("windows row")
    }

    #[test]
    fn windows_has_opt_in_secure_desktop_support() {
        let windows = windows();
        assert_eq!(windows.ordinary_desktop, Support::Available);
        assert_eq!(windows.lock_screen, Support::Limited);
        assert_eq!(windows.uac_secure_desktop, Support::Limited);
        assert!(!windows.hardware_verified);
    }

    #[test]
    fn macos_is_not_claimed_as_available() {
        let macos = CAPABILITY_MATRIX
            .iter()
            .find(|row| row.platform == Platform::MacOs)
            .expect("macos row");
        assert_eq!(macos.ordinary_desktop, Support::Unsupported);
        assert_eq!(macos.lock_screen, Support::Unsupported);
        assert_eq!(macos.uac_secure_desktop, Support::Unsupported);
    }
}
