//! System tray facade.
//!
//! Linux uses `ksni` over StatusNotifierItem; Windows uses a native
//! `Shell_NotifyIconW` window on a dedicated thread. The model worker only
//! sees [`TrayHandle`], so the tray implementation stays behind this boundary.

mod icons;
#[cfg(unix)]
mod linux;
#[cfg(unix)]
pub(crate) use linux::{TrayHandle, spawn};

pub(crate) use icons::window_icon;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{TrayHandle, spawn};

#[cfg(not(any(unix, windows)))]
compile_error!("limina-agent tray support requires Unix or Windows");
