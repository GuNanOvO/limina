use serde::{Deserialize, Serialize};

use crate::PeerErrorCode;
use crate::wire::caps::{CAP_INPUT_V1, CapabilitySet};
use crate::wire::{WireReject, WireResult};

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 0;
pub const MAX_APP_VERSION_BYTES: usize = 64;
pub const MAX_NETWORK_ID_BYTES: usize = 64;
pub const MAX_DEVICE_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsKind {
    Linux,
    Windows,
    MacOs,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHello {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub min_supported_minor: u16,
    pub capabilities: u64,
    pub app_version: String,
    pub network_id: String,
    pub device_name: String,
    pub os_kind: OsKind,
    pub session_port: u16,
}

impl SessionHello {
    pub fn validate_structure(&self) -> WireResult<()> {
        if self.min_supported_minor > self.protocol_minor {
            return Err(WireReject::InvalidMessage("invalid minor version range"));
        }
        let app_len = self.app_version.len();
        if app_len == 0 || app_len > MAX_APP_VERSION_BYTES {
            return Err(WireReject::InvalidMessage("invalid app_version length"));
        }
        let network_len = self.network_id.len();
        if network_len == 0 || network_len > MAX_NETWORK_ID_BYTES {
            return Err(WireReject::InvalidMessage("invalid network_id length"));
        }
        let device_len = self.device_name.len();
        if device_len == 0 || device_len > MAX_DEVICE_NAME_BYTES {
            return Err(WireReject::InvalidMessage("invalid device_name length"));
        }
        Ok(())
    }

    pub fn validate(&self) -> WireResult<()> {
        self.validate_structure()?;
        if self.protocol_major != PROTOCOL_MAJOR {
            return Err(WireReject::InvalidMessage("unsupported protocol major"));
        }
        if self.capabilities & CAP_INPUT_V1 == 0 {
            return Err(WireReject::InvalidMessage("CAP_INPUT_V1 is required"));
        }
        Ok(())
    }

    pub fn negotiate(&self, remote: &SessionHello) -> Result<NegotiatedSession, NegotiationError> {
        negotiate_session(self, remote)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReject {
    pub code: PeerErrorCode,
    pub message: String,
    pub app_version: Option<String>,
    pub local_major: u16,
    pub local_minor: u16,
}

impl SessionReject {
    pub fn validate(&self) -> WireResult<()> {
        if let Some(version) = &self.app_version
            && version.len() > MAX_APP_VERSION_BYTES
        {
            return Err(WireReject::InvalidMessage("invalid app_version length"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedSession {
    pub protocol_minor: u16,
    pub capabilities: CapabilitySet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiationError {
    VersionMismatch,
    InvalidMinorRange,
    MissingInputCapability,
}

impl std::fmt::Display for NegotiationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch => f.write_str("protocol major version mismatch"),
            Self::InvalidMinorRange => f.write_str("no overlapping protocol minor version"),
            Self::MissingInputCapability => f.write_str("CAP_INPUT_V1 not negotiated"),
        }
    }
}

impl std::error::Error for NegotiationError {}

pub fn negotiate_session(
    local: &SessionHello,
    remote: &SessionHello,
) -> Result<NegotiatedSession, NegotiationError> {
    if local.protocol_major != remote.protocol_major {
        return Err(NegotiationError::VersionMismatch);
    }
    if local.min_supported_minor > local.protocol_minor
        || remote.min_supported_minor > remote.protocol_minor
    {
        return Err(NegotiationError::InvalidMinorRange);
    }
    let protocol_minor = local.protocol_minor.min(remote.protocol_minor);
    let minimum = local.min_supported_minor.max(remote.min_supported_minor);
    if protocol_minor < minimum {
        return Err(NegotiationError::InvalidMinorRange);
    }
    let capabilities = local.capabilities & remote.capabilities;
    if capabilities & CAP_INPUT_V1 == 0 {
        return Err(NegotiationError::MissingInputCapability);
    }
    Ok(NegotiatedSession {
        protocol_minor,
        capabilities: CapabilitySet::from_bits(capabilities),
    })
}
