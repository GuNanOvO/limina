#[cfg(windows)]
pub(crate) mod control {
    use std::io;
    use std::path::{Path, PathBuf};

    use limina_ipc::ControlClient;

    const NODE_EXE: &str = "limina-node.exe";

    /// Connect to whichever daemon is running: the LocalSystem service first,
    /// then a portable per-user node. The service pipe keeps its LocalSystem
    /// server check, and the portable pipe only accepts the node image that
    /// ships beside this agent. There is no fallback to an unverified pipe.
    pub(crate) async fn connect(socket: &Path) -> io::Result<ControlClient> {
        match limina_ipc::connect(socket).await {
            Ok(client) => Ok(client),
            Err(service_error) => match connect_portable().await {
                Ok(client) => Ok(client),
                Err(portable_error) => Err(io::Error::new(
                    service_error.kind(),
                    format!(
                        "service pipe {}: {service_error}; portable pipe {}: {portable_error}",
                        socket.display(),
                        limina_ipc::WINDOWS_USER_PIPE_PATH
                    ),
                )),
            },
        }
    }

    async fn connect_portable() -> io::Result<ControlClient> {
        let node = node_exe_beside(&std::env::current_exe()?)?;
        limina_ipc::connect_user(
            Path::new(limina_ipc::WINDOWS_USER_PIPE_PATH),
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
        use super::node_exe_beside;
        use std::path::Path;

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
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
        RegOpenKeyExW, RegSetValueExW,
    };

    #[cfg(windows)]
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    #[cfg(windows)]
    const VALUE_NAME: &str = "Limina";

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
    fn open_run_key() -> io::Result<HKEY> {
        let key_name = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: the key name is NUL-terminated and `key` is writable.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_name.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if status == 0 {
            Ok(key)
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    #[cfg(windows)]
    fn set_run_value(value: &str) -> io::Result<()> {
        let key = open_run_key()?;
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
        let key = open_run_key()?;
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

    pub(crate) fn open_path(_path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            crate::i18n::t(crate::i18n::Key::CapabilitiesUnsupported),
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::open_path;
        use std::io::ErrorKind;
        use std::path::Path;

        #[test]
        fn open_path_is_unsupported() {
            assert_eq!(
                open_path(Path::new("logs"))
                    .expect_err("opening paths is unsupported")
                    .kind(),
                ErrorKind::Unsupported
            );
        }
    }
}
