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
        limina_ipc::connect_user(Path::new(limina_ipc::WINDOWS_USER_PIPE_PATH), &node).await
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
    use std::env;
    use std::io;
    use std::path::{Path, PathBuf};

    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "only tests resolve the Windows autostart path")
    )]
    pub(crate) fn path() -> Option<PathBuf> {
        env::var_os("APPDATA").map(|base| path_from(Path::new(&base)))
    }

    pub(crate) fn set(_enabled: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            crate::i18n::t(crate::i18n::Key::CapabilitiesUnsupported),
        ))
    }

    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "only tests resolve the Windows autostart path")
    )]
    fn path_from(base: &Path) -> PathBuf {
        base.join("Microsoft/Windows/Start Menu/Programs/Startup/limina-agent.lnk")
    }

    #[cfg(test)]
    mod tests {
        use super::{path, path_from, set};
        use std::io::ErrorKind;
        use std::path::PathBuf;

        #[test]
        fn autostart_path_is_below_the_startup_directory() {
            let base = PathBuf::from("appdata");
            assert_eq!(
                path_from(&base),
                base.join("Microsoft/Windows/Start Menu/Programs/Startup/limina-agent.lnk")
            );
            let _ = path();
        }

        #[test]
        fn autostart_is_unsupported() {
            assert_eq!(
                set(true).expect_err("autostart is unsupported").kind(),
                ErrorKind::Unsupported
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
