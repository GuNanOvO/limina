//! Platform-neutral Windows display geometry and mouse-key policy.
//! Win32 enumeration and cursor helpers live in the `win32` submodule; keeping
//! the math platform neutral lets Linux CI exercise seam suppression, DPI
//! conversion, and absolute coordinate normalization without a Windows host.

use crate::windows_convert::{VirtualDesktop, absolute_normalized as normalize_absolute};
use limina_proto::OutputAnnounce;

/// One logical monitor rectangle as reported by Win32 plus its effective DPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u16,
}

/// Outer-edge hit in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEdge {
    pub output: u16,
    pub side: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Sort monitors into the stable output-id order used by the Windows backend.
pub fn sort_monitors(monitors: &mut [DisplayMonitor]) {
    monitors.sort_by(|a, b| (a.x, a.y, &a.name).cmp(&(b.x, b.y, &b.name)));
}

/// Convert sorted monitors to the wire output list. The index is the stable
/// output id; invalid or oversized rectangles are skipped rather than sent.
pub fn output_announces(monitors: &[DisplayMonitor]) -> Vec<OutputAnnounce> {
    monitors
        .iter()
        .enumerate()
        .filter_map(|(index, monitor)| {
            Some(OutputAnnounce {
                id: u16::try_from(index).ok()?,
                x: monitor.x,
                y: monitor.y,
                width: u16::try_from(monitor.width).ok()?,
                height: u16::try_from(monitor.height).ok()?,
                scale_milli: monitor.scale_milli,
                seat: "seat0".to_owned(),
            })
        })
        .collect()
}

impl DisplayMonitor {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

fn monitor_at(monitors: &[DisplayMonitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|monitor| {
        x >= monitor.x && x < monitor.right() && y >= monitor.y && y < monitor.bottom()
    })
}

fn on_side(monitor: &DisplayMonitor, side: &str, x: i32, y: i32, tolerance: i32) -> bool {
    match side {
        "left" => x <= monitor.x + tolerance,
        "right" => x >= monitor.right() - 1 - tolerance,
        "top" => y <= monitor.y + tolerance,
        "bottom" => y >= monitor.bottom() - 1 - tolerance,
        _ => false,
    }
}

fn has_neighbour(
    monitors: &[DisplayMonitor],
    index: usize,
    side: &str,
    x: i32,
    y: i32,
    tolerance: i32,
) -> bool {
    let monitor = &monitors[index];
    monitors.iter().enumerate().any(|(other_index, other)| {
        if other_index == index {
            return false;
        }
        match side {
            "left" => {
                (other.right() - monitor.x).abs() <= tolerance
                    && y >= other.y - tolerance
                    && y <= other.bottom() + tolerance
            }
            "right" => {
                (other.x - monitor.right()).abs() <= tolerance
                    && y >= other.y - tolerance
                    && y <= other.bottom() + tolerance
            }
            "top" => {
                (other.bottom() - monitor.y).abs() <= tolerance
                    && x >= other.x - tolerance
                    && x <= other.right() + tolerance
            }
            "bottom" => {
                (other.y - monitor.bottom()).abs() <= tolerance
                    && x >= other.x - tolerance
                    && x <= other.right() + tolerance
            }
            _ => false,
        }
    })
}

/// Find an outer edge, suppressing seams shared with another monitor.
pub fn edge_at(monitors: &[DisplayMonitor], x: i32, y: i32, tolerance: i32) -> Option<DisplayEdge> {
    let index = monitor_at(monitors, x, y)?;
    let monitor = &monitors[index];
    for side in ["left", "right", "top", "bottom"] {
        if !on_side(monitor, side, x, y, tolerance)
            || has_neighbour(monitors, index, side, x, y, tolerance)
        {
            continue;
        }
        return Some(DisplayEdge {
            output: u16::try_from(index).ok()?,
            side,
            x: x - monitor.x,
            y: y - monitor.y,
            width: monitor.width,
            height: monitor.height,
        });
    }
    None
}

/// Convert an effective DPI to the protocol's thousandths scale.
pub fn dpi_to_scale_milli(dpi: u32) -> u16 {
    if dpi == 0 {
        return 1000;
    }
    (dpi.saturating_mul(1000) / 96).clamp(1, u16::MAX as u32) as u16
}

/// Normalize a virtual-desktop point for `MOUSEEVENTF_ABSOLUTE`.
/// The canonical math lives in [`crate::windows_convert::absolute_normalized`];
/// this adapter supplies the exclusive monitor bounds and keeps `None` for a
/// degenerate desktop.
pub fn absolute_normalized(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(u16, u16)> {
    let width = right - left;
    let height = bottom - top;
    if width <= 1 || height <= 1 {
        return None;
    }
    let (nx, ny) = normalize_absolute(x, y, VirtualDesktop::new(left, top, width, height));
    Some((u16::try_from(nx).ok()?, u16::try_from(ny).ok()?))
}

/// Windows only renders a pointer when it believes a mouse exists.
pub fn needs_mouse_keys(mouse_present: bool) -> bool {
    !mouse_present
}

/// Win32 `MOUSEKEYS` (winuser.h) is exactly seven `DWORD`s = 28 bytes. The
/// field order matches the SDK; do not add or reorder fields.
#[cfg(any(target_os = "windows", test))]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MouseKeys {
    cb_size: u32,
    dw_flags: u32,
    i_max_speed: u32,
    i_time_to_max_speed: u32,
    i_ctrl_speed: u32,
    dw_reserved1: u32,
    dw_reserved2: u32,
}

#[cfg(any(target_os = "windows", test))]
impl Default for MouseKeys {
    fn default() -> Self {
        Self {
            cb_size: std::mem::size_of::<Self>() as u32,
            dw_flags: 0,
            i_max_speed: 10,
            i_time_to_max_speed: 100,
            i_ctrl_speed: 1,
            dw_reserved1: 0,
            dw_reserved2: 0,
        }
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::Foundation::{LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ClipCursor, GetCursorPos, GetSystemMetrics, MKF_MOUSEKEYSON, SM_MOUSEPRESENT,
        SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SPIF_SENDCHANGE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        SystemParametersInfoW,
    };

    use super::{DisplayMonitor, MouseKeys, dpi_to_scale_milli, sort_monitors};

    /// Enumerate active monitors with effective DPI.
    pub fn monitors() -> Vec<DisplayMonitor> {
        let mut monitors = Vec::new();
        // SAFETY: the callback only appends to the `Vec` whose address is
        // passed as `lParam`, and that `Vec` outlives the call.
        unsafe {
            EnumDisplayMonitors(
                0 as HDC,
                std::ptr::null(),
                Some(enum_monitor),
                &mut monitors as *mut Vec<DisplayMonitor> as LPARAM,
            );
        }
        sort_monitors(&mut monitors);
        monitors
    }

    unsafe extern "system" fn enum_monitor(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        // SAFETY: `data` is the live `&mut Vec` passed to `EnumDisplayMonitors`
        // as `lParam`; the callback cannot outlive that call.
        let monitors = unsafe { &mut *(data as *mut Vec<DisplayMonitor>) };
        let mut info = MONITORINFOEXW::default();
        // SAFETY: MONITORINFOEXW starts with MONITORINFO and cbSize is set.
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` is a valid `MONITORINFOEXW` with `cbSize` set, and the
        // monitor handle comes from the enumeration callback.
        if unsafe {
            GetMonitorInfoW(
                monitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
        } == 0
        {
            return 1;
        }
        let name = OsString::from_wide(&info.szDevice)
            .to_string_lossy()
            .trim_end_matches('\0')
            .to_owned();
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `dpi_x`/`dpi_y` are valid output buffers; a failure leaves
        // the 96 DPI defaults in place.
        unsafe {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        }
        let rect = info.monitorInfo.rcMonitor;
        monitors.push(DisplayMonitor {
            name,
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
            scale_milli: dpi_to_scale_milli(dpi_x.min(dpi_y)),
        });
        1
    }

    pub fn cursor_position() -> Option<(i32, i32)> {
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: point is a valid output buffer.
        (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x, point.y))
    }

    /// Lock the cursor into a virtual-desktop rectangle; `None` releases it.
    pub fn clip_cursor(rect: Option<(i32, i32, i32, i32)>) -> bool {
        match rect {
            Some((left, top, right, bottom)) => {
                let rect = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                // SAFETY: rect lives for the duration of the call.
                unsafe { ClipCursor(&rect) != 0 }
            }
            // SAFETY: a null rectangle releases the clip and is never dereferenced.
            None => unsafe { ClipCursor(std::ptr::null()) != 0 },
        }
    }

    pub fn mouse_present() -> bool {
        // SAFETY: no pointer arguments.
        unsafe { GetSystemMetrics(SM_MOUSEPRESENT) != 0 }
    }

    pub fn mouse_keys_enabled() -> bool {
        let mut keys = MouseKeys::default();
        // SAFETY: keys is a valid MOUSEKEYS output buffer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETMOUSEKEYS,
                keys.cb_size,
                &mut keys as *mut MouseKeys as *mut _,
                0,
            )
        };
        ok != 0 && keys.dw_flags & MKF_MOUSEKEYSON != 0
    }

    /// Enable or disable the native Mouse Keys accessibility feature for the
    /// current session only. `SPIF_UPDATEINIFILE` is intentionally omitted:
    /// the helper restores the user's setting when inbound operation ends.
    pub fn set_mouse_keys(enabled: bool) -> bool {
        let mut keys = MouseKeys::default();
        // SPI_SETMOUSEKEYS replaces the whole structure. Read the user's current
        // timing/speed values first and change only the enable bit. If the
        // read fails, do not overwrite the user's settings with defaults.
        // SAFETY: keys is a valid MOUSEKEYS output buffer.
        let read = unsafe {
            SystemParametersInfoW(
                SPI_GETMOUSEKEYS,
                keys.cb_size,
                &mut keys as *mut MouseKeys as *mut _,
                0,
            )
        };
        if read == 0 {
            return false;
        }
        keys.dw_flags = if enabled {
            keys.dw_flags | MKF_MOUSEKEYSON
        } else {
            keys.dw_flags & !MKF_MOUSEKEYSON
        };
        // SAFETY: keys is a valid 28-byte MOUSEKEYS buffer; flags are standard
        // SPIF values. Omitting SPIF_UPDATEINIFILE avoids registry persistence.
        unsafe {
            SystemParametersInfoW(
                SPI_SETMOUSEKEYS,
                keys.cb_size,
                &mut keys as *mut MouseKeys as *mut _,
                SPIF_SENDCHANGE as SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
            ) != 0
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32::{
    clip_cursor, cursor_position, monitors, mouse_keys_enabled, mouse_present, set_mouse_keys,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> DisplayMonitor {
        DisplayMonitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            scale_milli: 1000,
        }
    }

    #[test]
    fn outer_edges_are_relative_and_seams_are_suppressed() {
        let mut monitors = vec![
            monitor("L", 0, 0, 1920, 1080),
            monitor("R", 1920, 0, 1920, 1080),
        ];
        sort_monitors(&mut monitors);
        assert_eq!(edge_at(&monitors, 0, 500, 1).unwrap().side, "left");
        assert_eq!(edge_at(&monitors, 3839, 500, 1).unwrap().side, "right");
        assert!(edge_at(&monitors, 1919, 500, 1).is_none());
        assert!(edge_at(&monitors, 1920, 500, 1).is_none());
        assert!(edge_at(&monitors, 500, 500, 1).is_none());
    }

    #[test]
    fn monitors_become_stable_output_announces() {
        let mut monitors = vec![
            monitor("R", 1920, 0, 1920, 1080),
            monitor("L", -1920, 0, 1920, 1080),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].id, 0);
        assert_eq!(outputs[0].x, -1920);
        assert_eq!(outputs[1].id, 1);
        assert_eq!(outputs[1].x, 1920);
        assert!(outputs.iter().all(|output| output.width == 1920));
    }

    #[test]
    fn dpi_and_absolute_coordinates_are_bounded() {
        assert_eq!(dpi_to_scale_milli(96), 1000);
        assert_eq!(dpi_to_scale_milli(192), 2000);
        assert_eq!(dpi_to_scale_milli(0), 1000);
        assert_eq!(
            absolute_normalized(-100, -100, 0, 0, 1920, 1080),
            Some((0, 0))
        );
        assert_eq!(
            absolute_normalized(5000, 5000, 0, 0, 1920, 1080),
            Some((65_535, 65_535))
        );
        assert_eq!(absolute_normalized(0, 0, 10, 10, 10, 10), None);
    }

    #[test]
    fn mouse_keys_are_needed_only_without_a_pointer_device() {
        assert!(!needs_mouse_keys(true));
        assert!(needs_mouse_keys(false));
    }

    #[test]
    fn mouse_keys_layout_matches_windows_sdk() {
        assert_eq!(std::mem::size_of::<MouseKeys>(), 28);
        let keys = MouseKeys::default();
        assert_eq!(keys.cb_size, 28);
        assert_eq!(keys.dw_flags, 0);
        assert_eq!(keys.i_max_speed, 10);
        assert_eq!(keys.i_time_to_max_speed, 100);
        assert_eq!(keys.i_ctrl_speed, 1);
        assert_eq!(keys.dw_reserved1, 0);
        assert_eq!(keys.dw_reserved2, 0);
    }
}
