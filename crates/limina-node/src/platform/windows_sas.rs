//! Windows secure attention sequence (SAS) support.
//!
//! `SendSAS(FALSE)` is only meaningful in the LocalSystem service, and only
//! when the enterprise policy allows services to generate SAS. Both policy
//! values are checked before loading `sas.dll`; the DLL itself is loaded from
//! System32 with the system-only search path.

use std::io;

use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::core::BOOL;

use super::sas_policy_allows_services;

const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SOFTWARE_SAS_GENERATION: &str = "SoftwareSASGeneration";
const DISABLE_CAD: &str = "DisableCAD";
/// Documented ABI: `void SendSAS(BOOL)`. There is no success value to inspect.
type SendSasFn = unsafe extern "system" fn(BOOL);

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn registry_dword(key: &str, name: &str) -> Option<u32> {
    let key = wide(key);
    let name = wide(name);
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both strings are NUL-terminated and live through the call; the
    // value buffer is four bytes and its size is supplied.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    (status == 0 && size as usize == std::mem::size_of::<u32>()).then_some(value)
}

/// Why SendSAS cannot run, or `Ok(())` when the service may call it.
pub(crate) fn readiness() -> Result<(), String> {
    if !limina_ipc::process_is_local_system() {
        return Err("SendSAS requires the LocalSystem LiminaNode service".to_owned());
    }
    let disable_cad = registry_dword(POLICY_KEY, DISABLE_CAD);
    if disable_cad != Some(0) {
        return Err(format!(
            "DisableCAD is {disable_cad:?}; enterprise policy must set it to 0"
        ));
    }
    let generation = registry_dword(POLICY_KEY, SOFTWARE_SAS_GENERATION);
    if !sas_policy_allows_services(disable_cad, generation) {
        return Err(format!(
            "SoftwareSASGeneration is {generation:?}; bit 0 (services) must be set (value 1 or 3)"
        ));
    }
    Ok(())
}

/// Invoke `SendSAS(FALSE)` from the service. The caller must already have
/// verified the user opted in; this function still rechecks policy.
pub(crate) fn send_sas() -> io::Result<()> {
    readiness().map_err(io::Error::other)?;
    let name = wide("sas.dll");
    // SAFETY: the library name is NUL-terminated and System32-only search
    // prevents loading a same-named DLL from the working directory.
    let module: HMODULE = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        // SAFETY: `module` is a live module handle for the duration of the
        // closure; the procedure name is NUL-terminated.
        let proc = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast()) };
        let Some(proc) = proc else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "sas.dll does not export SendSAS",
            ));
        };
        // SAFETY: SendSAS has the documented void WINAPI SendSAS(BOOL)
        // signature; FALSE asks the service to generate the SAS.
        let send: SendSasFn = unsafe { std::mem::transmute(proc) };
        // SAFETY: the exported SendSAS function has the documented signature.
        unsafe { send(0) };
        Ok(())
    })();
    // SAFETY: module was returned by LoadLibraryExW and is no longer used.
    unsafe {
        let _ = FreeLibrary(module);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::readiness;

    #[test]
    fn non_system_readiness_is_rejected() {
        assert!(readiness().is_err());
    }
}
