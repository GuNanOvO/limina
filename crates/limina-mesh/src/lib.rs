//! Symmetric full-mesh transport for Limina nodes.
//! Every node listens and dials peers that have an address. Duplicate
//! connections are collapsed deterministically: the connection initiated by
//! the lower peer id wins, so both ends keep the same socket. The transport
//! only carries JSON messages; input/focus policy lives in liminad.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

mod handle;
mod protocol;
mod session;
mod stream;
mod udp;

pub use handle::MeshHandle;
pub use protocol::*;
pub use session::start;
pub use stream::validate_snapshot;

pub const MESH_PORT: u16 = 7381;
pub const POINTER_UDP_PORT: u16 = udp::UDP_PORT;
pub const MESH_VERSION: u16 = 8;
/// Optional Hello capability tokens for additive visual/suppression controls.
pub const CAP_EDGE_SUPPRESS: &str = "edge-suppress";
pub const CAP_VISUAL_CUE: &str = "visual-cue";
/// Package version advertised in the mesh handshake.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
