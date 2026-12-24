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
    FORWARD_ATTEMPTS, STATUS_FRAME, edge_cancel_payload, edge_payload, edge_position_payload,
    encode_frame, final_forward_attempt, hello_frame, layer_shell::VisualOverlay, parse_edge_side,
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

    /// Report the cursor's current along-edge coordinate while an edge push
    /// or dwell is waiting for the daemon. Uses the separate approach
    /// connection so the held Edge reply cannot block position updates.
    async fn edge_position(
        &self,
        output: i32,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> zbus::fdo::Result<()> {
        let side = parse_edge_side(&side).map_err(zbus::fdo::Error::InvalidArgs)?;
        let output = parse_output_id(output).map_err(zbus::fdo::Error::InvalidArgs)?;
        let _ = self
            .forward_on(
                &self.approach_control,
                edge_position_payload(output, side, x, y, width, height),
            )
            .await;
        Ok(())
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
    loaded_by_limina: bool,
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
            unload_effect: state.loaded_by_limina,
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
        "loaded_by_limina": state.loaded_by_limina,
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
    let loaded_by_limina = match object.get("loaded_by_limina") {
        Some(value) => value.as_bool()?,
        None => !object.get("was_loaded")?.as_bool()?,
    };
    Some(RecoveryState {
        original,
        config_changed: object.get("config_changed")?.as_bool()?,
        loaded_by_limina,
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
    loaded_by_limina: AtomicBool,
    config_changed: AtomicBool,
    written: AtomicBool,
}

impl KwinRecovery {
    fn new(path: Option<PathBuf>, original: Option<String>) -> Self {
        Self {
            path,
            original,
            loaded_by_limina: AtomicBool::new(false),
            config_changed: AtomicBool::new(false),
            written: AtomicBool::new(false),
        }
    }

    fn state(&self) -> RecoveryState {
        RecoveryState {
            original: self.original.clone(),
            config_changed: self.config_changed.load(Ordering::Acquire),
            loaded_by_limina: self.loaded_by_limina.load(Ordering::Acquire),
        }
    }

    fn mark_config_changed(&self) {
        self.config_changed.store(true, Ordering::Release);
    }

    fn ensure_written(&self) -> bool {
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

    /// Record that Limina is about to load the effect before the D-Bus call is
    /// made. If persisting fails, ownership is reverted and the load must not
    /// proceed without crash-recovery coverage.
    fn claim_ownership(&self) -> bool {
        let previous = self.loaded_by_limina.swap(true, Ordering::AcqRel);
        if self.ensure_written() {
            true
        } else {
            self.loaded_by_limina.store(previous, Ordering::Release);
            false
        }
    }

    fn set_loaded_by_limina(&self, loaded: bool) -> bool {
        self.loaded_by_limina.store(loaded, Ordering::Release);
        if self.written.load(Ordering::Acquire) {
            self.ensure_written()
        } else {
            true
        }
    }

    fn clear(&self) {
        if let Some(path) = self.path.as_deref()
            && self.written.swap(false, Ordering::AcqRel)
        {
            clear_recovery_state(path);
        }
    }
}

#[allow(async_fn_in_trait)]
trait KwinEffects {
    async fn is_loaded(&self) -> Result<bool, String>;
    async fn load(&self) -> Result<(), String>;
    async fn unload(&self) -> Result<(), String>;
    async fn reconfigure(&self) -> Result<(), String>;
}

impl KwinEffects for zbus::Proxy<'_> {
    async fn is_loaded(&self) -> Result<bool, String> {
        self.call("isEffectLoaded", &("hidecursor",))
            .await
            .map_err(|err| err.to_string())
    }

    async fn load(&self) -> Result<(), String> {
        let _: bool = self
            .call("loadEffect", &("hidecursor",))
            .await
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    async fn unload(&self) -> Result<(), String> {
        let _: () = self
            .call("unloadEffect", &("hidecursor",))
            .await
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    async fn reconfigure(&self) -> Result<(), String> {
        let _: () = self
            .call("reconfigureEffect", &("hidecursor",))
            .await
            .map_err(|err| err.to_string())?;
        Ok(())
    }
}

trait KwinConfig {
    fn write_setting(&self, value: Option<&str>) -> bool;
}

struct RealKwinConfig;

impl KwinConfig for RealKwinConfig {
    fn write_setting(&self, value: Option<&str>) -> bool {
        write_kwin_setting(value)
    }
}

async fn recover_stale_kwin_state_with<E: KwinEffects, C: KwinConfig>(
    effects: Option<&E>,
    config: &C,
    path: &Path,
) -> bool {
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
        restored &= config.write_setting(state.original.as_deref());
    }
    if let Some(effects) = effects {
        if plan.restore_setting && restored {
            match tokio::time::timeout(Duration::from_secs(1), effects.reconfigure()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    eprintln!("limina-bridge: KWin recovery reconfigure failed: {err}");
                    restored = false;
                }
                Err(_) => {
                    eprintln!("limina-bridge: KWin recovery reconfigure timed out");
                    restored = false;
                }
            }
        }
        if plan.unload_effect {
            let loaded =
                match tokio::time::timeout(Duration::from_secs(1), effects.is_loaded()).await {
                    Ok(Ok(loaded)) => Some(loaded),
                    Ok(Err(err)) => {
                        eprintln!("limina-bridge: KWin recovery could not query hidecursor: {err}");
                        None
                    }
                    Err(_) => {
                        eprintln!("limina-bridge: KWin recovery hidecursor query timed out");
                        None
                    }
                };
            match loaded {
                Some(false) => {}
                Some(true) => {
                    match tokio::time::timeout(Duration::from_secs(1), effects.unload()).await {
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
                None => restored = false,
            }
        }
    } else if plan.unload_effect {
        eprintln!("limina-bridge: KWin recovery proxy failed");
        restored = false;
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

async fn recover_stale_kwin_state(connection: &zbus::Connection, path: &Path) -> bool {
    let proxy = match zbus::Proxy::new(
        connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        Ok(proxy) => Some(proxy),
        Err(err) => {
            eprintln!("limina-bridge: KWin recovery proxy failed: {err}");
            None
        }
    };
    recover_stale_kwin_state_with(proxy.as_ref(), &RealKwinConfig, path).await
}

async fn shutdown_kwin_state<E: KwinEffects, C: KwinConfig>(
    effects: Option<&E>,
    config: &C,
    owned: &AtomicBool,
    recovery: &KwinRecovery,
    config_changed: bool,
    original: Option<&str>,
) -> bool {
    let mut clean = true;
    if owned.load(Ordering::SeqCst) {
        match effects {
            Some(effects) => {
                match tokio::time::timeout(Duration::from_secs(1), effects.unload()).await {
                    Ok(Ok(())) => {
                        owned.store(false, Ordering::SeqCst);
                        let _ = recovery.set_loaded_by_limina(false);
                    }
                    Ok(Err(err)) => {
                        eprintln!("limina-bridge: shutdown could not unload hidecursor: {err}");
                        clean = false;
                    }
                    Err(_) => {
                        eprintln!("limina-bridge: shutdown hidecursor unload timed out");
                        clean = false;
                    }
                }
            }
            None => {
                eprintln!("limina-bridge: shutdown without KWin effect proxy");
                clean = false;
            }
        }
    }
    if config_changed && !config.write_setting(original) {
        eprintln!("limina-bridge: shutdown could not restore KWin config");
        clean = false;
    }
    if clean {
        recovery.clear();
    } else {
        eprintln!("limina-bridge: keeping KWin recovery state after incomplete shutdown");
    }
    clean
}

pub async fn run(socket: PathBuf, bus_name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let connection = zbus::connection::Builder::session()?
        .name(bus_name)?
        .allow_name_replacements(false)
        .replace_existing_names(false)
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
    ));
    if !loaded && effect_original.is_some() && recovery_allowed {
        recovery.mark_config_changed();
        if recovery.ensure_written() {
            effect_config_changed = write_kwin_setting(Some("1"));
            if effect_config_changed
                && let Ok(proxy) = zbus::Proxy::new(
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
    let effect_owned = Arc::new(AtomicBool::new(false));
    let cursor_connection = connection.clone();
    let cursor_socket = socket.clone();
    let cursor_owned = effect_owned.clone();
    let cursor_recovery = recovery.clone();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut cursor_task = tokio::spawn(async move {
        cursor_visibility_loop(
            cursor_socket,
            cursor_connection,
            cursor_owned,
            cursor_recovery,
            shutdown_rx,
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
    let _ = shutdown_tx.send(true);
    match tokio::time::timeout(Duration::from_millis(1_500), &mut cursor_task).await {
        Ok(_) => {}
        Err(_) => {
            cursor_task.abort();
            let _ = cursor_task.await;
        }
    }
    if let Some(visual_overlay) = visual_overlay {
        visual_overlay.shutdown().await;
    }
    let shutdown_proxy = match zbus::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        Ok(proxy) => Some(proxy),
        Err(err) => {
            eprintln!("limina-bridge: shutdown KWin effect proxy failed: {err}");
            None
        }
    };
    let _ = shutdown_kwin_state(
        shutdown_proxy.as_ref(),
        &RealKwinConfig,
        &effect_owned,
        &recovery,
        effect_config_changed,
        effect_original.as_ref().and_then(|value| value.as_deref()),
    )
    .await;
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

async fn unload_owned_effect<E: KwinEffects>(
    effects: Option<&E>,
    owned: &AtomicBool,
    recovery: &KwinRecovery,
) -> Result<(), String> {
    if !owned.load(Ordering::SeqCst) {
        return Ok(());
    }
    let Some(effects) = effects else {
        return Err("KWin effect proxy unavailable".to_owned());
    };
    match tokio::time::timeout(Duration::from_secs(1), effects.unload()).await {
        Ok(Ok(())) => {
            owned.store(false, Ordering::SeqCst);
            let _ = recovery.set_loaded_by_limina(false);
            Ok(())
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err("hidecursor unload timed out".to_owned()),
    }
}

async fn cursor_visibility_loop(
    socket: PathBuf,
    connection: zbus::Connection,
    owned: Arc<AtomicBool>,
    recovery: Arc<KwinRecovery>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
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
        if *shutdown.borrow() {
            break;
        }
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
                if want_hidden {
                    if !hidden {
                        match tokio::time::timeout(
                            Duration::from_secs(1),
                            KwinEffects::is_loaded(&proxy),
                        )
                        .await
                        {
                            Ok(Ok(true)) => {
                                hidden = true;
                                reported_error = false;
                            }
                            Ok(Ok(false)) => {
                                if !recovery.claim_ownership() {
                                    if !reported_error {
                                        eprintln!(
                                            "limina-bridge: refusing to load hidecursor without a KWin recovery state file"
                                        );
                                        reported_error = true;
                                    }
                                } else {
                                    // Claim ownership before the D-Bus call so
                                    // shutdown or a crash can always unload a
                                    // load that was in flight when aborted.
                                    owned.store(true, Ordering::SeqCst);
                                    match tokio::time::timeout(
                                        Duration::from_secs(1),
                                        KwinEffects::load(&proxy),
                                    )
                                    .await
                                    {
                                        Ok(Ok(())) => {
                                            hidden = true;
                                            reported_error = false;
                                        }
                                        Ok(Err(err)) => {
                                            owned.store(false, Ordering::SeqCst);
                                            let _ = recovery.set_loaded_by_limina(false);
                                            if !reported_error {
                                                eprintln!(
                                                    "limina-bridge: cursor visibility failed: {err}"
                                                );
                                                reported_error = true;
                                            }
                                        }
                                        Err(_) => {
                                            // The load may still have landed.
                                            // Keep ownership and let unload or
                                            // crash recovery reconcile.
                                            hidden = true;
                                            if !reported_error {
                                                eprintln!(
                                                    "limina-bridge: cursor visibility timed out"
                                                );
                                                reported_error = true;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(Err(err)) => {
                                if !reported_error {
                                    eprintln!("limina-bridge: cursor effect query failed: {err}");
                                    reported_error = true;
                                }
                            }
                            Err(_) => {
                                if !reported_error {
                                    eprintln!("limina-bridge: cursor effect query timed out");
                                    reported_error = true;
                                }
                            }
                        }
                    }
                } else if hidden || owned.load(Ordering::SeqCst) {
                    if owned.load(Ordering::SeqCst) {
                        match unload_owned_effect(Some(&proxy), &owned, &recovery).await {
                            Ok(()) => {
                                hidden = false;
                                reported_error = false;
                            }
                            Err(err) => {
                                if !reported_error {
                                    eprintln!("limina-bridge: cursor visibility failed: {err}");
                                    reported_error = true;
                                }
                            }
                        }
                    } else {
                        hidden = false;
                    }
                }
            }
            None => {
                status_misses = status_misses.saturating_add(1);
                // A dead daemon must not leave the cursor hidden forever.
                if hidden && status_misses >= 2 {
                    if owned.load(Ordering::SeqCst) {
                        match unload_owned_effect(Some(&proxy), &owned, &recovery).await {
                            Ok(()) => {
                                hidden = false;
                                reported_error = false;
                            }
                            Err(err) => {
                                if !reported_error {
                                    eprintln!("limina-bridge: dead-daemon unload failed: {err}");
                                    reported_error = true;
                                }
                            }
                        }
                    } else {
                        hidden = false;
                    }
                }
            }
        }
        // Focus handoffs must unhide the target cursor well before a user
        // perceives the pointer as stuck. 500ms polling was visible as a
        // one-second freeze after crossing.
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeEffects {
        loaded: bool,
        query_fail: bool,
        unload_fail: bool,
        reconfigure_fail: bool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl KwinEffects for FakeEffects {
        async fn is_loaded(&self) -> Result<bool, String> {
            self.calls.lock().unwrap().push("is_loaded");
            if self.query_fail {
                Err("kwin restarting".to_owned())
            } else {
                Ok(self.loaded)
            }
        }

        async fn load(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("load");
            Ok(())
        }

        async fn unload(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("unload");
            if self.unload_fail {
                Err("unload failed".to_owned())
            } else {
                Ok(())
            }
        }

        async fn reconfigure(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("reconfigure");
            if self.reconfigure_fail {
                Err("reconfigure failed".to_owned())
            } else {
                Ok(())
            }
        }
    }

    struct FakeConfig {
        fail: bool,
        writes: Mutex<Vec<Option<String>>>,
    }

    impl FakeConfig {
        fn ok() -> Self {
            Self {
                fail: false,
                writes: Mutex::new(Vec::new()),
            }
        }

        fn failing() -> Self {
            Self {
                fail: true,
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    impl KwinConfig for FakeConfig {
        fn write_setting(&self, value: Option<&str>) -> bool {
            self.writes.lock().unwrap().push(value.map(str::to_owned));
            !self.fail
        }
    }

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
            loaded_by_limina: true,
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
    fn recovery_plan_only_unloads_effects_owned_by_limina() {
        let user_loaded = RecoveryState {
            original: Some("30".to_owned()),
            config_changed: true,
            loaded_by_limina: false,
        };
        assert_eq!(
            RecoveryPlan::for_state(&user_loaded),
            RecoveryPlan {
                restore_setting: true,
                unload_effect: false,
            }
        );
        let unset = RecoveryState {
            original: None,
            config_changed: true,
            loaded_by_limina: true,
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
        assert!(parsed.loaded_by_limina);
    }

    #[test]
    fn recovery_record_is_written_before_first_modification_and_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("limina").join("kwin-recovery.json");
        let recovery = KwinRecovery::new(Some(path.clone()), Some("30".to_owned()));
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
                loaded_by_limina: false,
            }
        );
        assert!(recovery.claim_ownership());
        let owned = read_recovery_state(&path)
            .expect("read")
            .expect("owned recovery state present");
        assert!(owned.loaded_by_limina);
        recovery.clear();
        assert!(!path.exists());

        let blocked = KwinRecovery::new(None, Some("30".to_owned()));
        assert!(!blocked.claim_ownership());
        assert!(!blocked.ensure_written());
    }

    #[tokio::test]
    async fn recovery_retains_file_on_query_or_unload_failure_and_clears_when_complete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kwin-recovery.json");
        let state = RecoveryState {
            original: Some("30".to_owned()),
            config_changed: false,
            loaded_by_limina: true,
        };
        write_recovery_state(&path, &state).expect("write state");

        let query_fail = FakeEffects {
            loaded: true,
            query_fail: true,
            ..FakeEffects::default()
        };
        let config = FakeConfig::ok();
        assert!(!recover_stale_kwin_state_with(Some(&query_fail), &config, &path).await);
        assert!(path.exists(), "query failure must retain recovery state");
        assert!(
            !query_fail.calls.lock().unwrap().contains(&"unload"),
            "unload must be skipped when the query fails"
        );

        let unload_fail = FakeEffects {
            loaded: true,
            unload_fail: true,
            ..FakeEffects::default()
        };
        assert!(!recover_stale_kwin_state_with(Some(&unload_fail), &config, &path).await);
        assert!(path.exists(), "unload failure must retain recovery state");
        assert!(unload_fail.calls.lock().unwrap().contains(&"unload"));

        let success = FakeEffects {
            loaded: true,
            ..FakeEffects::default()
        };
        assert!(recover_stale_kwin_state_with(Some(&success), &config, &path).await);
        assert!(!path.exists(), "successful recovery clears state");
        assert!(success.calls.lock().unwrap().contains(&"unload"));
    }

    #[tokio::test]
    async fn recovery_restores_config_without_unloading_user_effect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kwin-recovery.json");
        let state = RecoveryState {
            original: Some("15".to_owned()),
            config_changed: true,
            loaded_by_limina: false,
        };
        write_recovery_state(&path, &state).expect("write state");
        let effects = FakeEffects {
            loaded: true,
            ..FakeEffects::default()
        };
        let config = FakeConfig::ok();
        assert!(recover_stale_kwin_state_with(Some(&effects), &config, &path).await);
        assert!(!path.exists());
        assert_eq!(
            config.writes.lock().unwrap().as_slice(),
            &[Some("15".to_owned())]
        );
        assert!(
            !effects.calls.lock().unwrap().contains(&"is_loaded"),
            "user-owned effect must not be queried or unloaded"
        );
        assert_eq!(effects.calls.lock().unwrap().as_slice(), &["reconfigure"]);

        write_recovery_state(&path, &state).expect("rewrite state");
        let config = FakeConfig::failing();
        assert!(!recover_stale_kwin_state_with(None::<&FakeEffects>, &config, &path).await);
        assert!(
            path.exists(),
            "failed config restore must retain recovery state"
        );
    }

    #[tokio::test]
    async fn normal_shutdown_retains_state_until_unload_and_config_restore_succeed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kwin-recovery.json");
        let recovery = KwinRecovery::new(Some(path.clone()), Some("30".to_owned()));
        recovery.mark_config_changed();
        assert!(recovery.claim_ownership());
        assert!(path.exists());
        let owned = AtomicBool::new(true);

        let unload_fail = FakeEffects {
            unload_fail: true,
            ..FakeEffects::default()
        };
        assert!(
            !shutdown_kwin_state(
                Some(&unload_fail),
                &FakeConfig::ok(),
                &owned,
                &recovery,
                true,
                Some("30")
            )
            .await
        );
        assert!(path.exists(), "unload failure must retain recovery state");
        assert!(owned.load(Ordering::SeqCst));

        let config_fail = FakeConfig::failing();
        assert!(
            !shutdown_kwin_state(
                Some(&FakeEffects::default()),
                &config_fail,
                &owned,
                &recovery,
                true,
                Some("30")
            )
            .await
        );
        assert!(
            path.exists(),
            "config restore failure must retain recovery state"
        );
        assert!(!owned.load(Ordering::SeqCst));
        let state = read_recovery_state(&path).expect("read").expect("state");
        assert!(!state.loaded_by_limina);
        assert!(state.config_changed);

        let clean = FakeConfig::ok();
        assert!(
            shutdown_kwin_state(
                Some(&FakeEffects::default()),
                &clean,
                &owned,
                &recovery,
                true,
                Some("30")
            )
            .await
        );
        assert!(!path.exists(), "complete shutdown clears recovery state");
        assert_eq!(
            clean.writes.lock().unwrap().as_slice(),
            &[Some("30".to_owned())]
        );
    }

    #[test]
    fn invalid_recovery_file_is_rejected_without_panicking() {
        assert!(parse_recovery_state("not json").is_none());
        assert!(parse_recovery_state(r#"{"version":99}"#).is_none());
        assert!(
            parse_recovery_state(
                r#"{"version":1,"original":7,"config_changed":true,"loaded_by_limina":true}"#
            )
            .is_none()
        );
        let legacy = parse_recovery_state(
            r#"{"version":1,"original":"30","config_changed":true,"was_loaded":false}"#,
        )
        .expect("legacy state parses");
        assert!(legacy.loaded_by_limina);
    }
}
