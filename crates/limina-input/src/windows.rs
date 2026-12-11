//! Windows input backend skeleton.
//! A future input backend will provide low-level keyboard/mouse
//! hooks, Raw Input, and `SendInput`. Keeping the type and trait shape here
//! lets platform selection and diagnostics compile before the native backend.

pub use crate::unsupported::Backend as WindowsBackend;
