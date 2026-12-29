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
    FORWARD_ATTEMPTS, edge_cancel_payload, edge_payload, edge_position_payload, encode_frame,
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
        let _ = self
            .forward_on(&self.approach_control, edge_cancel_payload())
            .await;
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

const KWIN_EDGE_SCRIPT_NAME: &str = "limina-edge";

fn kwin_edge_script_path() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        })?;
    let user_path = data_home
        .join("kwin")
        .join("scripts")
        .join(KWIN_EDGE_SCRIPT_NAME)
        .join("contents")
        .join("code")
        .join("main.js");
    if user_path.is_file() {
        return Some(user_path);
    }
    let system_path = PathBuf::from("/usr/share/limina/kwin")
        .join(KWIN_EDGE_SCRIPT_NAME)
        .join("contents")
        .join("code")
        .join("main.js");
    system_path.is_file().then_some(system_path)
}

#[allow(async_fn_in_trait)]
trait KwinScripting {
    async fn is_script_loaded(&self, name: &str) -> Result<bool, String>;
    async fn unload_script(&self, name: &str) -> Result<bool, String>;
    async fn load_script(&self, path: &str, name: &str) -> Result<i32, String>;
    async fn start_scripting(&self) -> Result<(), String>;
}

impl KwinScripting for zbus::Proxy<'_> {
    async fn is_script_loaded(&self, name: &str) -> Result<bool, String> {
        self.call("isScriptLoaded", &(name,))
            .await
            .map_err(|err| err.to_string())
    }

    async fn unload_script(&self, name: &str) -> Result<bool, String> {
        self.call("unloadScript", &(name,))
            .await
            .map_err(|err| err.to_string())
    }

    async fn load_script(&self, path: &str, name: &str) -> Result<i32, String> {
        self.call("loadScript", &(path, name))
            .await
            .map_err(|err| err.to_string())
    }

    async fn start_scripting(&self) -> Result<(), String> {
        let _: () = self
            .call("start", &())
            .await
            .map_err(|err| err.to_string())?;
        Ok(())
    }
}

async fn reload_kwin_edge_script_with<S: KwinScripting>(
    scripting: Option<&S>,
    path: &Path,
) -> bool {
    let Some(scripting) = scripting else {
        return false;
    };
    match scripting.is_script_loaded(KWIN_EDGE_SCRIPT_NAME).await {
        Ok(true) => {}
        Ok(false) => return false,
        Err(err) => {
            eprintln!("limina-bridge: KWin scripting query failed: {err}");
            return false;
        }
    }
    let Some(path) = path.to_str() else {
        eprintln!("limina-bridge: KWin edge script path is not UTF-8");
        return false;
    };
    match scripting.unload_script(KWIN_EDGE_SCRIPT_NAME).await {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("limina-bridge: KWin edge script was not loaded during reload");
            return false;
        }
        Err(err) => {
            eprintln!("limina-bridge: KWin edge script unload failed: {err}");
            return false;
        }
    }
    match scripting.load_script(path, KWIN_EDGE_SCRIPT_NAME).await {
        Ok(_) => {
            if let Err(err) = scripting.start_scripting().await {
                eprintln!("limina-bridge: KWin scripting start failed: {err}");
                return false;
            }
            eprintln!("limina-bridge: reloaded KWin edge script");
            true
        }
        Err(err) => {
            eprintln!("limina-bridge: KWin edge script reload failed: {err}");
            false
        }
    }
}

async fn reload_kwin_edge_script(connection: &zbus::Connection) {
    let Some(path) = kwin_edge_script_path() else {
        return;
    };
    let proxy = match zbus::Proxy::new(
        connection,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(err) => {
            eprintln!("limina-bridge: KWin scripting proxy failed: {err}");
            return;
        }
    };
    let _ = reload_kwin_edge_script_with(Some(&proxy), &path).await;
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
    reload_kwin_edge_script(&connection).await;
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

const STATUS_SUBSCRIBE_FRAME: &[u8] = b"{\"cmd\":\"status_subscribe\"}\n";
const STATUS_CONNECT_TIMEOUT: Duration = Duration::from_millis(100);
const STATUS_RECONNECT_BASE: Duration = Duration::from_millis(200);
const STATUS_RECONNECT_MAX: Duration = Duration::from_secs(2);
const REMOTE_HIDE_DELAY: Duration = Duration::from_millis(300);
const CURSOR_RETRY_DELAY: Duration = Duration::from_millis(500);

struct StatusSubscription {
    statuses: tokio::sync::mpsc::Receiver<Status>,
    task: tokio::task::JoinHandle<()>,
}

impl StatusSubscription {
    fn spawn(mut reader: BufReader<UnixStream>) -> Self {
        let (sender, statuses) = tokio::sync::mpsc::channel(16);
        let task = tokio::spawn(async move {
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let Ok(status) = serde_json::from_str::<Status>(line.trim()) else {
                    return;
                };
                if sender.send(status).await.is_err() {
                    return;
                }
            }
        });
        Self { statuses, task }
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

enum WaitOutcome {
    Shutdown,
    Continue,
    GraceExpired,
    CursorRetry,
    Status(Box<Status>),
    Disconnected,
}

async fn connect_status_subscription(socket: &Path) -> io::Result<(BufReader<UnixStream>, Status)> {
    let stream = UnixStream::connect(socket).await?;
    let mut reader = BufReader::new(stream);
    handshake(&mut reader).await?;
    reader.get_mut().write_all(STATUS_SUBSCRIBE_FRAME).await?;
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed during status subscribe",
        ));
    }
    let reply = parse_reply(&line).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "invalid status subscribe reply")
    })?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "daemon rejected status subscribe: {}",
            reply.message
        )));
    }
    let status = reply
        .status
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing initial status"))?;
    Ok((reader, status))
}

fn observe_status(status: &Status, remote_since: &mut Option<Instant>) -> bool {
    let remote = status.enabled && status.peer.is_some();
    if !remote {
        *remote_since = None;
        return false;
    }
    remote_since.get_or_insert_with(Instant::now).elapsed() >= REMOTE_HIDE_DELAY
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

async fn show_cursor(
    proxy: &zbus::Proxy<'_>,
    owned: &AtomicBool,
    recovery: &KwinRecovery,
    hidden: &mut bool,
    reported_error: &mut bool,
    context: &str,
) -> bool {
    if !*hidden && !owned.load(Ordering::SeqCst) {
        return true;
    }
    if owned.load(Ordering::SeqCst) {
        match unload_owned_effect(Some(proxy), owned, recovery).await {
            Ok(()) => {
                *hidden = false;
                *reported_error = false;
                true
            }
            Err(err) => {
                if !*reported_error {
                    eprintln!("limina-bridge: {context} failed: {err}");
                    *reported_error = true;
                }
                false
            }
        }
    } else {
        *hidden = false;
        true
    }
}

async fn hide_cursor(
    proxy: &zbus::Proxy<'_>,
    owned: &AtomicBool,
    recovery: &KwinRecovery,
    hidden: &mut bool,
    reported_error: &mut bool,
) -> bool {
    if *hidden {
        return true;
    }
    match tokio::time::timeout(Duration::from_secs(1), KwinEffects::is_loaded(proxy)).await {
        Ok(Ok(true)) => {
            *hidden = true;
            *reported_error = false;
            true
        }
        Ok(Ok(false)) => {
            if !recovery.claim_ownership() {
                if !*reported_error {
                    eprintln!(
                        "limina-bridge: refusing to load hidecursor without a KWin recovery state file"
                    );
                    *reported_error = true;
                }
                false
            } else {
                // Claim ownership before the D-Bus call so shutdown or a crash
                // can always unload a load that was in flight when aborted.
                owned.store(true, Ordering::SeqCst);
                match tokio::time::timeout(Duration::from_secs(1), KwinEffects::load(proxy)).await {
                    Ok(Ok(())) => {
                        *hidden = true;
                        *reported_error = false;
                        true
                    }
                    Ok(Err(err)) => {
                        owned.store(false, Ordering::SeqCst);
                        let _ = recovery.set_loaded_by_limina(false);
                        if !*reported_error {
                            eprintln!("limina-bridge: cursor visibility failed: {err}");
                            *reported_error = true;
                        }
                        false
                    }
                    Err(_) => {
                        // The load may still have landed. Keep ownership and
                        // let unload or crash recovery reconcile.
                        *hidden = true;
                        if !*reported_error {
                            eprintln!("limina-bridge: cursor visibility timed out");
                            *reported_error = true;
                        }
                        true
                    }
                }
            }
        }
        Ok(Err(err)) => {
            if !*reported_error {
                eprintln!("limina-bridge: cursor effect query failed: {err}");
                *reported_error = true;
            }
            false
        }
        Err(_) => {
            if !*reported_error {
                eprintln!("limina-bridge: cursor effect query timed out");
                *reported_error = true;
            }
            false
        }
    }
}

async fn sync_cursor_visibility(
    proxy: &zbus::Proxy<'_>,
    owned: &AtomicBool,
    recovery: &KwinRecovery,
    hidden: &mut bool,
    reported_error: &mut bool,
    want_hidden: bool,
) -> bool {
    if want_hidden {
        hide_cursor(proxy, owned, recovery, hidden, reported_error).await
    } else {
        show_cursor(
            proxy,
            owned,
            recovery,
            hidden,
            reported_error,
            "cursor visibility",
        )
        .await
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
    let mut want_hidden = false;
    let mut cursor_retry_at: Option<tokio::time::Instant> = None;
    let mut remote_since: Option<Instant> = None;
    let mut subscription: Option<StatusSubscription> = None;
    let mut reconnect_delay = STATUS_RECONNECT_BASE;
    loop {
        if *shutdown.borrow() {
            break;
        }
        if subscription.is_none() {
            let connected =
                tokio::time::timeout(STATUS_CONNECT_TIMEOUT, connect_status_subscription(&socket))
                    .await;
            match connected {
                Ok(Ok((reader, status))) => {
                    reconnect_delay = STATUS_RECONNECT_BASE;
                    subscription = Some(StatusSubscription::spawn(reader));
                    want_hidden = observe_status(&status, &mut remote_since);
                    if sync_cursor_visibility(
                        &proxy,
                        &owned,
                        &recovery,
                        &mut hidden,
                        &mut reported_error,
                        want_hidden,
                    )
                    .await
                    {
                        cursor_retry_at = None;
                    } else {
                        cursor_retry_at = Some(tokio::time::Instant::now() + CURSOR_RETRY_DELAY);
                    }
                    continue;
                }
                _ => {
                    remote_since = None;
                    // A dead daemon must not leave the cursor hidden forever.
                    let _ = show_cursor(
                        &proxy,
                        &owned,
                        &recovery,
                        &mut hidden,
                        &mut reported_error,
                        "dead-daemon unload",
                    )
                    .await;
                    tokio::select! {
                        changed = shutdown.changed() => {
                            if changed.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(reconnect_delay) => {}
                    }
                    reconnect_delay = (reconnect_delay * 2).min(STATUS_RECONNECT_MAX);
                    continue;
                }
            }
        }
        let outcome = {
            let Some(active) = subscription.as_mut() else {
                continue;
            };
            let retry_deadline = cursor_retry_at;
            let grace = async {
                if let Some(delay) = remote_since.and_then(|since| {
                    REMOTE_HIDE_DELAY
                        .checked_sub(since.elapsed())
                        .filter(|delay| !delay.is_zero())
                }) {
                    tokio::time::sleep(delay).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        WaitOutcome::Shutdown
                    } else {
                        WaitOutcome::Continue
                    }
                }
                _ = grace => WaitOutcome::GraceExpired,
                _ = async {
                    match retry_deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => WaitOutcome::CursorRetry,
                status = active.statuses.recv() => match status {
                    Some(status) => WaitOutcome::Status(Box::new(status)),
                    None => WaitOutcome::Disconnected,
                },
            }
        };
        match outcome {
            WaitOutcome::Shutdown => break,
            WaitOutcome::Continue => continue,
            WaitOutcome::GraceExpired => {
                want_hidden = true;
                if sync_cursor_visibility(
                    &proxy,
                    &owned,
                    &recovery,
                    &mut hidden,
                    &mut reported_error,
                    true,
                )
                .await
                {
                    cursor_retry_at = None;
                } else {
                    cursor_retry_at = Some(tokio::time::Instant::now() + CURSOR_RETRY_DELAY);
                }
            }
            WaitOutcome::CursorRetry => {
                if sync_cursor_visibility(
                    &proxy,
                    &owned,
                    &recovery,
                    &mut hidden,
                    &mut reported_error,
                    want_hidden,
                )
                .await
                {
                    cursor_retry_at = None;
                } else {
                    cursor_retry_at = Some(tokio::time::Instant::now() + CURSOR_RETRY_DELAY);
                }
            }
            WaitOutcome::Status(status) => {
                let status = *status;
                want_hidden = observe_status(&status, &mut remote_since);
                if sync_cursor_visibility(
                    &proxy,
                    &owned,
                    &recovery,
                    &mut hidden,
                    &mut reported_error,
                    want_hidden,
                )
                .await
                {
                    cursor_retry_at = None;
                } else {
                    cursor_retry_at = Some(tokio::time::Instant::now() + CURSOR_RETRY_DELAY);
                }
            }
            WaitOutcome::Disconnected => {
                if let Some(subscription) = subscription.take() {
                    subscription.stop().await;
                }
                remote_since = None;
                reconnect_delay = STATUS_RECONNECT_BASE;
                want_hidden = false;
                cursor_retry_at = None;
                let _ = show_cursor(
                    &proxy,
                    &owned,
                    &recovery,
                    &mut hidden,
                    &mut reported_error,
                    "dead-daemon unload",
                )
                .await;
            }
        }
    }
    if let Some(subscription) = subscription.take() {
        subscription.stop().await;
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

    struct FakeScripting {
        loaded: bool,
        unload_ok: bool,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeScripting {
        fn new(loaded: bool, unload_ok: bool) -> Self {
            Self {
                loaded,
                unload_ok,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<String> {
            self.calls.lock().expect("calls").clone()
        }
    }

    impl KwinScripting for FakeScripting {
        async fn is_script_loaded(&self, name: &str) -> Result<bool, String> {
            self.calls.lock().expect("calls").push(format!("is:{name}"));
            Ok(self.loaded)
        }

        async fn unload_script(&self, name: &str) -> Result<bool, String> {
            self.calls
                .lock()
                .expect("calls")
                .push(format!("unload:{name}"));
            Ok(self.unload_ok)
        }

        async fn load_script(&self, path: &str, name: &str) -> Result<i32, String> {
            self.calls
                .lock()
                .expect("calls")
                .push(format!("load:{name}:{path}"));
            Ok(1)
        }

        async fn start_scripting(&self) -> Result<(), String> {
            self.calls.lock().expect("calls").push("start".to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn late_bridge_start_reloads_loaded_kwin_script() {
        let scripting = FakeScripting::new(true, true);
        let path = Path::new("limina-edge/contents/code/main.js");
        assert!(reload_kwin_edge_script_with(Some(&scripting), path).await);
        assert_eq!(
            scripting.recorded(),
            [
                "is:limina-edge",
                "unload:limina-edge",
                "load:limina-edge:limina-edge/contents/code/main.js",
                "start",
            ]
        );

        let not_loaded = FakeScripting::new(false, true);
        assert!(!reload_kwin_edge_script_with(Some(&not_loaded), path).await);
        assert_eq!(not_loaded.recorded(), ["is:limina-edge"]);

        let unload_failed = FakeScripting::new(true, false);
        assert!(!reload_kwin_edge_script_with(Some(&unload_failed), path).await);
        assert_eq!(
            unload_failed.recorded(),
            ["is:limina-edge", "unload:limina-edge"]
        );
        assert!(!reload_kwin_edge_script_with::<FakeScripting>(None, path).await);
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

    #[tokio::test]
    async fn leave_cancels_immediately_while_edge_is_in_flight() {
        const HELLO_REPLY: &[u8] = b"{\"ok\":true,\"message\":\"hello\"}\n";
        const EDGE_REPLY: &[u8] = b"{\"ok\":true,\"message\":\"edge accepted\"}\n";
        const CANCEL_REPLY: &[u8] = b"{\"ok\":true,\"message\":\"edge cancel acknowledged\"}\n";

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let events = events_tx.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let _ = reader.get_mut().write_all(HELLO_REPLY).await;
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line.contains("\"cmd\":\"edge\"") {
                        let _ = events.send("edge");
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        let _ = reader.get_mut().write_all(EDGE_REPLY).await;
                    } else if line.contains("\"cmd\":\"edge_cancel\"") {
                        let _ = events.send("cancel");
                        let _ = reader.get_mut().write_all(CANCEL_REPLY).await;
                    }
                });
            }
        });
        let bridge = Bridge {
            socket: Arc::new(socket.clone()),
            control: Arc::new(tokio::sync::Mutex::new(None)),
            screens_control: Arc::new(tokio::sync::Mutex::new(None)),
            approach_control: Arc::new(tokio::sync::Mutex::new(None)),
        };
        let edge_bridge = bridge.clone();
        let edge_task = tokio::spawn(async move {
            edge_bridge
                .edge(0, "right".to_owned(), 1920, 540, 1920, 1080)
                .await
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
                .await
                .expect("edge request observed"),
            Some("edge")
        );
        tokio::time::timeout(Duration::from_millis(300), bridge.leave())
            .await
            .expect("Leave must not wait for the in-flight Edge reply")
            .expect("leave succeeds");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
                .await
                .expect("cancel request observed"),
            Some("cancel")
        );
        let accepted = tokio::time::timeout(Duration::from_secs(2), edge_task)
            .await
            .expect("edge completes")
            .expect("edge task joins")
            .expect("edge reply");
        assert!(accepted);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn status_subscription_receives_initial_snapshot_and_pushes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
        let pushed = Status {
            enabled: true,
            peer: Some("peer-a".to_owned()),
            ..Default::default()
        };
        let pushed_json = serde_json::to_string(&pushed).expect("encode pushed status");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.expect("hello read") > 0);
            reader
                .get_mut()
                .write_all(b"{\"ok\":true,\"message\":\"hello\"}\n")
                .await
                .expect("hello reply");
            line.clear();
            assert!(reader.read_line(&mut line).await.expect("subscribe read") > 0);
            assert!(line.contains("\"cmd\":\"status_subscribe\""), "{line}");
            let ack = Reply::ok("status subscribed", Some(Status::default()));
            let mut bytes = serde_json::to_vec(&ack).expect("encode ack");
            bytes.push(b'\n');
            reader.get_mut().write_all(&bytes).await.expect("ack write");
            let mut bytes = pushed_json.into_bytes();
            bytes.push(b'\n');
            reader
                .get_mut()
                .write_all(&bytes)
                .await
                .expect("push write");
        });
        let (reader, initial) =
            tokio::time::timeout(Duration::from_secs(1), connect_status_subscription(&socket))
                .await
                .expect("connect timeout")
                .expect("subscribe connects");
        assert!(!initial.enabled);
        assert!(initial.peer.is_none());
        let mut subscription = StatusSubscription::spawn(reader);
        let update = tokio::time::timeout(Duration::from_secs(1), async move {
            let update = subscription
                .statuses
                .recv()
                .await
                .expect("pushed status received");
            assert!(
                subscription.statuses.recv().await.is_none(),
                "closed subscription must end the stream"
            );
            subscription.stop().await;
            update
        })
        .await
        .expect("push timeout");
        assert!(update.enabled);
        assert_eq!(update.peer.as_deref(), Some("peer-a"));
        server.await.expect("server joins");
    }
}
