#[cfg(windows)]
pub(crate) fn run_elevated_cli(args: &[&str]) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let agent =
        std::env::current_exe().map_err(|err| format!("could not locate limina.exe: {err}"))?;
    let cli = agent
        .parent()
        .map(|dir| dir.join("limina.exe"))
        .ok_or_else(|| "limina-agent.exe has no parent directory".to_owned())?;
    if !cli.is_file() {
        return Err("limina.exe was not found beside limina-agent.exe".to_owned());
    }
    let wide = |value: &OsStr| {
        value
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let verb = wide(OsStr::new("runas"));
    let file = wide(cli.as_os_str());
    let parameters = wide(OsStr::new(&args.join(" ")));
    // SAFETY: SHELLEXECUTEINFOW is a plain Win32 output struct and zero is its
    // documented initial state before cbSize is filled in.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.hwnd = null_mut();
    info.lpDirectory = std::ptr::null();
    info.nShow = SW_HIDE;
    // SAFETY: all strings are NUL-terminated and live through the call; the
    // output fields were zero-initialized above.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(1223) {
            return Err("administrator permission was cancelled".to_owned());
        }
        return Err(format!(
            "Windows could not start the elevated command: {error}"
        ));
    }
    if info.hProcess.is_null() {
        return Err("Windows did not start the elevated command".to_owned());
    }
    // SAFETY: hProcess is the live process handle returned by ShellExecuteExW.
    let wait = unsafe { WaitForSingleObject(info.hProcess, u32::MAX) };
    let mut code = 0u32;
    // SAFETY: hProcess is still live and code is a valid output slot.
    let got_code = unsafe { GetExitCodeProcess(info.hProcess, &mut code) };
    // SAFETY: the process handle is owned by this invocation.
    unsafe { CloseHandle(info.hProcess) };
    if wait != 0 {
        return Err("Windows did not finish the elevated command".to_owned());
    }
    if got_code == 0 {
        return Err(format!(
            "Windows could not read the elevated command result: {}",
            std::io::Error::last_os_error()
        ));
    }
    if code != 0 {
        return Err(format!("the elevated command failed (exit code {code})"));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn shortcut_modifier_mask() -> u8 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VKS: [i32; 8] = [0xA2, 0xA3, 0xA0, 0xA1, 0xA4, 0xA5, 0x5B, 0x5C];
    let mut mask = 0u8;
    for (index, vk) in VKS.into_iter().enumerate() {
        // SAFETY: GetAsyncKeyState accepts any virtual-key code and has no
        // pointer arguments; the high bit is the current down state.
        if unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000 != 0 {
            mask |= 1 << index;
        }
    }
    mask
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

    fn config_path_from(base: &Path) -> PathBuf {
        base.join("limina/agent.json")
    }

    fn log_candidates_from(preferred: PathBuf, temp: PathBuf) -> Vec<PathBuf> {
        vec![preferred, temp]
    }

    #[cfg(test)]
    mod tests {
        use super::{config_path, config_path_from, log_candidates, log_candidates_from};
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
    }
}

pub(crate) mod autostart {
    use std::io;

    #[cfg(windows)]
    use std::path::Path;
    #[cfg(windows)]
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    #[cfg(windows)]
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    #[cfg(windows)]
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    #[cfg(windows)]
    const VALUE_NAME: &str = "Limina";

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn is_enabled() -> io::Result<bool> {
        #[cfg(windows)]
        {
            let key = open_run_key(KEY_QUERY_VALUE)?;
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
        #[cfg(not(windows))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::i18n::t(crate::i18n::Key::CapabilitiesUnsupported),
            ))
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set(enabled: bool) -> io::Result<()> {
        #[cfg(windows)]
        {
            if enabled {
                let exe = std::env::current_exe()?;
                set_run_value(&run_value(&exe))
            } else {
                delete_run_value()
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
    fn run_value(exe: &Path) -> String {
        format!("\"{}\" --minimized", exe.display())
    }

    #[cfg(windows)]
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[cfg(windows)]
    fn open_run_key(access: u32) -> io::Result<HKEY> {
        let key_name = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: the key name is NUL-terminated and `key` is writable.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key_name.as_ptr(), 0, access, &mut key) };
        if status == 0 {
            Ok(key)
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(windows)]
    fn set_run_value(value: &str) -> io::Result<()> {
        let key = open_run_key(KEY_SET_VALUE)?;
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
        let key = open_run_key(KEY_SET_VALUE)?;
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

    pub(crate) async fn run() -> Result<String, SetupError> {
        Err(SetupError::Unsupported)
    }

    #[cfg(test)]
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
pub(crate) fn start_portable_node() -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "limina-agent.exe has no parent directory",
        )
    })?;
    let node = dir.join("limina-node.exe");
    if !node.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "limina-node.exe was not found beside limina-agent.exe; install the Windows service or use the extracted portable package.",
        ));
    }
    Command::new(node)
        .arg("--discovery")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(|_| ())
}
