//! Transport-agnostic state and errors for Limina.
//! This crate intentionally has no platform or networking dependencies so that
//! the focus/lock state machine can be tested in isolation.

#![forbid(unsafe_code)]

pub mod error;
pub mod state;

pub use error::{Error, Result};
pub use state::{Focus, LockState, SessionState};
