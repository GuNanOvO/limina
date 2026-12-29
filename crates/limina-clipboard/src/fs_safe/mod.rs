//! Safe filesystem primitives for clipboard file transfers: cross-platform
//! relative path validation, case-fold collision detection, metadata-only
//! manifest scanning, non-blocking regular-file opening, traversal cycle
//! protection, and stepwise receive creation.
//!
//! On Unix, traversal and receive paths are resolved fd-relative with
//! `O_NOFOLLOW` at every component. On Windows, final components are checked
//! for reparse points, but callers must supply roots whose ancestry is
//! ACL-restricted to the current user because path-based directory junctions
//! cannot be eliminated through the standard library path APIs.

mod manifest;
mod motw;
mod paths;
mod receive;
#[cfg(unix)]
mod unix;

pub use manifest::*;
pub use motw::*;
pub use paths::*;
pub use receive::*;
#[cfg(unix)]
pub use unix::*;
