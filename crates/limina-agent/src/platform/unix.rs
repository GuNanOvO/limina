pub(crate) mod control {
    use std::io;
    use std::path::Path;

    use limina_ipc::ControlClient;

    use crate::model::ControlBackend;

    const SYSTEM_CONTROL_SOCKET: &str = "/run/limina/control.sock";

    /// Connect to the daemon control socket and report whether it belongs to
    /// the system service or a portable per-user daemon.
    pub(crate) async fn connect(socket: &Path) -> io::Result<(ControlClient, ControlBackend)> {
        let client = limina_ipc::connect(socket).await?;
        Ok((client, control_backend_for_path(socket)))
    }

    pub(crate) fn control_backend_for_path(socket: &Path) -> ControlBackend {
        if socket == Path::new(SYSTEM_CONTROL_SOCKET) {
            ControlBackend::Service
        } else {
            ControlBackend::Portable
        }
    }

    #[cfg(test)]
    mod tests {
        use super::control_backend_for_path;
        use crate::model::ControlBackend;
        use std::path::Path;

        #[test]
        fn control_backend_matches_the_standard_service_socket() {
            assert_eq!(
                control_backend_for_path(Path::new("/run/limina/control.sock")),
                ControlBackend::Service
            );
            assert_eq!(
                control_backend_for_path(Path::new("/run/user/1000/limina/control.sock")),
                ControlBackend::Portable
            );
            assert_eq!(
                control_backend_for_path(Path::new("/tmp/limina/control.sock")),
                ControlBackend::Portable
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod shortcuts_inhibitor {
    use raw_window_handle::{
        HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
    };
    use wayland_backend::sys::client::{Backend, ObjectId};
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_seat, wl_surface},
    };
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    };
    use winit::window::{Window, WindowId};

    struct WaylandState;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
        fn event(
            _state: &mut Self,
            _proxy: &wl_registry::WlRegistry,
            _event: wl_registry::Event,
            _data: &GlobalListContents,
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    wayland_client::delegate_noop!(WaylandState: ignore wl_seat::WlSeat);
    wayland_client::delegate_noop!(WaylandState: ignore ZwpKeyboardShortcutsInhibitManagerV1);
    wayland_client::delegate_noop!(WaylandState: ignore ZwpKeyboardShortcutsInhibitorV1);

    struct ActiveInhibitor {
        connection: Connection,
        _queue: EventQueue<WaylandState>,
        _manager: ZwpKeyboardShortcutsInhibitManagerV1,
        _seat: wl_seat::WlSeat,
        _surface: wl_surface::WlSurface,
        inhibitor: ZwpKeyboardShortcutsInhibitorV1,
    }

    impl ActiveInhibitor {
        fn create(window: &Window) -> Result<Option<Self>, String> {
            let display_handle = window
                .display_handle()
                .map_err(|err| format!("window display handle: {err}"))?
                .as_raw();
            let RawDisplayHandle::Wayland(display_handle) = display_handle else {
                return Ok(None);
            };
            let window_handle = window
                .window_handle()
                .map_err(|err| format!("window handle: {err}"))?
                .as_raw();
            let RawWindowHandle::Wayland(window_handle) = window_handle else {
                return Ok(None);
            };
            // SAFETY: both handles belong to the live winit window, and the
            // guest backend does not close or own the foreign wl_display. The
            // inhibitor is released before the window is dropped.
            let backend =
                unsafe { Backend::from_foreign_display(display_handle.display.as_ptr().cast()) };
            let connection = Connection::from_backend(backend);
            let (globals, queue) = registry_queue_init::<WaylandState>(&connection)
                .map_err(|err| format!("wayland registry: {err}"))?;
            let qh = queue.handle();
            let manager: ZwpKeyboardShortcutsInhibitManagerV1 = globals
                .bind(&qh, 1..=1, ())
                .map_err(|err| format!("keyboard shortcuts inhibit manager: {err}"))?;
            let seat: wl_seat::WlSeat = globals
                .bind(&qh, 1..=1, ())
                .map_err(|err| format!("wayland seat: {err}"))?;
            // SAFETY: the wl_surface pointer comes from this live winit
            // window; ObjectId::from_ptr validates its interface. The proxy
            // is only used to issue the inhibit request while window lives.
            let surface_id = unsafe {
                ObjectId::from_ptr(
                    wl_surface::WlSurface::interface(),
                    window_handle.surface.as_ptr().cast(),
                )
            }
            .map_err(|_| "winit window surface is not a wl_surface".to_owned())?;
            let surface = wl_surface::WlSurface::from_id(&connection, surface_id)
                .map_err(|err| format!("winit wl_surface proxy: {err}"))?;
            let inhibitor = manager.inhibit_shortcuts(&surface, &seat, &qh, ());
            connection
                .flush()
                .map_err(|err| format!("Wayland shortcut inhibitor flush: {err}"))?;
            Ok(Some(Self {
                connection,
                _queue: queue,
                _manager: manager,
                _seat: seat,
                _surface: surface,
                inhibitor,
            }))
        }
    }

    /// Wayland keyboard-shortcuts inhibitor sharing winit's display/surface.
    pub(crate) struct ShortcutsInhibitor {
        active: Option<ActiveInhibitor>,
        target: Option<WindowId>,
        disabled: bool,
    }

    impl ShortcutsInhibitor {
        pub(crate) fn new() -> Self {
            Self {
                active: None,
                target: None,
                disabled: false,
            }
        }

        pub(crate) fn set_active(&mut self, window: &Window, active: bool) {
            if !active {
                self.release();
                return;
            }
            let window_id = window.id();
            if self.target != Some(window_id) {
                // Never keep an inhibitor bound to a different surface.
                self.release();
            }
            if self.active.is_some() || self.disabled {
                return;
            }
            match ActiveInhibitor::create(window) {
                Ok(Some(inhibitor)) => {
                    self.active = Some(inhibitor);
                    self.target = Some(window_id);
                }
                Ok(None) => {
                    self.disabled = true;
                }
                Err(err) => {
                    self.disabled = true;
                    tracing::warn!(%err, "Wayland keyboard shortcut inhibitor unavailable");
                }
            }
        }

        pub(crate) fn release(&mut self) {
            if let Some(active) = self.active.take() {
                active.inhibitor.destroy();
                let _ = active.connection.flush();
            }
            self.target = None;
        }
    }

    impl Drop for ShortcutsInhibitor {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(not(target_os = "linux"))]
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

pub(crate) mod paths {
    use std::env;
    use std::path::{Path, PathBuf};

    pub(crate) fn config_path() -> Option<PathBuf> {
        config_base().map(|base| config_path_from(&base))
    }

    pub(crate) fn log_candidates() -> Vec<PathBuf> {
        let temp = env::temp_dir().join("limina-agent.log");
        let preferred = preferred_log_path(
            env::var_os("LIMINA_AGENT_LOG").map(PathBuf::from),
            env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            env::var_os("HOME").map(PathBuf::from),
            temp.clone(),
        );
        let runtime = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        log_candidates_from(preferred, runtime, temp)
    }

    pub(super) fn config_base() -> Option<PathBuf> {
        config_base_from(
            env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            env::var_os("HOME").map(PathBuf::from),
        )
    }

    fn config_base_from(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
        xdg.or_else(|| home.map(|home| home.join(".config")))
    }

    fn config_path_from(base: &Path) -> PathBuf {
        base.join("limina/agent.json")
    }

    fn preferred_log_path(
        override_path: Option<PathBuf>,
        state_home: Option<PathBuf>,
        home: Option<PathBuf>,
        temp: PathBuf,
    ) -> PathBuf {
        override_path
            .or_else(|| {
                state_home
                    .or_else(|| home.map(|home| home.join(".local/state")))
                    .map(|base| base.join("limina/agent.log"))
            })
            .unwrap_or(temp)
    }

    fn log_candidates_from(
        preferred: PathBuf,
        runtime: Option<PathBuf>,
        temp: PathBuf,
    ) -> Vec<PathBuf> {
        let mut candidates = vec![preferred];
        if let Some(runtime) = runtime {
            candidates.push(runtime.join("limina-agent.log"));
        }
        candidates.push(temp);
        candidates
    }

    #[cfg(test)]
    mod tests {
        use super::{config_base_from, config_path_from, log_candidates_from, preferred_log_path};
        use std::path::PathBuf;

        #[test]
        fn config_base_prefers_xdg_config_home_over_home() {
            let xdg = PathBuf::from("xdg");
            let home = PathBuf::from("home");
            assert_eq!(
                config_base_from(Some(xdg.clone()), Some(home.clone())),
                Some(xdg)
            );
            assert_eq!(
                config_base_from(None, Some(home.clone())),
                Some(home.join(".config"))
            );
            assert_eq!(config_base_from(None, None), None);
        }

        #[test]
        fn config_path_is_below_the_xdg_config_base() {
            let base = PathBuf::from("config");
            assert_eq!(config_path_from(&base), base.join("limina/agent.json"));
        }

        #[test]
        fn preferred_log_path_keeps_the_original_fallback_order() {
            let override_path = PathBuf::from("custom/agent.log");
            let state = PathBuf::from("state");
            let home = PathBuf::from("home");
            let temp = PathBuf::from("tmp/limina-agent.log");
            assert_eq!(
                preferred_log_path(
                    Some(override_path.clone()),
                    Some(state.clone()),
                    Some(home.clone()),
                    temp.clone()
                ),
                override_path
            );
            assert_eq!(
                preferred_log_path(None, Some(state.clone()), Some(home.clone()), temp.clone()),
                state.join("limina/agent.log")
            );
            assert_eq!(
                preferred_log_path(None, None, Some(home.clone()), temp.clone()),
                home.join(".local/state/limina/agent.log")
            );
            assert_eq!(preferred_log_path(None, None, None, temp.clone()), temp);
        }

        #[test]
        fn log_candidates_keep_the_original_fallback_order() {
            let preferred = PathBuf::from("state/limina/agent.log");
            let runtime = PathBuf::from("runtime");
            let temp = PathBuf::from("tmp/limina-agent.log");
            assert_eq!(
                log_candidates_from(preferred.clone(), Some(runtime), temp.clone()),
                vec![
                    preferred.clone(),
                    PathBuf::from("runtime/limina-agent.log"),
                    temp.clone()
                ]
            );
            assert_eq!(
                log_candidates_from(preferred.clone(), None, temp.clone()),
                vec![preferred, temp]
            );
        }
    }
}

pub(crate) mod autostart {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub(crate) const AUTOSTART_ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Limina\nComment=Start the Limina tray, edge bridge, and session\nExec=/usr/bin/systemctl --user start limina-agent.service limina-bridge.service\nTerminal=false\nNoDisplay=true\n";

    pub(crate) fn path() -> Option<PathBuf> {
        super::paths::config_base().map(|base| path_from(&base))
    }

    pub(crate) fn set(enabled: bool) -> io::Result<()> {
        let path = path().ok_or_else(|| io::Error::other("no home directory"))?;
        set_at(&path, enabled)
    }

    pub(crate) fn is_enabled() -> io::Result<bool> {
        let path = path().ok_or_else(|| io::Error::other("no home directory"))?;
        if path.exists() {
            return Ok(true);
        }
        // Packages enable system/user units during setup. Treat that as an
        // active login-autostart state so the first launch adopts it instead
        // of showing a false "off" toggle.
        let system = Command::new("systemctl")
            .args(["is-enabled", "--quiet", "limina-system.service"])
            .status()
            .is_ok_and(|status| status.success());
        let user = Command::new("systemctl")
            .args([
                "--user",
                "is-enabled",
                "--quiet",
                "limina-agent.service",
                "limina-bridge.service",
            ])
            .status()
            .is_ok_and(|status| status.success());
        Ok(system && user)
    }

    fn path_from(base: &Path) -> PathBuf {
        base.join("autostart/limina.desktop")
    }

    fn set_at(path: &Path, enabled: bool) -> io::Result<()> {
        if enabled {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, AUTOSTART_ENTRY)?;
        } else if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{AUTOSTART_ENTRY, path_from, set_at};
        use std::fs;

        fn entry_pairs(entry: &str) -> Vec<(&str, &str)> {
            entry
                .lines()
                .skip(1)
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| line.split_once('=').expect("desktop entry line has a key"))
                .collect()
        }

        #[test]
        fn autostart_entry_is_a_valid_desktop_neutral_xdg_entry() {
            assert_eq!(AUTOSTART_ENTRY.lines().next(), Some("[Desktop Entry]"));
            let pairs = entry_pairs(AUTOSTART_ENTRY);
            assert!(
                !pairs
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case("OnlyShowIn")),
                "autostart entry must not restrict itself to one desktop"
            );
            assert!(
                !pairs.iter().any(|(key, _)| key.starts_with("X-KDE-")),
                "autostart entry must not carry KDE-only ordering keys"
            );
            let value = |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| *value)
            };
            assert_eq!(value("Type"), Some("Application"));
            assert!(value("Name").is_some_and(|name| !name.is_empty()));
            assert!(value("Exec").is_some_and(|exec| !exec.is_empty()));
        }

        #[test]
        fn autostart_toggle_writes_and_removes_the_desktop_entry() {
            let dir = tempfile::tempdir().expect("temporary autostart base");
            let path = path_from(dir.path());
            set_at(&path, true).expect("write autostart entry");
            assert_eq!(
                fs::read_to_string(&path).expect("read autostart entry"),
                AUTOSTART_ENTRY
            );
            set_at(&path, true).expect("rewrite autostart entry");
            set_at(&path, false).expect("remove autostart entry");
            assert!(!path.exists());
            set_at(&path, false).expect("disabling an absent entry is fine");
        }
    }
}

pub(crate) mod shutdown {
    use std::io;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::Duration;

    pub(crate) fn suspend_control(socket: &Path) {
        let _ = send(socket, b"{\"cmd\":\"suspend\"}\n", Duration::from_secs(1));
    }

    pub(crate) async fn watch(socket: PathBuf) {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            return;
        };
        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            return;
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        suspend_control(&socket);
        std::process::exit(0);
    }

    fn send(socket: &Path, command: &[u8], timeout: Duration) -> io::Result<()> {
        let mut client = limina_ipc::BlockingControlClient::connect_with_timeout(socket, timeout)?;
        let hello = client.handshake(env!("CARGO_PKG_VERSION"))?;
        if !hello.ok {
            return Err(io::Error::other(hello.message));
        }
        let command = std::str::from_utf8(command)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        client.write_line(command.trim_end_matches('\n'))?;
        let mut reply = String::new();
        let _ = client.read_line(&mut reply)?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::suspend_control;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::path::Path;

        fn capture(command: fn(&Path), expected: &str) {
            let dir = tempfile::tempdir().expect("temporary socket directory");
            let socket = dir.path().join("control.sock");
            let listener = UnixListener::bind(&socket).expect("bind control socket");
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept control client");
                let mut reader = BufReader::new(stream.try_clone().expect("clone control stream"));
                let mut request = String::new();
                reader.read_line(&mut request).expect("read hello request");
                let hello: serde_json::Value =
                    serde_json::from_str(request.trim()).expect("decode hello");
                assert_eq!(hello["cmd"], "hello");
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"hello\"}\n")
                    .expect("write hello reply");
                request.clear();
                reader
                    .read_line(&mut request)
                    .expect("read control request");
                stream
                    .write_all(b"{\"ok\":true}\n")
                    .expect("write control reply");
                request
            });
            command(&socket);
            assert_eq!(server.join().expect("control server"), expected);
        }

        #[test]
        fn suspend_control_sends_the_suspend_command() {
            capture(suspend_control, "{\"cmd\":\"suspend\"}\n");
        }
    }
}

pub(crate) mod setup {
    pub(crate) use crate::platform::SetupError;

    use std::path::Path;
    use tokio::process::Command;

    const SETUP: &str = "/usr/bin/limina-setup";
    const ASKPASS: &str = "/usr/lib/limina/limina-askpass";

    pub(crate) async fn run() -> Result<String, SetupError> {
        let mut failures = Vec::new();

        // Prefer sudo's native askpass integration; pkexec is a fallback for
        // systems without a working sudo askpass or without sudo rights.
        if Path::new("/usr/bin/sudo").exists() {
            let output = Command::new("/usr/bin/sudo")
                .arg("-A")
                .env("SUDO_ASKPASS", ASKPASS)
                .env("SUDO_ASKPASS_REQUIRE", "force")
                .arg(SETUP)
                .output()
                .await;
            match output {
                Ok(output) if output.status.success() => {
                    let message = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    tracing::info!(%message, "sudo setup completed");
                    return Ok(message);
                }
                Ok(output) => {
                    let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    tracing::warn!(%error, "sudo setup failed");
                    failures.push(SetupError::SudoFailed(error));
                }
                Err(err) => {
                    tracing::warn!(%err, "could not launch sudo askpass");
                    failures.push(SetupError::SudoFailed(err.to_string()));
                }
            }
        }

        if Path::new("/usr/bin/pkexec").exists() {
            let output = Command::new("/usr/bin/pkexec").arg(SETUP).output().await;
            match output {
                Ok(output) if output.status.success() => {
                    let message = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    tracing::info!(%message, "pkexec setup completed");
                    return Ok(message);
                }
                Ok(output) => {
                    let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    tracing::warn!(%error, "pkexec setup failed");
                    failures.push(SetupError::PkexecFailed(error));
                }
                Err(err) => {
                    tracing::warn!(%err, "could not launch pkexec");
                    failures.push(SetupError::PkexecFailed(err.to_string()));
                }
            }
        }

        failure_result(failures)
    }

    fn failure_result(mut failures: Vec<SetupError>) -> Result<String, SetupError> {
        if failures.len() > 1 {
            return Err(SetupError::Multiple(failures));
        }
        Err(failures.pop().unwrap_or(SetupError::HelperMissing))
    }

    #[cfg(test)]
    mod tests {
        use super::{SetupError, failure_result};

        #[test]
        fn multiple_failures_are_kept_in_order() {
            assert_eq!(
                failure_result(vec![
                    SetupError::SudoFailed("sudo denied".to_owned()),
                    SetupError::PkexecFailed("pkexec denied".to_owned()),
                ]),
                Err(SetupError::Multiple(vec![
                    SetupError::SudoFailed("sudo denied".to_owned()),
                    SetupError::PkexecFailed("pkexec denied".to_owned()),
                ]))
            );
        }

        #[test]
        fn empty_failures_report_the_missing_helper() {
            assert_eq!(failure_result(Vec::new()), Err(SetupError::HelperMissing));
        }
    }
}

pub(crate) mod service {
    use std::io;
    use std::path::Path;
    use std::process::Command;

    pub(crate) fn stop_bridge() -> io::Result<()> {
        Command::new("systemctl")
            .args(["--user", "stop", "limina-bridge.service"])
            .status()
            .map(|_| ())
    }

    /// Toggle boot-time startup for the system daemon/helper and the user
    /// tray/bridge. System-unit changes use the same sudo/pkexec setup
    /// mechanism as first-run configuration; no UAC-style prompt is involved
    /// in an ordinary quit.
    pub(crate) fn set_startup(enabled: bool) -> io::Result<()> {
        const SETUP: &str = "/usr/bin/limina-setup";
        const ASKPASS: &str = "/usr/lib/limina/limina-askpass";
        if !Path::new(SETUP).is_file() {
            return Ok(());
        }
        let mode = if enabled { "on" } else { "off" };
        let mut failures = Vec::new();
        if Path::new("/usr/bin/sudo").is_file() {
            let output = Command::new("/usr/bin/sudo")
                .arg("-A")
                .env("SUDO_ASKPASS", ASKPASS)
                .env("SUDO_ASKPASS_REQUIRE", "force")
                .args([SETUP, "--autostart", mode])
                .output();
            match output {
                Ok(output) if output.status.success() => return Ok(()),
                Ok(output) => {
                    failures.push(String::from_utf8_lossy(&output.stderr).trim().to_owned())
                }
                Err(err) => failures.push(err.to_string()),
            }
        }
        if Path::new("/usr/bin/pkexec").is_file() {
            let output = Command::new("/usr/bin/pkexec")
                .args([SETUP, "--autostart", mode])
                .output();
            match output {
                Ok(output) if output.status.success() => return Ok(()),
                Ok(output) => {
                    failures.push(String::from_utf8_lossy(&output.stderr).trim().to_owned())
                }
                Err(err) => failures.push(err.to_string()),
            }
        }
        if failures.is_empty() {
            failures.push("sudo and pkexec are unavailable".to_owned());
        }
        Err(io::Error::other(failures.join("; ")))
    }
}

pub(crate) mod diagnostics {
    use std::io;
    use std::path::Path;
    use std::process::Command;

    pub(crate) fn open_path(path: &Path) -> io::Result<()> {
        Command::new("xdg-open").arg(path).spawn().map(|_| ())
    }
}

pub(crate) fn start_portable_node() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        crate::platform::ActionError::PortableUnsupported.code(),
    ))
}
