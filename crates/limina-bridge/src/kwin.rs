//! KWin bridge: a session-bus D-Bus interface plus cursor visibility control.
//! The bridge forwards cursor hints only. It has no input device access and
//! cannot grant focus.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use limina_ipc::{Reply, Status};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::{
    FORWARD_ATTEMPTS, STATUS_FRAME, edge_cancel_payload, edge_payload, encode_frame,
    final_forward_attempt, hello_frame, layer_shell::VisualOverlay, parse_edge_side,
    parse_output_id, parse_reply, parse_screens_json, screens_payload,
};

fn should_start_visual_overlay(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    wayland_socket: Option<&str>,
) -> bool {
    let has_wayland_socket = [wayland_display, wayland_socket]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty());
    has_wayland_socket && !session_type.is_some_and(|value| value.eq_ignore_ascii_case("x11"))
}

#[derive(Clone)]
struct Bridge {
    socket: Arc<PathBuf>,
    control: Arc<Mutex<Option<BufReader<UnixStream>>>>,
    screens_control: Arc<Mutex<Option<BufReader<UnixStream>>>>,
    approach_control: Arc<Mutex<Option<BufReader<UnixStream>>>>,
}

#[zbus::interface(name = "org.limina.Bridge")]
impl Bridge {
    /// Report an outer-edge cursor hint. `side` is left/right/top/bottom.
    /// The output id is `i32` on purpose: KWin's `callDBus` marshals a JS
    /// number as an `int`, and refusing that for a `q`/ushort parameter makes
    /// every real edge report fail while synthetic `qdbus` calls still work.
    /// The D-Bus session is per-user and the control socket already accepts
    /// that same user, so the bridge does not pretend to be a security
    /// boundary. It only forwards hints; the daemon still owns focus policy.
    async fn edge(
        &self,
        output: i32,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> zbus::fdo::Result<bool> {
        let side = parse_edge_side(&side).map_err(zbus::fdo::Error::InvalidArgs)?;
        let output = parse_output_id(output).map_err(zbus::fdo::Error::InvalidArgs)?;
        let reply = self
            .forward_on(
                &self.control,
                edge_payload(output, side, x, y, width, height),
            )
            .await;
        Ok(reply.is_some_and(|reply| reply.ok))
    }

    async fn screens(&self, json: String) -> zbus::fdo::Result<bool> {
        let outputs = parse_screens_json(&json).map_err(zbus::fdo::Error::InvalidArgs)?;
        let reply = self
            .forward_on(&self.screens_control, screens_payload(outputs))
            .await;
        Ok(reply.is_some_and(|reply| reply.ok))
    }

    async fn approach(&self) -> zbus::fdo::Result<()> {
        let _ = self
            .forward_on(&self.approach_control, json!({ "cmd": "edge_prepare" }))
            .await;
        Ok(())
    }

    async fn leave(&self) -> zbus::fdo::Result<()> {
        let _ = self.forward_on(&self.control, edge_cancel_payload()).await;
        Ok(())
    }

    async fn hello(&self) -> String {
        eprintln!("limina-bridge: KWin bridge connected");
        "limina-bridge".to_owned()
    }
}

async fn handshake(stream: &mut BufReader<UnixStream>) -> std::io::Result<()> {
    let hello =
        hello_frame().map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    stream.get_mut().write_all(&hello).await?;
    let mut reply = String::new();
    if stream.read_line(&mut reply).await? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed during handshake",
        ));
    }
    let reply = parse_reply(&reply).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid handshake reply")
    })?;
    if !reply.ok {
        return Err(std::io::Error::other(format!(
            "daemon rejected handshake: {}",
            reply.message
        )));
    }
    Ok(())
}

impl Bridge {
    async fn forward_on(
        &self,
        control: &Arc<Mutex<Option<BufReader<UnixStream>>>>,
        payload: serde_json::Value,
    ) -> Option<Reply> {
        let line = match encode_frame(&payload) {
            Ok(line) => line,
            Err(err) => {
                eprintln!("limina-bridge: encode failed: {err}");
                return None;
            }
        };
        // Keep one long-lived control connection. Opening a fresh Unix socket
        // for every edge hint adds a connect/accept round trip directly to the
        // handoff latency.
        let mut control = control.lock().await;
        for attempt in 0..FORWARD_ATTEMPTS {
            let final_attempt = final_forward_attempt(attempt);
            if control.is_none() {
                let connected = tokio::time::timeout(Duration::from_millis(1_500), async {
                    let stream = UnixStream::connect(self.socket.as_path()).await?;
                    let mut reader = BufReader::new(stream);
                    handshake(&mut reader).await?;
                    Ok::<_, std::io::Error>(reader)
                })
                .await;
                match connected {
                    Ok(Ok(reader)) => *control = Some(reader),
                    Ok(Err(err)) => {
                        if final_attempt {
                            eprintln!("limina-bridge: control socket unavailable: {err}");
                        }
                        continue;
                    }
                    Err(_) => {
                        if final_attempt {
                            eprintln!("limina-bridge: control handshake timed out");
                        }
                        continue;
                    }
                }
            }
            let Some(stream) = control.as_mut() else {
                continue;
            };
            let result = tokio::time::timeout(Duration::from_millis(1_500), async {
                stream.get_mut().write_all(&line).await?;
                // Drain the one JSON reply. Keeping a persistent connection
                // without reading would eventually fill the daemon's socket
                // buffer and stall later edge hints.
                let mut reply = String::new();
                let n = stream.read_line(&mut reply).await?;
                if n == 0 {
                    return Err(std::io::Error::other("daemon closed the connection"));
                }
                Ok::<String, std::io::Error>(reply)
            })
            .await;
            match result {
                Ok(Ok(reply)) => return parse_reply(&reply),
                Ok(Err(err)) => {
                    if final_attempt {
                        eprintln!("limina-bridge: forward failed: {err}");
                    }
                    *control = None;
                }
                Err(_) => {
                    if final_attempt {
                        eprintln!("limina-bridge: forward timed out");
                    }
                    *control = None;
                }
            }
        }
        None
    }
}

const RECOVERY_STATE_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryState {
    original: Option<String>,
    config_changed: bool,
    was_loaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecoveryPlan {
    restore_setting: bool,
    unload_effect: bool,
}

impl RecoveryPlan {
    fn for_state(state: &RecoveryState) -> Self {
        Self {
            restore_setting: state.config_changed,
            unload_effect: !state.was_loaded,
        }
    }
}

fn recovery_state_path() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    if runtime_dir.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(runtime_dir)
            .join("limina")
            .join("kwin-recovery.json"),
    )
}

fn recovery_state_json(state: &RecoveryState) -> Vec<u8> {
    json!({
        "version": RECOVERY_STATE_VERSION,
        "original": state.original.as_deref(),
        "config_changed": state.config_changed,
        "was_loaded": state.was_loaded,
    })
    .to_string()
    .into_bytes()
}

fn parse_recovery_state(text: &str) -> Option<RecoveryState> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    if object.get("version")?.as_u64()? != RECOVERY_STATE_VERSION {
        return None;
    }
    let original = match object.get("original")? {
        serde_json::Value::Null => None,
        serde_json::Value::String(value) => Some(value.clone()),
        _ => return None,
    };
    Some(RecoveryState {
        original,
        config_changed: object.get("config_changed")?.as_bool()?,
        was_loaded: object.get("was_loaded")?.as_bool()?,
    })
}

fn write_recovery_state(path: &Path, state: &RecoveryState) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, recovery_state_json(state))?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

fn read_recovery_state(path: &Path) -> io::Result<Option<RecoveryState>> {
    match fs::read_to_string(path) {
        Ok(text) => parse_recovery_state(&text).map(Some).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid KWin recovery state file",
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn clear_recovery_state(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => eprintln!(
            "limina-bridge: could not remove KWin recovery state {}: {err}",
            path.display()
        ),
    }
}

/// Recovery record written before KWin configuration or the hidecursor effect
/// is touched. A crash leaves it behind so the next run can roll back kwinrc
/// and unload an effect Limina loaded before the user ever saw it.
struct KwinRecovery {
    path: Option<PathBuf>,
    original: Option<String>,
    was_loaded: bool,
    config_changed: AtomicBool,
    written: AtomicBool,
}

impl KwinRecovery {
    fn new(path: Option<PathBuf>, original: Option<String>, was_loaded: bool) -> Self {
        Self {
            path,
            original,
            was_loaded,
            config_changed: AtomicBool::new(false),
            written: AtomicBool::new(false),
        }
    }

    fn state(&self) -> RecoveryState {
        RecoveryState {
            original: self.original.clone(),
            config_changed: self.config_changed.load(Ordering::Acquire),
            was_loaded: self.was_loaded,
        }
    }

    fn mark_config_changed(&self) {
        self.config_changed.store(true, Ordering::Release);
    }

    fn ensure_written(&self) -> bool {
        if self.written.load(Ordering::Acquire) {
            return true;
        }
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        match write_recovery_state(path, &self.state()) {
            Ok(()) => {
                self.written.store(true, Ordering::Release);
                true
            }
            Err(err) => {
                eprintln!(
                    "limina-bridge: could not write KWin recovery state {}: {err}",
                    path.display()
                );
                false
            }
        }
    }

    fn clear(&self) {
        if let Some(path) = self.path.as_deref() {
            if self.written.swap(false, Ordering::AcqRel) {
                clear_recovery_state(path);
            }
        }
    }
}

async fn recover_stale_kwin_state(connection: &zbus::Connection, path: &Path) -> bool {
    let state = match read_recovery_state(path) {
        Ok(Some(state)) => state,
        Ok(None) => return true,
        Err(err) => {
            eprintln!(
                "limina-bridge: removing unreadable KWin recovery state {}: {err}",
                path.display()
            );
            clear_recovery_state(path);
            return true;
        }
    };
    let plan = RecoveryPlan::for_state(&state);
    let mut restored = true;
    if plan.restore_setting {
        restored &= write_kwin_setting(state.original.as_deref());
    }
    match zbus::Proxy::new(
        connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        Ok(proxy) => {
            if plan.restore_setting && restored {
                let reconfigure = async {
                    let call: zbus::Result<()> =
                        proxy.call("reconfigureEffect", &("hidecursor",)).await;
                    let _ = call;
                };
                let _ = tokio::time::timeout(Duration::from_secs(1), reconfigure).await;
            }
            if plan.unload_effect {
                let loaded: bool = proxy
                    .call("isEffectLoaded", &("hidecursor",))
                    .await
                    .unwrap_or(false);
                if loaded {
                    let unload = set_cursor_hidden(&proxy, false);
                    match tokio::time::timeout(Duration::from_secs(1), unload).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            eprintln!(
                                "limina-bridge: KWin recovery could not unload hidecursor: {err}"
                            );
                            restored = false;
                        }
                        Err(_) => {
                            eprintln!("limina-bridge: KWin recovery hidecursor unload timed out");
                            restored = false;
                        }
                    }
                }
            }
        }
        Err(err) => {
            if plan.unload_effect {
                eprintln!("limina-bridge: KWin recovery proxy failed: {err}");
                restored = false;
            }
        }
    }
    if restored {
        clear_recovery_state(path);
        true
    } else {
        eprintln!(
            "limina-bridge: KWin recovery incomplete; keeping {} for the next launch",
            path.display()
        );
        false
    }
}

pub async fn run(socket: PathBuf, bus_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let connection = zbus::connection::Builder::session()?
        .name(bus_name)?
        .serve_at(
            "/org/limina/Bridge",
            Bridge {
                socket: Arc::new(socket.clone()),
                control: Arc::new(Mutex::new(None)),
                screens_control: Arc::new(Mutex::new(None)),
                approach_control: Arc::new(Mutex::new(None)),
            },
        )?
        .build()
        .await?;
    println!(
        "limina-bridge: {} on org.limina.Bridge -> {}",
        connection
            .unique_name()
            .map(|n| n.to_string())
            .unwrap_or_default(),
        socket.display()
    );
    let recovery_path = recovery_state_path();
    let mut recovery_allowed = true;
    if let Some(path) = recovery_path.as_deref() {
        recovery_allowed = recover_stale_kwin_state(&connection, path).await;
    }
    // KWin's hidecursor effect only starts its inactivity timer when the
    // configured duration is positive. Set a short duration while Limina owns
    // the hide path, then restore the user's original value on shutdown.
    let effect_original = kwin_setting();
    let mut effect_config_changed = false;
    let loaded = if let Ok(proxy) = zbus::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        proxy
            .call("isEffectLoaded", &("hidecursor",))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    let recovery = Arc::new(KwinRecovery::new(
        if recovery_allowed {
            recovery_path.clone()
        } else {
            None
        },
        effect_original.clone().flatten(),
        loaded,
    ));
    if !loaded && effect_original.is_some() && recovery_allowed {
        recovery.mark_config_changed();
        if recovery.ensure_written() {
            effect_config_changed = write_kwin_setting(Some("1"));
            if effect_config_changed {
                if let Ok(proxy) = zbus::Proxy::new(
                    &connection,
                    "org.kde.KWin",
                    "/Effects",
                    "org.kde.kwin.Effects",
                )
                .await
                {
                    let _: Result<(), _> = proxy.call("reconfigureEffect", &("hidecursor",)).await;
                }
            }
        }
    }
    let effect_owned = Arc::new(AtomicBool::new(false));
    let cursor_connection = connection.clone();
    let cursor_socket = socket.clone();
    let cursor_owned = effect_owned.clone();
    let cursor_recovery = recovery.clone();
    let cursor_task = tokio::spawn(async move {
        cursor_visibility_loop(
            cursor_socket,
            cursor_connection,
            cursor_owned,
            cursor_recovery,
        )
        .await;
    });
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let wayland_socket = std::env::var("WAYLAND_SOCKET").ok();
    let visual_overlay = should_start_visual_overlay(
        session_type.as_deref(),
        wayland_display.as_deref(),
        wayland_socket.as_deref(),
    )
    .then(|| VisualOverlay::spawn(socket.clone()));
    let signal_result = async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = signal(SignalKind::terminate())?;
            tokio::select! {
                result = tokio::signal::ctrl_c() => result,
                _ = terminate.recv() => Ok(()),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await
        }
    }
    .await;
    cursor_task.abort();
    let _ = cursor_task.await;
    if let Some(visual_overlay) = visual_overlay {
        visual_overlay.shutdown().await;
    }
    if effect_owned.swap(false, Ordering::SeqCst) {
        if let Ok(proxy) = zbus::Proxy::new(
            &connection,
            "org.kde.KWin",
            "/Effects",
            "org.kde.kwin.Effects",
        )
        .await
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), set_cursor_hidden(&proxy, false))
                .await;
        }
    }
    if effect_config_changed {
        let _ = write_kwin_setting(effect_original.as_ref().and_then(|value| value.as_deref()));
    }
    recovery.clear();
    signal_result?;
    Ok(())
}

async fn read_status(
    socket: &PathBuf,
    connection: &mut Option<BufReader<UnixStream>>,
) -> Option<Status> {
    let result = tokio::time::timeout(Duration::from_millis(100), async {
        if connection.is_none() {
            let stream = UnixStream::connect(socket).await.ok()?;
            let mut reader = BufReader::new(stream);
            handshake(&mut reader).await.ok()?;
            *connection = Some(reader);
        }
        let stream = connection.as_mut()?;
        stream.get_mut().write_all(STATUS_FRAME).await.ok()?;
        let mut line = String::new();
        if stream.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        parse_reply(&line)?.status
    })
    .await;
    match result {
        Ok(status) => {
            if status.is_none() {
                *connection = None;
            }
            status
        }
        Err(_) => {
            *connection = None;
            None
        }
    }
}

fn kwin_setting() -> Option<Option<String>> {
    let output = std::process::Command::new("kreadconfig6")
        .args([
            "--file",
            "kwinrc",
            "--group",
            "Effect-hidecursor",
            "--key",
            "InactivityDuration",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Some((!value.is_empty()).then_some(value))
}

fn write_kwin_setting(value: Option<&str>) -> bool {
    let mut command = std::process::Command::new("kwriteconfig6");
    command.args([
        "--file",
        "kwinrc",
        "--group",
        "Effect-hidecursor",
        "--key",
        "InactivityDuration",
    ]);
    match value {
        Some(value) => {
            command.arg(value);
        }
        None => {
            command.arg("--delete");
        }
    }
    command.status().is_ok_and(|status| status.success())
}

async fn set_cursor_hidden(proxy: &zbus::Proxy<'_>, hidden: bool) -> zbus::Result<()> {
    if hidden {
        let _: bool = proxy.call("loadEffect", &("hidecursor",)).await?;
    } else {
        let _: () = proxy.call("unloadEffect", &("hidecursor",)).await?;
    }
    Ok(())
}

async fn cursor_visibility_loop(
    socket: PathBuf,
    connection: zbus::Connection,
    owned: Arc<AtomicBool>,
    recovery: Arc<KwinRecovery>,
) {
    let proxy = match zbus::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("limina-bridge: cursor effect proxy failed: {err}");
            return;
        }
    };
    let mut hidden = false;
    let mut reported_error = false;
    let mut status_misses = 0u8;
    let mut remote_since: Option<Instant> = None;
    let mut status_connection: Option<BufReader<UnixStream>> = None;
    loop {
        match read_status(&socket, &mut status_connection).await {
            Some(status) => {
                status_misses = 0;
                let remote = status.enabled && status.peer.is_some();
                let want_hidden = if remote {
                    remote_since.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_millis(300)
                } else {
                    remote_since = None;
                    false
                };
                if want_hidden != hidden {
                    if want_hidden {
                        let already: bool = proxy
                            .call("isEffectLoaded", &("hidecursor",))
                            .await
                            .unwrap_or(false);
                        if already {
                            hidden = true;
                        } else if !recovery.ensure_written() {
                            if !reported_error {
                                eprintln!(
                                    "limina-bridge: refusing to load hidecursor without a KWin recovery state file"
                                );
                                reported_error = true;
                            }
                        } else {
                            match tokio::time::timeout(
                                Duration::from_secs(1),
                                set_cursor_hidden(&proxy, true),
                            )
                            .await
                            {
                                Ok(Ok(())) => {
                                    owned.store(true, Ordering::SeqCst);
                                    hidden = true;
                                    reported_error = false;
                                }
                                Ok(Err(err)) => {
                                    if !reported_error {
                                        eprintln!("limina-bridge: cursor visibility failed: {err}");
                                        reported_error = true;
                                    }
                                }
                                Err(_) => {
                                    if !reported_error {
                                        eprintln!("limina-bridge: cursor visibility timed out");
                                        reported_error = true;
                                    }
                                }
                            }
                        }
                    } else {
                        if owned.swap(false, Ordering::SeqCst) {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(1),
                                set_cursor_hidden(&proxy, false),
                            )
                            .await;
                        }
                        hidden = false;
                    }
                }
            }
            None => {
                status_misses = status_misses.saturating_add(1);
                // A dead daemon must not leave the cursor hidden forever.
                if hidden && status_misses >= 2 && owned.swap(false, Ordering::SeqCst) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        set_cursor_hidden(&proxy, false),
                    )
                    .await;
                    hidden = false;
                }
            }
        }
        // Focus handoffs must unhide the target cursor well before a user
        // perceives the pointer as stuck. 500ms polling was visible as a
        // one-second freeze after crossing.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_overlay_starts_only_with_a_wayland_display() {
        assert!(should_start_visual_overlay(
            Some("wayland"),
            Some("wayland-0"),
            None
        ));
        assert!(should_start_visual_overlay(None, None, Some("3")));
        assert!(!should_start_visual_overlay(Some("wayland"), None, None));
        assert!(!should_start_visual_overlay(
            Some("wayland"),
            Some(""),
            None
        ));
        assert!(!should_start_visual_overlay(
            Some("x11"),
            Some("wayland-0"),
            None
        ));
    }

    #[test]
    fn recovery_state_round_trips_and_is_removed_after_normal_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("limina").join("kwin-recovery.json");
        let state = RecoveryState {
            original: Some("10".to_owned()),
            config_changed: true,
            was_loaded: false,
        };
        write_recovery_state(&path, &state).expect("write recovery state");
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(
            read_recovery_state(&path).expect("read recovery state"),
            Some(state.clone())
        );
        let plan = RecoveryPlan::for_state(&state);
        assert!(plan.restore_setting);
        assert!(plan.unload_effect);

        clear_recovery_state(&path);
        assert_eq!(read_recovery_state(&path).expect("absent state"), None);
    }

    #[test]
    fn recovery_plan_preserves_user_loaded_effect_and_handles_unset_setting() {
        let loaded = RecoveryState {
            original: Some("30".to_owned()),
            config_changed: true,
            was_loaded: true,
        };
        assert_eq!(
            RecoveryPlan::for_state(&loaded),
            RecoveryPlan {
                restore_setting: true,
                unload_effect: false,
            }
        );
        let unset = RecoveryState {
            original: None,
            config_changed: true,
            was_loaded: false,
        };
        assert_eq!(
            RecoveryPlan::for_state(&unset),
            RecoveryPlan {
                restore_setting: true,
                unload_effect: true,
            }
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kwin-recovery.json");
        write_recovery_state(&path, &unset).expect("write");
        let parsed = read_recovery_state(&path).expect("read").expect("state");
        assert_eq!(parsed.original, None);
        assert!(parsed.config_changed);
        assert!(!parsed.was_loaded);
    }

    #[test]
    fn recovery_record_is_written_before_first_modification_and_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("limina").join("kwin-recovery.json");
        let recovery = KwinRecovery::new(Some(path.clone()), Some("30".to_owned()), false);
        recovery.mark_config_changed();
        assert!(recovery.ensure_written());
        let state = read_recovery_state(&path)
            .expect("read")
            .expect("recovery state present");
        assert_eq!(
            state,
            RecoveryState {
                original: Some("30".to_owned()),
                config_changed: true,
                was_loaded: false,
            }
        );
        recovery.clear();
        assert!(!path.exists());

        let blocked = KwinRecovery::new(None, Some("30".to_owned()), false);
        assert!(!blocked.ensure_written());
    }

    #[test]
    fn invalid_recovery_file_is_rejected_without_panicking() {
        assert!(parse_recovery_state("not json").is_none());
        assert!(parse_recovery_state(r#"{"version":99}"#).is_none());
        assert!(
            parse_recovery_state(
                r#"{"version":1,"original":7,"config_changed":true,"was_loaded":false}"#
            )
            .is_none()
        );
    }
}
