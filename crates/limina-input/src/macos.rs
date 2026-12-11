//! macOS input backend skeleton.
//! A native backend will use `CGEventTap` / `CGEventPost`. The placeholder
//! keeps the platform boundary explicit without adding macOS dependencies to
//! the Linux build.

pub use crate::unsupported::Backend as MacosBackend;
