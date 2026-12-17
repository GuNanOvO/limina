//! KWin bridge: a session-bus D-Bus interface plus cursor visibility control.
//! The bridge forwards cursor hints only. It has no input device access and
//! cannot grant focus.

use std::path::PathBuf;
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
    // KWin's hidecursor effect only starts its inactivity timer when the
    // configured duration is positive. Set a short duration while Limina owns
    // the hide path, then restore the user's original value on shutdown.
    let effect_original = kwin_setting();
    let mut effect_config_changed = false;
    if let Ok(proxy) = zbus::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/Effects",
        "org.kde.kwin.Effects",
    )
    .await
    {
        let loaded: bool = proxy
            .call("isEffectLoaded", &("hidecursor",))
            .await
            .unwrap_or(false);
        if !loaded && effect_original.is_some() {
            effect_config_changed = write_kwin_setting(Some("1"));
            if effect_config_changed {
                let _: Result<(), _> = proxy.call("reconfigureEffect", &("hidecursor",)).await;
            }
        }
    }
    let effect_owned = Arc::new(AtomicBool::new(false));
    let cursor_connection = connection.clone();
    let cursor_socket = socket.clone();
    let cursor_owned = effect_owned.clone();
    let cursor_task = tokio::spawn(async move {
        cursor_visibility_loop(cursor_socket, cursor_connection, cursor_owned).await;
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
}
