//! Symmetric full-mesh transport for Limina nodes over QUIC/LWP v1.
//!
//! Every node listens and dials peers that have an address. Duplicate
//! connections are collapsed deterministically: the connection initiated by
//! the lower peer id wins, so both ends keep the same session. Input/focus
//! policy lives in `liminad`.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

mod handle;
mod lwp;
mod protocol;
mod session;
mod transport;

pub use handle::MeshHandle;
pub use protocol::*;
pub use session::start;
pub use transport::{
    BulkStream, CLOSE_DUPLICATE_REPLACED, CLOSE_GATE_CLOSED, CLOSE_NETWORK_MISMATCH, CLOSE_NORMAL,
    CLOSE_POLICY_DENIED, CLOSE_PROTOCOL_VIOLATION, CLOSE_QUOTA_OR_SPACE,
    CLOSE_UNTRUSTED_OR_REMOVED, CLOSE_USER_CANCELLED, CLOSE_VERSION_MISMATCH, DEFAULT_PAIR_PORT,
    DISCOVERY_PORT, MESH_PORT, PORT_FALLBACK_SLOTS, is_port_unavailable, port_candidates,
};

pub const MESH_VERSION: u16 = 13;
/// Package version advertised in the mesh handshake.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
