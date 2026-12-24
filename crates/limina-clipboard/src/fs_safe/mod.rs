//! Safe filesystem primitives for clipboard file transfers: cross-platform
//! relative path validation, case-fold collision detection, metadata-only
//! manifest scanning, non-blocking regular-file opening, traversal cycle
//! protection, and stepwise receive creation.

mod manifest;
mod paths;
mod receive;
#[cfg(unix)]
mod unix;

pub use manifest::*;
pub use paths::*;
pub use receive::*;
#[cfg(unix)]
pub use unix::*;
