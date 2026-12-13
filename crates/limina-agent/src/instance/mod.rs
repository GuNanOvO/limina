//! Single-instance behavior for the tray agent: a second invocation asks the
//! running agent to show its window instead of creating another GL surface.
//!
//! The platform modules own the endpoint type, so no Unix listener or Windows
//! handle leaks into `main`.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{Instance, claim, serve};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Instance, claim, serve};

#[cfg(not(any(unix, windows)))]
compile_error!("limina-agent single-instance support requires Unix or Windows");
