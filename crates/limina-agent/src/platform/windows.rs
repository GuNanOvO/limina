/// Extend the client frame by one pixel into the DWM non-client area so the
/// frameless window still receives a system shadow and resize border.
#[cfg(windows)]
pub(crate) fn set_no_activate(window: &winit::window::Window) {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST,
    };
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as _;
    // SAFETY: hwnd belongs to the live window and style reads/writes use the
    // documented extended-style index on this GUI thread.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            style | WS_EX_NOACTIVATE as isize | WS_EX_TOOLWINDOW as isize | WS_EX_TOPMOST as isize,
        );
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

#[cfg(windows)]
pub(crate) fn set_dwm_transparent(window: &winit::window::Window, transparent: bool) {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
    use windows_sys::Win32::UI::Controls::MARGINS;
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let edge = if transparent { -1 } else { 1 };
    let margins = MARGINS {
        cxLeftWidth: edge,
        cxRightWidth: edge,
        cyTopHeight: edge,
        cyBottomHeight: edge,
    };
    // SAFETY: win32.hwnd belongs to the live window, and margins is a valid
    // input struct for the duration of the call.
    unsafe {
        DwmExtendFrameIntoClientArea(win32.hwnd.get() as _, &margins);
    }
}

#[cfg(windows)]
pub(crate) fn enable_dwm_shadow(window: &winit::window::Window) {
    set_dwm_transparent(window, false);
}

#[cfg(windows)]
fn wide_os(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn wide_str(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(any(windows, test))]
fn append_quoted_units(line: &mut Vec<u16>, units: &[u16]) {
    let needs_quotes =
        units.is_empty() || units.iter().any(|unit| matches!(*unit, 0x20 | 0x09 | 0x22));
    if !needs_quotes {
        line.extend_from_slice(units);
        return;
    }
    line.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &unit in units {
        if unit == b'\\' as u16 {
            backslashes += 1;
        } else if unit == b'"' as u16 {
            line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            line.push(unit);
            backslashes = 0;
        } else {
            line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            backslashes = 0;
            line.push(unit);
        }
    }
    line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    line.push(b'"' as u16);
}

#[cfg(windows)]
fn run_elevated_file(
    file: &std::path::Path,
    parameters: &str,
) -> Result<u32, crate::platform::ActionError> {
    use std::ffi::OsStr;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let verb = wide_os(OsStr::new("runas"));
    let file_w = wide_os(file.as_os_str());
    let parameters_w = wide_str(parameters);
    // SAFETY: SHELLEXECUTEINFOW is a plain Win32 output struct and zero is its
    // documented initial state before cbSize is filled in.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file_w.as_ptr();
    info.lpParameters = parameters_w.as_ptr();
    info.hwnd = null_mut();
    info.lpDirectory = std::ptr::null();
    info.nShow = SW_HIDE;
    // SAFETY: all strings are NUL-terminated and live through the call; the
    // output fields were zero-initialized above.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(1223) {
            return Err(crate::platform::ActionError::PermissionCancelled);
        }
        return Err(crate::platform::ActionError::PermissionStartFailed);
    }
    if info.hProcess.is_null() {
        return Err(crate::platform::ActionError::PermissionStartFailed);
    }
    // SAFETY: hProcess is the live process handle returned by ShellExecuteExW.
    let wait = unsafe { WaitForSingleObject(info.hProcess, u32::MAX) };
    let mut code = 0u32;
    // SAFETY: hProcess is still live and code is a valid output slot.
    let got_code = unsafe { GetExitCodeProcess(info.hProcess, &mut code) };
    // SAFETY: the process handle is owned by this invocation.
    unsafe { CloseHandle(info.hProcess) };
    if wait != 0 {
        return Err(crate::platform::ActionError::PermissionFinishFailed);
    }
    if got_code == 0 {
        return Err(crate::platform::ActionError::PermissionResultUnknown);
    }
    Ok(code)
}

#[cfg(windows)]
pub(crate) fn run_elevated_cli(args: &[&str]) -> Result<(), crate::platform::ActionError> {
    let agent =
        std::env::current_exe().map_err(|_| crate::platform::ActionError::ProgramMissing)?;
    let cli = agent
        .parent()
        .map(|dir| dir.join("limina.exe"))
        .ok_or(crate::platform::ActionError::ProgramMissing)?;
    if !cli.is_file() {
        return Err(crate::platform::ActionError::ProgramMissing);
    }
    let code = run_elevated_file(&cli, &args.join(" "))?;
    if code != 0 {
        return Err(crate::platform::ActionError::CommandFailed);
    }
    Ok(())
}

#[cfg(windows)]
const LIMINA_NODE_SERVICE: &str = "LiminaNode";

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceLookup {
    Present(u32),
    Missing,
    Failed,
}

#[cfg(windows)]
fn lookup_limina_service() -> ServiceLookup {
    use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_STATUS,
    };

    // SAFETY: null machine/database names select the local SCM and only the
    // connect right is requested.
    let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if scm.is_null() {
        tracing::debug!(
            error = %std::io::Error::last_os_error(),
            "could not connect to the Windows service control manager"
        );
        return ServiceLookup::Failed;
    }
    let name = wide_str(LIMINA_NODE_SERVICE);
    // SAFETY: scm is a live SCM handle and name is NUL-terminated.
    let service = unsafe { OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS) };
    if service.is_null() {
        let error = std::io::Error::last_os_error();
        // SAFETY: scm was returned by OpenSCManagerW.
        unsafe { CloseServiceHandle(scm) };
        if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            return ServiceLookup::Missing;
        }
        tracing::debug!(%error, "could not open the LiminaNode service");
        return ServiceLookup::Failed;
    }
    // SAFETY: SERVICE_STATUS is a plain Win32 output struct that is fully
    // initialized by QueryServiceStatus before its fields are read.
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: service is a live service handle and status is writable.
    let ok = unsafe { QueryServiceStatus(service, &mut status) };
    // SAFETY: both handles came from successful SCM calls.
    unsafe {
        CloseServiceHandle(service);
        CloseServiceHandle(scm);
    }
    if ok == 0 {
        tracing::debug!(
            error = %std::io::Error::last_os_error(),
            "could not query the LiminaNode service status"
        );
        return ServiceLookup::Failed;
    }
    ServiceLookup::Present(status.dwCurrentState)
}

#[cfg(windows)]
pub(crate) fn limina_service_installed() -> bool {
    !matches!(lookup_limina_service(), ServiceLookup::Missing)
}

#[cfg(windows)]
fn limina_service_running() -> bool {
    matches!(
        lookup_limina_service(),
        ServiceLookup::Present(state) if state == windows_sys::Win32::System::Services::SERVICE_RUNNING
    )
}

#[cfg(windows)]
fn wait_limina_service_running() -> Result<(), crate::platform::ActionError> {
    for _ in 0..50 {
        if limina_service_running() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(crate::platform::ActionError::ServiceNotRunning)
}

#[cfg(any(windows, test))]
const SERVICE_START_ACCESS_DENIED: i32 = 5;
#[cfg(any(windows, test))]
const SERVICE_START_ALREADY_RUNNING: i32 = 1056;

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceStartDisposition {
    Wait,
    Elevate,
    Fail,
}

#[cfg(any(windows, test))]
fn service_start_disposition(code: Option<i32>) -> ServiceStartDisposition {
    match code {
        Some(0) | Some(SERVICE_START_ALREADY_RUNNING) => ServiceStartDisposition::Wait,
        Some(SERVICE_START_ACCESS_DENIED) => ServiceStartDisposition::Elevate,
        _ => ServiceStartDisposition::Fail,
    }
}

/// Start the installed service without elevation. The MSI/install script
/// grants Console Logon users SERVICE_START, so this succeeds for the normal
/// desktop session; access-denied falls back to the existing one-time UAC
/// path for older installs or restricted ACLs.
#[cfg(windows)]
fn start_limina_service() -> Result<(), crate::platform::ActionError> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let system_root = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    let sc = system_root.join("System32").join("sc.exe");
    if !sc.is_file() {
        return Err(crate::platform::ActionError::CommandMissing);
    }
    let output = Command::new(&sc)
        .args(["start", LIMINA_NODE_SERVICE])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| crate::platform::ActionError::CommandFailed)?;
    match service_start_disposition(output.status.code()) {
        ServiceStartDisposition::Wait => wait_limina_service_running(),
        ServiceStartDisposition::Elevate => start_limina_service_elevated(),
        ServiceStartDisposition::Fail => Err(crate::platform::ActionError::ServiceStartFailed),
    }
}

#[cfg(windows)]
fn start_limina_service_elevated() -> Result<(), crate::platform::ActionError> {
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::ERROR_SERVICE_ALREADY_RUNNING;

    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let sc = system_root.join("System32").join("sc.exe");
    if !sc.is_file() {
        return Err(crate::platform::ActionError::CommandMissing);
    }
    let code = run_elevated_file(&sc, "start LiminaNode")?;
    if code != 0 && code != ERROR_SERVICE_ALREADY_RUNNING {
        return Err(crate::platform::ActionError::ServiceStartFailed);
    }
    wait_limina_service_running()
}

#[cfg(windows)]
pub(crate) fn open_network_settings() -> std::io::Result<()> {
    use std::ffi::OsStr;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = wide_os(OsStr::new("open"));
    let target = wide_str("ms-settings:network");
    // SAFETY: both strings are NUL-terminated and live through the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result as isize;
    if code > 32 {
        Ok(())
    } else if code != 0 {
        Err(std::io::Error::from_raw_os_error(code as i32))
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn public_network_category_is_public(category: i32) -> bool {
    // NLM_NETWORK_CATEGORY_PUBLIC is 0 in Netlistmgr.h.
    category == 0
}

#[cfg(windows)]
fn public_network_active_inner() -> Result<bool, String> {
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance,
        CoInitializeEx, CoUninitialize,
    };
    use windows_sys::core::GUID;

    struct ApartmentGuard;
    impl Drop for ApartmentGuard {
        fn drop(&mut self) {
            // SAFETY: this guard is created only when CoInitializeEx succeeded
            // on this thread, and it drops on the same thread.
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: CoInitializeEx accepts a null reserved pointer and initializes
    // the calling thread's COM apartment.
    let init = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
    let _apartment = if init >= 0 {
        Some(ApartmentGuard)
    } else if init == windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE {
        None
    } else {
        return Err(format!("CoInitializeEx failed: {init:#x}"));
    };

    let class_id = GUID::from_u128(0xDCB00C01_570F_4A9B_8D69_199FDBA5723B);
    let iid = GUID::from_u128(0xDCB00000_570F_4A9B_8D69_199FDBA5723B);
    let mut manager: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: both GUIDs are live and manager is a writable out pointer.
    let hr = unsafe {
        CoCreateInstance(
            &class_id,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER,
            &iid,
            &mut manager,
        )
    };
    if hr < 0 || manager.is_null() {
        return Err(format!("could not create INetworkListManager: {hr:#x}"));
    }

    unsafe fn vtable_slot(
        object: *mut core::ffi::c_void,
        index: usize,
    ) -> *const core::ffi::c_void {
        // SAFETY: `object` is a live COM interface pointer supplied by COM.
        let vtable = unsafe { *(object as *const *const *const core::ffi::c_void) };
        // SAFETY: every COM vtable has an IUnknown prefix and the requested
        // slot is within the interface declared for `object`.
        unsafe { *vtable.add(index) }
    }
    unsafe fn release(object: *mut core::ffi::c_void) {
        if !object.is_null() {
            // SAFETY: Release is IUnknown slot 2 on every COM interface.
            let release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                unsafe { std::mem::transmute(vtable_slot(object, 2)) };
            // SAFETY: object is a live COM interface pointer and Release is
            // called exactly once for this owned reference.
            unsafe {
                release(object);
            }
        }
    }

    let mut result = Ok(false);
    let mut networks: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: GetNetworks is INetworkListManager slot 7 (IDispatch occupies
    // slots 3..=6), and connected networks is NLM_ENUM_NETWORK_CONNECTED = 1.
    let get_networks: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        i32,
        *mut *mut core::ffi::c_void,
    ) -> i32 = unsafe { std::mem::transmute(vtable_slot(manager, 7)) };
    // SAFETY: manager is a live INetworkListManager and networks is writable.
    let hr = unsafe { get_networks(manager, 1, &mut networks) };
    if hr < 0 || networks.is_null() {
        result = Err(format!("INetworkListManager::GetNetworks failed: {hr:#x}"));
    } else {
        // SAFETY: Next is IEnumNetworks slot 8 (IDispatch occupies 3..=6 and
        // _NewEnum is slot 7).
        let next: unsafe extern "system" fn(
            *mut core::ffi::c_void,
            u32,
            *mut *mut core::ffi::c_void,
            *mut u32,
        ) -> i32 = unsafe { std::mem::transmute(vtable_slot(networks, 8)) };
        let mut checked = 0usize;
        loop {
            if checked >= 128 {
                break;
            }
            checked += 1;
            let mut network: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut fetched = 0u32;
            // SAFETY: networks is a live enum pointer and out slots are valid.
            let hr = unsafe { next(networks, 1, &mut network, &mut fetched) };
            if hr != 0 || fetched != 1 || network.is_null() {
                if hr < 0 {
                    result = Err(format!("IEnumNetworks::Next failed: {hr:#x}"));
                }
                break;
            }
            // SAFETY: GetCategory is INetwork slot 18 (IDispatch occupies
            // 3..=6 and INetwork methods begin at 7).
            let get_category: unsafe extern "system" fn(*mut core::ffi::c_void, *mut i32) -> i32 =
                unsafe { std::mem::transmute(vtable_slot(network, 18)) };
            let mut category = 0i32;
            // SAFETY: network is a live INetwork interface and category is
            // a writable output slot.
            let hr = unsafe { get_category(network, &mut category) };
            // SAFETY: this release consumes the reference returned by Next.
            unsafe { release(network) };
            if hr >= 0 && public_network_category_is_public(category) {
                result = Ok(true);
                break;
            }
        }
        // SAFETY: this release consumes the enumerator returned by GetNetworks.
        unsafe { release(networks) };
    }
    // SAFETY: this release consumes the interface returned by CoCreateInstance.
    unsafe { release(manager) };
    result
}

#[cfg(windows)]
pub(crate) fn public_network_active() -> bool {
    match public_network_active_inner() {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(%error, "could not query the active Windows network profile");
            false
        }
    }
}

#[cfg(windows)]
pub(crate) mod shortcuts_inhibitor {
    use winit::window::Window;

    pub(crate) struct ShortcutsInhibitor;

    impl ShortcutsInhibitor {
        pub(crate) fn new() -> Self {
            Self
        }

        pub(crate) fn set_active(&mut self, _window: &Window, _active: bool) {}

        pub(crate) fn release(&mut self) {}
    }
}

#[cfg(windows)]
pub(crate) mod control {
    use std::io;
    use std::path::{Path, PathBuf};

    use limina_ipc::ControlClient;

    use crate::model::ControlBackend;

    const NODE_EXE: &str = "limina-node.exe";

    /// Connect to whichever daemon is running: the LocalSystem service first,
    /// then a portable per-user node. The service pipe keeps its LocalSystem
    /// server check, and the portable pipe only accepts the node image that
    /// ships beside this agent. There is no fallback to an unverified pipe.
    pub(crate) async fn connect(socket: &Path) -> io::Result<(ControlClient, ControlBackend)> {
        match limina_ipc::connect(socket).await {
            Ok(client) => Ok((client, ControlBackend::Service)),
            Err(service_error) => match connect_portable(socket).await {
                Ok(client) => Ok((client, ControlBackend::Portable)),
                Err(portable_error) => Err(io::Error::new(
                    service_error.kind(),
                    format!(
                        "service pipe {}: {service_error}; portable pipe {}: {portable_error}",
                        socket.display(),
                        portable_pipe_path(socket).display()
                    ),
                )),
            },
        }
    }

    fn portable_pipe_path(socket: &Path) -> PathBuf {
        if socket == Path::new(limina_ipc::WINDOWS_PIPE_PATH) {
            PathBuf::from(limina_ipc::WINDOWS_USER_PIPE_PATH)
        } else {
            socket.to_path_buf()
        }
    }

    async fn connect_portable(socket: &Path) -> io::Result<ControlClient> {
        let node = node_exe_beside(&std::env::current_exe()?)?;
        limina_ipc::connect_user(
            &portable_pipe_path(socket),
            &node,
            limina_ipc::current_session_id(),
        )
        .await
    }

    fn node_exe_beside(agent_exe: &Path) -> io::Result<PathBuf> {
        let dir = agent_exe.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "agent executable has no parent directory",
            )
        })?;
        Ok(dir.join(NODE_EXE))
    }

    #[cfg(test)]
    mod tests {
        use super::{node_exe_beside, portable_pipe_path};
        use std::path::{Path, PathBuf};

        #[test]
        fn explicit_portable_socket_is_not_replaced_by_default() {
            let custom = Path::new(r"\\.\pipe\limina-control-custom");
            assert_eq!(portable_pipe_path(custom), custom);
            assert_eq!(
                portable_pipe_path(Path::new(limina_ipc::WINDOWS_PIPE_PATH)),
                PathBuf::from(limina_ipc::WINDOWS_USER_PIPE_PATH)
            );
        }

        #[test]
        fn node_executable_is_resolved_beside_the_agent() {
            let agent = Path::new("bundle").join("limina-agent.exe");
            assert_eq!(
                node_exe_beside(&agent).expect("agent has a parent"),
                Path::new("bundle").join("limina-node.exe")
            );
        }
    }
}

pub(crate) mod paths {
    use std::env;
    use std::path::{Path, PathBuf};

    pub(crate) fn config_path() -> Option<PathBuf> {
        env::var_os("APPDATA").map(|base| config_path_from(Path::new(&base)))
    }

    pub(crate) fn log_candidates() -> Vec<PathBuf> {
        let temp = env::temp_dir().join("limina-agent.log");
        let preferred = env::var_os("LIMINA_AGENT_LOG")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("limina/agent.log"))
            })
            .or_else(|| {
                env::var_os("APPDATA").map(|base| PathBuf::from(base).join("limina/agent.log"))
            })
            .unwrap_or_else(|| temp.clone());
        log_candidates_from(preferred, temp)
    }

    pub(crate) fn clipboard_log_candidates() -> Vec<PathBuf> {
        let temp = env::temp_dir().join("limina-clipboard-worker.log");
        let preferred = env::var_os("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("limina/clipboard-worker.log"))
            .unwrap_or_else(|| temp.clone());
        log_candidates_from(preferred, temp)
    }

    fn config_path_from(base: &Path) -> PathBuf {
        base.join("limina/agent.json")
    }

    fn log_candidates_from(preferred: PathBuf, temp: PathBuf) -> Vec<PathBuf> {
        vec![preferred, temp]
    }

    #[cfg(test)]
    mod tests {
        use super::{
            clipboard_log_candidates, config_path, config_path_from, log_candidates,
            log_candidates_from,
        };
        use std::path::PathBuf;

        #[test]
        fn config_path_is_below_the_roaming_app_data_directory() {
            let base = PathBuf::from("appdata");
            assert_eq!(config_path_from(&base), base.join("limina/agent.json"));
            let _ = config_path();
        }

        #[test]
        fn log_candidates_put_the_preferred_path_first() {
            let preferred = PathBuf::from("local/limina/agent.log");
            let temp = PathBuf::from("tmp/limina-agent.log");
            assert_eq!(
                log_candidates_from(preferred.clone(), temp.clone()),
                vec![preferred, temp]
            );
            let _ = log_candidates();
        }

        #[test]
        fn clipboard_log_prefers_the_local_app_data_directory() {
            let preferred = PathBuf::from("local/limina/clipboard-worker.log");
            let temp = PathBuf::from("tmp/limina-clipboard-worker.log");
            assert_eq!(
                log_candidates_from(preferred.clone(), temp.clone()),
                vec![preferred, temp]
            );
            let _ = clipboard_log_candidates();
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownPipeAction {
    Shutdown,
    Ignore,
}

/// Parse one JSON clipboard event line from the shutdown pipe.
#[cfg(any(windows, test))]
pub(crate) fn shutdown_pipe_action(line: &str) -> ShutdownPipeAction {
    use limina_ipc::ClipboardEvent;
    match serde_json::from_str::<ClipboardEvent>(line.trim()) {
        Ok(ClipboardEvent::Shutdown) => ShutdownPipeAction::Shutdown,
        Ok(_) | Err(_) => ShutdownPipeAction::Ignore,
    }
}

#[cfg(windows)]
pub(crate) mod shutdown_pipe {
    use limina_ipc::{BoundedLine, bind_current_user};

    use super::{ShutdownPipeAction, shutdown_pipe_action};

    const MAX_EVENT_LINE_BYTES: usize = 8192;

    /// Spawn the per-session shutdown listener on a user-only first-instance
    /// named pipe. Empty, oversized, or malformed lines are ignored.
    pub(crate) fn spawn(
        path: Option<std::path::PathBuf>,
        callback: impl FnOnce() + Send + 'static,
    ) {
        let Some(path) = path else {
            return;
        };
        tokio::spawn(async move {
            let mut listener = match bind_current_user(&path).await {
                Ok(listener) => listener,
                Err(error) => {
                    tracing::debug!(%error, "clipboard shutdown pipe unavailable");
                    return;
                }
            };
            let mut trigger = Some(Box::new(callback) as Box<dyn FnOnce() + Send>);
            loop {
                let mut connection = match listener.accept().await {
                    Ok(connection) => connection,
                    Err(error) => {
                        tracing::debug!(%error, "clipboard shutdown pipe accept failed");
                        continue;
                    }
                };
                let mut line = String::new();
                let action = match connection
                    .read_line_limited(&mut line, MAX_EVENT_LINE_BYTES)
                    .await
                {
                    Ok(BoundedLine::Line(_)) => shutdown_pipe_action(&line),
                    Ok(BoundedLine::Eof | BoundedLine::TooLarge) | Err(_) => {
                        ShutdownPipeAction::Ignore
                    }
                };
                if action == ShutdownPipeAction::Shutdown {
                    if let Some(callback) = trigger.take() {
                        callback();
                    }
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod shutdown_pipe_tests {
    use super::{ShutdownPipeAction, shutdown_pipe_action};

    #[test]
    fn shutdown_event_line_requests_shutdown() {
        assert_eq!(
            shutdown_pipe_action("{\"event\":\"shutdown\"}\n"),
            ShutdownPipeAction::Shutdown
        );
        assert_eq!(
            shutdown_pipe_action("  {\"event\":\"shutdown\"}  "),
            ShutdownPipeAction::Shutdown
        );
    }

    #[test]
    fn non_shutdown_and_malformed_lines_are_ignored() {
        assert_eq!(
            shutdown_pipe_action(
                "{\"event\":\"bulk_serve_request\",\"transfer_id\":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],\"peer_id\":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2],\"offer_id\":[3,3,3,3,3,3,3,3,3,3,3,3,3,3,3,3],\"lane\":3,\"meta_cbor\":[]}"
            ),
            ShutdownPipeAction::Ignore
        );
        assert_eq!(shutdown_pipe_action(""), ShutdownPipeAction::Ignore);
        assert_eq!(
            shutdown_pipe_action("{\"event\":\"unknown\"}"),
            ShutdownPipeAction::Ignore
        );
        assert_eq!(shutdown_pipe_action("not json"), ShutdownPipeAction::Ignore);
    }
}

#[cfg(windows)]
pub(crate) mod clipboard_worker {
    use std::io;
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, SetLastError,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// Owns the session clipboard worker mutex until the worker exits.
    pub(crate) struct WorkerMutex(HANDLE);

    impl Drop for WorkerMutex {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by CreateMutexW and is owned by
            // this guard until drop.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(crate) fn mutex_name() -> String {
        let session = limina_ipc::current_session_id().unwrap_or(0);
        format!("Local\\limina-clipboard-worker-{session}-mutex")
    }

    /// Claim the session-scoped clipboard worker mutex. Returns `Ok(None)` when
    /// another worker already owns the slot (or a higher-integrity worker
    /// owns it), so a duplicate headless worker exits silently.
    pub(crate) fn claim_mutex() -> io::Result<Option<WorkerMutex>> {
        let name = wide(&mutex_name());
        // SAFETY: SetLastError only writes this thread's last-error value.
        unsafe {
            SetLastError(0);
        }
        // SAFETY: name is a valid NUL-terminated UTF-16 string and the default
        // security attributes are requested with null pointers.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        // SAFETY: CreateMutexW just returned; last-error classifies whether the
        // object already existed.
        let last_error = unsafe { GetLastError() };
        if handle.is_null() {
            if last_error == ERROR_ACCESS_DENIED {
                return Ok(None);
            }
            return Err(io::Error::from_raw_os_error(
                i32::try_from(last_error).unwrap_or(0),
            ));
        }
        if last_error == ERROR_ALREADY_EXISTS {
            // SAFETY: handle was returned by CreateMutexW and is not kept.
            let _ = unsafe { CloseHandle(handle) };
            return Ok(None);
        }
        Ok(Some(WorkerMutex(handle)))
    }

    pub(crate) fn resolve_socket(explicit: Option<PathBuf>) -> Option<PathBuf> {
        explicit.or_else(limina_ipc::default_control_socket)
    }
}

pub(crate) mod autostart {
    #[cfg(windows)]
    use std::io;

    #[cfg(windows)]
    use std::path::Path;
    #[cfg(windows)]
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    #[cfg(windows)]
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    #[cfg(windows)]
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    #[cfg(windows)]
    const VALUE_NAME: &str = "Limina";

    #[cfg(any(windows, test))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AutostartAction {
        None,
        WriteUser,
        DeleteUser,
        DeleteMachineAndUser,
    }

    #[cfg(any(windows, test))]
    fn plan_autostart(enable: bool, machine_present: bool) -> AutostartAction {
        if enable {
            if machine_present {
                AutostartAction::None
            } else {
                AutostartAction::WriteUser
            }
        } else if machine_present {
            AutostartAction::DeleteMachineAndUser
        } else {
            AutostartAction::DeleteUser
        }
    }

    #[cfg(windows)]
    pub(crate) fn is_enabled() -> io::Result<bool> {
        #[cfg(windows)]
        {
            if has_run_value(HKEY_CURRENT_USER)? {
                return Ok(true);
            }
            has_run_value(HKEY_LOCAL_MACHINE)
        }
        #[cfg(not(windows))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::i18n::t(crate::i18n::Key::CapabilitiesUnsupported),
            ))
        }
    }

    #[cfg(windows)]
    pub(crate) fn set(enabled: bool) -> io::Result<()> {
        #[cfg(windows)]
        {
            let machine_present = has_run_value(HKEY_LOCAL_MACHINE)?;
            match plan_autostart(enabled, machine_present) {
                AutostartAction::None => Ok(()),
                AutostartAction::WriteUser => {
                    let exe = std::env::current_exe()?;
                    set_run_value(&run_value(&exe))
                }
                AutostartAction::DeleteUser => delete_run_value(),
                AutostartAction::DeleteMachineAndUser => {
                    delete_machine_run_elevated()?;
                    delete_run_value()
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = enabled;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::i18n::t(crate::i18n::Key::CapabilitiesUnsupported),
            ))
        }
    }

    #[cfg(windows)]
    fn delete_machine_run_elevated() -> io::Result<()> {
        let system_root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let reg = system_root.join("System32").join("reg.exe");
        if !reg.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                crate::platform::ActionError::CommandMissing.code(),
            ));
        }
        let parameters =
            r#"delete "HKLM\Software\Microsoft\Windows\CurrentVersion\Run" /v Limina /f"#;
        let code = super::run_elevated_file(&reg, parameters).map_err(|error| {
            io::Error::other(format!(
                "{}: {}",
                crate::platform::ActionError::CommandFailed.code(),
                error.code()
            ))
        })?;
        // reg.exe returns 1 when the value is already absent; that is a
        // successful end state for disabling autostart.
        if code != 0 && code != 1 {
            return Err(io::Error::other(format!(
                "could not remove machine autostart (reg.exe exit {code})"
            )));
        }
        Ok(())
    }

    #[cfg(windows)]
    fn run_value(exe: &Path) -> String {
        format!("\"{}\" --minimized", exe.display())
    }

    #[cfg(windows)]
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[cfg(windows)]
    fn open_run_key(root: HKEY, access: u32) -> io::Result<HKEY> {
        let key_name = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: the key name is NUL-terminated and `key` is writable.
        let status = unsafe { RegOpenKeyExW(root, key_name.as_ptr(), 0, access, &mut key) };
        if status == 0 {
            Ok(key)
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(windows)]
    fn has_run_value(root: HKEY) -> io::Result<bool> {
        let key = match open_run_key(root, KEY_QUERY_VALUE) {
            Ok(key) => key,
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        let name = wide(VALUE_NAME);
        let mut kind = 0u32;
        let mut size = 0u32;
        // SAFETY: `key` is open for KEY_QUERY_VALUE and `name` is
        // NUL-terminated; null data with a zero size is a size query.
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        // SAFETY: `key` came from RegOpenKeyExW and is closed exactly once.
        unsafe { RegCloseKey(key) };
        if status == 0 {
            Ok(true)
        } else if status == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(windows)]
    fn set_run_value(value: &str) -> io::Result<()> {
        let key = open_run_key(HKEY_CURRENT_USER, KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `key` is open for KEY_SET_VALUE, `name` is NUL-terminated,
        // and `data` is a live UTF-16 string with its byte length supplied.
        let status = unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * std::mem::size_of::<u16>()) as u32,
            )
        };
        // SAFETY: `key` came from RegOpenKeyExW and is closed exactly once.
        unsafe { RegCloseKey(key) };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(windows)]
    fn delete_run_value() -> io::Result<()> {
        let key = match open_run_key(HKEY_CURRENT_USER, KEY_SET_VALUE) {
            Ok(key) => key,
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let name = wide(VALUE_NAME);
        // SAFETY: `key` is open for KEY_SET_VALUE and `name` is terminated.
        let status = unsafe { RegDeleteValueW(key, name.as_ptr()) };
        // SAFETY: `key` came from RegOpenKeyExW and is closed exactly once.
        unsafe { RegCloseKey(key) };
        if status == 0 || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(all(test, windows))]
    mod tests {
        use super::run_value;
        use std::path::Path;

        #[test]
        fn autostart_invokes_the_agent_minimized() {
            assert_eq!(
                run_value(Path::new(r"C:\Program Files\Limina\limina-agent.exe")),
                r#""C:\Program Files\Limina\limina-agent.exe" --minimized"#
            );
        }
    }

    #[cfg(test)]
    mod plan_tests {
        use super::{AutostartAction, plan_autostart};

        #[test]
        fn machine_autostart_is_adopted_and_not_duplicated() {
            assert_eq!(plan_autostart(true, true), AutostartAction::None);
            assert_eq!(plan_autostart(true, false), AutostartAction::WriteUser);
            assert_eq!(
                plan_autostart(false, true),
                AutostartAction::DeleteMachineAndUser
            );
            assert_eq!(plan_autostart(false, false), AutostartAction::DeleteUser);
        }
    }
}

pub(crate) mod shutdown {
    use std::path::Path;
    use std::path::PathBuf;

    #[cfg_attr(
        all(windows, not(test)),
        expect(
            dead_code,
            reason = "Windows has no suspend-on-signal path until the native helper"
        )
    )]
    pub(crate) fn suspend_control(_socket: &Path) {}

    pub(crate) async fn watch(_socket: PathBuf) {}

    #[cfg(test)]
    mod tests {
        use super::{suspend_control, watch};
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        #[test]
        fn suspend_control_is_a_noop() {
            suspend_control(Path::new("control.sock"));
        }

        #[tokio::test]
        async fn shutdown_watch_is_a_noop() {
            tokio::time::timeout(Duration::from_secs(1), watch(PathBuf::from("control.sock")))
                .await
                .expect("windows shutdown watch returns immediately");
        }
    }
}

pub(crate) mod setup {
    pub(crate) use crate::platform::SetupError;

    #[cfg(windows)]
    pub(crate) async fn run() -> Result<String, SetupError> {
        match tokio::task::spawn_blocking(super::start_limina_service).await {
            Ok(Ok(())) => Ok(String::new()),
            Ok(Err(error)) => Err(SetupError::SudoFailed(error.code().to_owned())),
            Err(_) => Err(SetupError::SudoFailed(
                crate::platform::ActionError::PermissionFinishFailed
                    .code()
                    .to_owned(),
            )),
        }
    }

    #[cfg(not(windows))]
    pub(crate) async fn run() -> Result<String, SetupError> {
        let _ = ();
        Err(SetupError::Unsupported)
    }

    #[cfg(all(test, not(windows)))]
    mod tests {
        use super::{SetupError, run};

        #[tokio::test]
        async fn setup_is_unsupported() {
            assert!(matches!(run().await, Err(SetupError::Unsupported)));
        }
    }
}

pub(crate) mod service {
    use std::io;

    pub(crate) fn stop_bridge() -> io::Result<()> {
        Ok(())
    }

    /// Change whether the installed service starts at boot. Service ACLs do
    /// not grant SERVICE_CHANGE_CONFIG, so this uses the existing controlled
    /// UAC helper; portable installs have no service and skip it.
    #[cfg(windows)]
    pub(crate) fn set_startup(enabled: bool) -> io::Result<()> {
        if !super::limina_service_installed() {
            return Ok(());
        }
        let system_root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let sc = system_root.join("System32").join("sc.exe");
        if !sc.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                crate::platform::ActionError::CommandMissing.code(),
            ));
        }
        let start = if enabled { "auto" } else { "demand" };
        let parameters = format!("config {} start= {start}", super::LIMINA_NODE_SERVICE);
        let code = super::run_elevated_file(&sc, &parameters).map_err(|error| {
            io::Error::other(format!(
                "{}: {}",
                crate::platform::ActionError::CommandFailed.code(),
                error.code()
            ))
        })?;
        if code != 0 {
            return Err(io::Error::other(format!(
                "could not set {} startup type (sc.exe exit {code})",
                super::LIMINA_NODE_SERVICE
            )));
        }
        Ok(())
    }

    /// Stop the installed `LiminaNode` service without requesting elevation.
    /// The MSI grants this right to the interactive user; if that ACL is
    /// missing, the SCM returns access denied and the caller keeps the app
    /// open with an error instead of claiming a clean exit.
    #[cfg(windows)]
    pub(crate) fn stop_node() -> io::Result<()> {
        use super::{LIMINA_NODE_SERVICE, wide_str};
        use std::time::Duration;
        use windows_sys::Win32::System::Services::{
            CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
            SC_MANAGER_CONNECT, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_STATUS,
            SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
        };

        let name = wide_str(LIMINA_NODE_SERVICE);
        // SAFETY: null machine/database names select the local SCM.
        let scm = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
        if scm.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: scm is live; name is NUL-terminated; the access bits request
        // only stop and status.
        let service =
            unsafe { OpenServiceW(scm, name.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS) };
        if service.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: scm came from OpenSCManagerW.
            unsafe { CloseServiceHandle(scm) };
            return Err(error);
        }
        // SAFETY: SERVICE_STATUS is fully initialized by QueryServiceStatus.
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: service is live and status is writable.
        if unsafe { QueryServiceStatus(service, &mut status) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: both handles are live.
            unsafe {
                CloseServiceHandle(service);
                CloseServiceHandle(scm);
            }
            return Err(error);
        }
        if status.dwCurrentState != SERVICE_STOPPED {
            // SAFETY: service is live and status is writable.
            let sent = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut status) };
            if sent == 0 {
                let error = io::Error::last_os_error();
                // A service that stopped between the query and the request is
                // already in the desired state.
                // SAFETY: status is writable.
                let _ = unsafe { QueryServiceStatus(service, &mut status) };
                if status.dwCurrentState != SERVICE_STOPPED
                    && status.dwCurrentState != SERVICE_STOP_PENDING
                {
                    // SAFETY: both handles are live.
                    unsafe {
                        CloseServiceHandle(service);
                        CloseServiceHandle(scm);
                    }
                    return Err(error);
                }
            }
            for _ in 0..100 {
                if status.dwCurrentState == SERVICE_STOPPED {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: service is live and status is writable.
                if unsafe { QueryServiceStatus(service, &mut status) } == 0 {
                    let error = io::Error::last_os_error();
                    // SAFETY: both handles are live.
                    unsafe {
                        CloseServiceHandle(service);
                        CloseServiceHandle(scm);
                    }
                    return Err(error);
                }
            }
            if status.dwCurrentState != SERVICE_STOPPED {
                // SAFETY: both handles are live.
                unsafe {
                    CloseServiceHandle(service);
                    CloseServiceHandle(scm);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "LiminaNode did not stop",
                ));
            }
        }
        // SAFETY: both handles are live.
        unsafe {
            CloseServiceHandle(service);
            CloseServiceHandle(scm);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::stop_bridge;

        #[test]
        fn stop_bridge_is_a_noop() {
            stop_bridge().expect("windows stop_bridge is a noop");
        }
    }
}

pub(crate) mod diagnostics {
    use std::io;
    use std::path::Path;

    #[cfg(windows)]
    use std::os::windows::ffi::OsStrExt;
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    #[cfg(windows)]
    use std::process::Command;
    #[cfg(windows)]
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    #[cfg(windows)]
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    #[cfg(windows)]
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    #[cfg(windows)]
    pub(crate) fn open_path(path: &Path) -> io::Result<()> {
        open_path_with(path, open_with_shell, open_with_explorer)
    }

    fn open_path_with<S, E>(path: &Path, shell: S, explorer: E) -> io::Result<()>
    where
        S: FnOnce(&Path) -> io::Result<()>,
        E: FnOnce(&Path) -> io::Result<()>,
    {
        match shell(path) {
            Ok(()) => Ok(()),
            Err(shell_error) => explorer(path).map_err(|explorer_error| {
                io::Error::new(
                    shell_error.kind(),
                    format!(
                        "ShellExecuteW failed: {shell_error}; explorer fallback failed: {explorer_error}"
                    ),
                )
            }),
        }
    }

    #[cfg(windows)]
    fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    #[cfg(windows)]
    fn open_with_shell(path: &Path) -> io::Result<()> {
        let verb = wide(std::ffi::OsStr::new("open"));
        let file = wide(path.as_os_str());
        // SAFETY: ShellExecuteW reads NUL-terminated UTF-16 strings that live
        // for the duration of the call and does not create a console window.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result as isize;
        if code > 32 {
            Ok(())
        } else if code != 0 {
            Err(io::Error::from_raw_os_error(code as i32))
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(windows)]
    fn explorer_command(path: &Path) -> Command {
        let mut command = Command::new("explorer.exe");
        command.arg(path);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }

    #[cfg(windows)]
    fn open_with_explorer(path: &Path) -> io::Result<()> {
        explorer_command(path).spawn().map(|_| ())
    }

    #[cfg(test)]
    mod tests {
        use super::open_path_with;
        use std::cell::RefCell;
        use std::io;
        use std::path::Path;
        use std::rc::Rc;

        #[test]
        fn open_path_falls_back_to_explorer_after_shell_failure() {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&calls);
            open_path_with(
                Path::new("logs"),
                |_| Err(io::Error::other("ShellExecuteW failed")),
                |path| {
                    seen.borrow_mut().push(path.to_path_buf());
                    Ok(())
                },
            )
            .expect("explorer fallback succeeds");
            assert_eq!(*calls.borrow(), vec![Path::new("logs").to_path_buf()]);
        }

        #[test]
        fn open_path_reports_both_shell_and_explorer_failures() {
            let error = open_path_with(
                Path::new("logs"),
                |_| Err(io::Error::other("shell unavailable")),
                |_| Err(io::Error::other("explorer unavailable")),
            )
            .expect_err("both openers failed");
            let text = error.to_string();
            assert!(text.contains("shell unavailable"));
            assert!(text.contains("explorer unavailable"));
        }

        #[cfg(windows)]
        #[test]
        fn explorer_fallback_uses_explorer_command() {
            let command = super::explorer_command(Path::new("logs"));
            assert_eq!(command.get_program(), "explorer.exe");
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                vec![std::ffi::OsStr::new("logs")]
            );
        }

        #[cfg(windows)]
        #[test]
        #[ignore = "opens a real Explorer window; run interactively on a desktop"]
        fn open_path_opens_the_log_directory() {
            let directory = tempfile::tempdir().expect("temporary log directory");
            super::open_path(directory.path()).expect("open log directory");
        }
    }
}

#[cfg(windows)]
mod portable_launcher {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW,
        PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess,
    };

    static PORTABLE_JOB: Mutex<Option<OwnedJob>> = Mutex::new(None);

    struct OwnedJob(HANDLE);

    // SAFETY: the handle is process-owned and protected by PORTABLE_JOB; it
    // is kept open for the entire agent lifetime so closing the agent kills
    // the portable node.
    unsafe impl Send for OwnedJob {}

    impl OwnedJob {
        fn new() -> io::Result<Self> {
            // SAFETY: an unnamed job object with default security attributes.
            let job = unsafe { CreateJobObjectW(null(), null()) };
            if job.is_null() {
                let error = io::Error::last_os_error();
                return Err(io::Error::new(
                    error.kind(),
                    crate::platform::ActionError::PortableStartFailed.code(),
                ));
            }
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: limits is fully initialized for the extended-info class.
            let configured = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if configured == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: job is a live handle owned by this failed constructor.
                unsafe { CloseHandle(job) };
                return Err(io::Error::new(
                    error.kind(),
                    crate::platform::ActionError::PortableStartFailed.code(),
                ));
            }
            Ok(Self(job))
        }
    }

    impl Drop for OwnedJob {
        fn drop(&mut self) {
            // SAFETY: OwnedJob owns this live job handle.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn portable_job() -> io::Result<HANDLE> {
        let mut guard = PORTABLE_JOB
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if guard.is_none() {
            *guard = Some(OwnedJob::new()?);
        }
        Ok(guard.as_ref().expect("portable job initialized").0)
    }

    fn append_quoted_arg(line: &mut Vec<u16>, arg: &OsStr) {
        let units: Vec<u16> = arg.encode_wide().collect();
        super::append_quoted_units(line, &units);
    }

    fn spawn_node(node: &Path, job: HANDLE) -> io::Result<()> {
        let application = node
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut command_line = Vec::new();
        append_quoted_arg(&mut command_line, node.as_os_str());
        command_line.push(b' ' as u16);
        append_quoted_arg(&mut command_line, OsStr::new("--discovery"));
        command_line.push(0);

        // SAFETY: STARTUPINFOW is a plain Win32 input struct zeroed before
        // its cbSize and pointer fields are set.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        // SAFETY: PROCESS_INFORMATION is a plain Win32 output struct that
        // CreateProcessW fully fills in before it is read.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: all UTF-16 buffers are NUL-terminated and live through the
        // call; the new process is created suspended so it cannot escape the
        // job between creation and assignment.
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED,
                null(),
                null(),
                &startup,
                &mut info,
            )
        };
        if created == 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                crate::platform::ActionError::PortableStartFailed.code(),
            ));
        }
        // SAFETY: both handles are live and the child is still suspended.
        if unsafe { AssignProcessToJobObject(job, info.hProcess) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: the suspended child must not outlive a failed job bind.
            unsafe {
                TerminateProcess(info.hProcess, 1);
                CloseHandle(info.hThread);
                CloseHandle(info.hProcess);
            }
            return Err(io::Error::new(
                error.kind(),
                crate::platform::ActionError::PortableStartFailed.code(),
            ));
        }
        // SAFETY: info.hThread is the suspended child's main thread handle.
        let resumed = unsafe { ResumeThread(info.hThread) };
        if resumed == u32::MAX {
            let error = io::Error::last_os_error();
            // SAFETY: cleanup of the just-created child handles.
            unsafe {
                TerminateProcess(info.hProcess, 1);
                CloseHandle(info.hThread);
                CloseHandle(info.hProcess);
            }
            return Err(io::Error::new(
                error.kind(),
                crate::platform::ActionError::PortableStartFailed.code(),
            ));
        }
        // SAFETY: both process and thread handles are owned by this launcher.
        unsafe {
            CloseHandle(info.hThread);
            CloseHandle(info.hProcess);
        }
        Ok(())
    }

    /// Portable mode is deliberately two processes: this agent plus one node.
    /// The node embeds the ordinary-user helper, so no helper child is spawned.
    pub(super) fn start_portable_node() -> io::Result<()> {
        let exe = std::env::current_exe().map_err(|error| {
            io::Error::new(
                error.kind(),
                crate::platform::ActionError::ProgramMissing.code(),
            )
        })?;
        let dir = exe.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                crate::platform::ActionError::ProgramMissing.code(),
            )
        })?;
        let node = dir.join("limina-node.exe");
        if !node.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                crate::platform::ActionError::PortableFilesMissing.code(),
            ));
        }
        let job = portable_job()?;
        spawn_node(&node, job)
    }
}

#[cfg(windows)]
pub(crate) fn start_portable_node() -> std::io::Result<()> {
    portable_launcher::start_portable_node()
}

#[cfg(test)]
mod quoting_tests {
    use super::append_quoted_units;

    fn quote(arg: &str) -> String {
        let units: Vec<u16> = arg.encode_utf16().collect();
        let mut line = Vec::new();
        append_quoted_units(&mut line, &units);
        String::from_utf16(&line).expect("command line is valid UTF-16")
    }

    #[test]
    fn quoted_windows_paths_preserve_backslashes() {
        assert_eq!(
            quote(r"C:\Program Files\Limina\limina-node.exe"),
            r#""C:\Program Files\Limina\limina-node.exe""#
        );
        assert_eq!(
            quote(r"C:\Limina\limina-node.exe"),
            r"C:\Limina\limina-node.exe"
        );
    }

    #[test]
    fn quoted_windows_paths_escape_quotes_and_trailing_backslashes() {
        assert_eq!(
            quote(r#"C:\Program Files\Limina \"quoted" dir\"#),
            r#""C:\Program Files\Limina \\\"quoted\" dir\\""#
        );
    }
}

#[cfg(test)]
mod service_start_tests {
    use super::{ServiceStartDisposition, service_start_disposition};

    #[test]
    fn service_start_disposition_uses_acl_then_uac_fallback() {
        assert_eq!(
            service_start_disposition(Some(0)),
            ServiceStartDisposition::Wait
        );
        assert_eq!(
            service_start_disposition(Some(1056)),
            ServiceStartDisposition::Wait
        );
        assert_eq!(
            service_start_disposition(Some(5)),
            ServiceStartDisposition::Elevate
        );
        assert_eq!(
            service_start_disposition(Some(1060)),
            ServiceStartDisposition::Fail
        );
        assert_eq!(
            service_start_disposition(None),
            ServiceStartDisposition::Fail
        );
    }
}

#[cfg(all(test, windows))]
mod windows_live_tests {
    use super::*;

    #[test]
    #[ignore = "queries the live Windows network profile"]
    fn live_public_network_query_succeeds() {
        let result = public_network_active_inner();
        println!("public_network_active_inner={result:?}");
        assert!(result.is_ok(), "live network query failed: {result:?}");
    }

    #[tokio::test]
    #[ignore = "requires an installed stopped LiminaNode service and an elevated interactive session"]
    async fn live_start_installed_service_succeeds() {
        assert!(
            limina_service_installed(),
            "install the LiminaNode service before running this test"
        );
        let result = crate::platform::setup::run().await;
        println!("setup::run={result:?}");
        assert!(result.is_ok(), "starting LiminaNode failed: {result:?}");
        assert!(
            limina_service_running(),
            "LiminaNode did not become running"
        );
    }

    #[tokio::test]
    #[ignore = "requires limina-node.exe staged beside the test binary"]
    async fn portable_node_is_bound_to_the_kill_on_close_job() {
        let exe = std::env::current_exe().expect("test executable path");
        let dir = exe.parent().expect("test executable directory");
        let node = dir.join("limina-node.exe");
        assert!(
            node.is_file(),
            "stage limina-node.exe beside the test binary"
        );
        portable_launcher::start_portable_node().expect("start portable node");
        let mut connected = false;
        for _ in 0..50 {
            let session = limina_ipc::current_session_id();
            if limina_ipc::connect_user(
                std::path::Path::new(limina_ipc::WINDOWS_USER_PIPE_PATH),
                &node,
                session,
            )
            .await
            .is_ok()
            {
                connected = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(connected, "portable node did not serve its session pipe");
    }
}
