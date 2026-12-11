//! Win32 display and cursor primitives for the Windows edge bridge.
//! The desktop bridge's control transport is shared with the Windows service
//! work; these helpers isolate monitor/DPI enumeration, cursor clipping, and
//! the no-physical-mouse Mouse Keys fallback.

#![allow(dead_code)]

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;

use windows_sys::Win32::Foundation::{LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetCursorPos, GetSystemMetrics, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS,
    SPI_SETMOUSEKEYS, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW,
};

use crate::windows_display::{DisplayMonitor, dpi_to_scale_milli, sort_monitors};

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MouseKeys {
    cb_size: u32,
    dw_flags: u32,
    i_max_speed: u32,
    i_time_to_max: u32,
    i_time_to_min: u32,
}

impl Default for MouseKeys {
    fn default() -> Self {
        Self {
            cb_size: std::mem::size_of::<Self>() as u32,
            dw_flags: 0,
            i_max_speed: 10,
            i_time_to_max: 100,
            i_time_to_min: 400,
        }
    }
}

/// Enumerate active monitors with effective DPI.
pub fn monitors() -> Vec<DisplayMonitor> {
    let mut monitors = Vec::new();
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
    let monitors = unsafe { &mut *(data as *mut Vec<DisplayMonitor>) };
    let mut info = MONITORINFOEXW::default();
    // SAFETY: MONITORINFOEXW starts with MONITORINFO and cbSize is set.
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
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
    ok != 0 && keys.dw_flags & 0x1 != 0
}

/// Enable or disable the native Mouse Keys accessibility feature.
pub fn set_mouse_keys(enabled: bool) -> bool {
    let mut keys = MouseKeys::default();
    // SPI_SETMOUSEKEYS replaces the whole structure. Read the user's current
    // timing/speed values first and change only the enable bit.
    // SAFETY: keys is a valid MOUSEKEYS output buffer.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cb_size,
            &mut keys as *mut MouseKeys as *mut _,
            0,
        )
    };
    keys.dw_flags = (keys.dw_flags & !0x1) | u32::from(enabled);
    // SAFETY: keys is a valid MOUSEKEYS buffer; flags are standard SPIF values.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            keys.cb_size,
            &mut keys as *mut MouseKeys as *mut _,
            (SPIF_UPDATEINIFILE | SPIF_SENDCHANGE) as SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        ) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::MouseKeys;

    #[test]
    fn mouse_keys_layout_is_nonzero_and_flag_backed() {
        let keys = MouseKeys::default();
        assert!(keys.cb_size >= 20);
        assert_eq!(keys.dw_flags, 0);
    }
}
