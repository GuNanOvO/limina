//! Physical keyboard/pointer presence for Windows helpers.
//!
//! `GetRawInputDeviceList` reports the session's top-level raw-input devices;
//! keyboard and mouse entries prove that a local input device exists even when
//! capture is currently off.

use std::io;

pub(crate) fn devices_present(types: impl IntoIterator<Item = u32>) -> bool {
    use windows_sys::Win32::UI::Input::{RIM_TYPEKEYBOARD, RIM_TYPEMOUSE};
    types
        .into_iter()
        .any(|kind| kind == RIM_TYPEKEYBOARD || kind == RIM_TYPEMOUSE)
}

pub fn local_input_present() -> io::Result<bool> {
    use windows_sys::Win32::UI::Input::{GetRawInputDeviceList, RAWINPUTDEVICELIST};
    let size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut count = 0u32;
    // SAFETY: a null list is the documented size query; `count` is writable.
    let result = unsafe { GetRawInputDeviceList(std::ptr::null_mut(), &mut count, size) };
    if result == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    if count == 0 {
        return Ok(false);
    }
    let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
    // SAFETY: `devices` has room for `count` entries and `count` is updated
    // by the API to the number written.
    let written = unsafe { GetRawInputDeviceList(devices.as_mut_ptr(), &mut count, size) };
    if written == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    devices.truncate(written.min(count) as usize);
    Ok(devices_present(devices.iter().map(|device| device.dwType)))
}

#[cfg(test)]
mod tests {
    use super::devices_present;

    #[test]
    fn presence_counts_keyboards_and_mice_only() {
        use windows_sys::Win32::UI::Input::{RIM_TYPEHID, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE};
        assert!(!devices_present(std::iter::empty()));
        assert!(!devices_present([RIM_TYPEHID]));
        assert!(devices_present([RIM_TYPEHID, RIM_TYPEKEYBOARD]));
        assert!(devices_present([RIM_TYPEHID, RIM_TYPEMOUSE]));
    }
}
