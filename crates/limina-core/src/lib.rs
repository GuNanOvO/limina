//! Transport-agnostic state and errors for Limina.
//! The state machine is deliberately conservative: unknown or unhealthy input
//! never authorizes forwarding or grabbing.

#![forbid(unsafe_code)]

pub mod arbiter;
pub mod error;
pub mod state;

pub use arbiter::{ArbiterError, FocusArbiter, Pending};
pub use error::{Error, Result};
pub use limina_proto::{PeerId, Role};
pub use state::{LeaveReason, LockState, Mode, SessionState, StateError, Transition};
