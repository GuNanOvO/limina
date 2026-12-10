//! Session-bus bridge from the KWin script to the daemon control socket.
//! The bridge forwards cursor hints only. It has no input device access and
//! cannot grant focus.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::Parser;
use limina_ipc::{Reply, Status};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

#[derive(Debug, Parser)]
#[command(name = "limina-bridge", version, about = "Limina KWin D-Bus bridge")]
struct Args {
    /// Daemon control socket.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Session-bus service name.
    #[arg(long, default_value = "org.limina.Bridge")]
    bus_name: String,
    /// Use X11 pointer polling instead of the KWin D-Bus script.
    #[arg(long)]
    x11: bool,
    /// X11 edge repeat interval in milliseconds.
    #[arg(long, default_value_t = 40)]
    edge_repeat_ms: u64,
}

/// One control-socket request is a single compact JSON line.
fn encode_frame(payload: &serde_json::Value) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(payload)?;
    line.push(b'\n');
    Ok(line)
}

const STATUS_FRAME: &[u8] = b"{\"cmd\":\"status\"}\n";

/// A hint is tried once, then retried once on a fresh connection.
const FORWARD_ATTEMPTS: usize = 2;

fn final_forward_attempt(attempt: usize) -> bool {
    attempt + 1 >= FORWARD_ATTEMPTS
}

fn parse_reply(line: &str) -> Option<Reply> {
    serde_json::from_str(line.trim()).ok()
}

fn parse_edge_side(side: &str) -> Result<&str, String> {
    match side {
        "left" | "right" | "top" | "bottom" => Ok(side),
        _ => Err(format!("invalid edge side: {side}")),
    }
}

fn parse_output_id(output: i32) -> Result<u16, String> {
    u16::try_from(output).map_err(|_| format!("invalid output id: {output}"))
}

fn parse_screens_json(json: &str) -> Result<serde_json::Value, String> {
    let outputs: serde_json::Value =
        serde_json::from_str(json).map_err(|err| format!("invalid screens JSON: {err}"))?;
    if !outputs.is_array() {
        return Err("screens payload must be an array".to_owned());
    }
    Ok(outputs)
}

fn edge_payload(
    output: u16,
    side: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> serde_json::Value {
    json!({
        "cmd": "edge",
        "output": output,
        "side": side,
        "x": x,
        "y": y,
        "width": width,
        "height": height,
    })
}

fn screens_payload(outputs: serde_json::Value) -> serde_json::Value {
    json!({ "cmd": "report_outputs", "outputs": outputs })
}

fn edge_repeat_interval(millis: u64) -> Duration {
    Duration::from_millis(millis.max(10))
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

    async fn hello(&self) -> String {
        eprintln!("limina-bridge: KWin bridge connected");
        "limina-bridge".to_owned()
    }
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
                match UnixStream::connect(self.socket.as_path()).await {
                    Ok(stream) => *control = Some(BufReader::new(stream)),
                    Err(err) => {
                        if final_attempt {
                            eprintln!("limina-bridge: control socket unavailable: {err}");
                        }
                        continue;
                    }
                }
            }
            let Some(stream) = control.as_mut() else {
                continue;
            };
            let result = tokio::time::timeout(Duration::from_millis(500), async {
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let socket = match args.socket {
        Some(socket) => socket,
        None => limina_ipc::default_control_socket().ok_or("no control socket configured")?,
    };
    let x11 = args.x11
        || std::env::var("XDG_SESSION_TYPE")
            .map(|value| value == "x11")
            .unwrap_or(false);
    if x11 {
        println!("limina-bridge: X11 polling -> {}", socket.display());
        match tokio::task::spawn_blocking(move || {
            run_x11(socket, edge_repeat_interval(args.edge_repeat_ms))
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err.to_string().into()),
            Err(err) => return Err(err.into()),
        }
        return Ok(());
    }
    let connection = zbus::connection::Builder::session()?
        .name(args.bus_name.as_str())?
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
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    cursor_task.abort();
    let _ = cursor_task.await;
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
    Ok(())
}

async fn read_status(
    socket: &PathBuf,
    connection: &mut Option<BufReader<UnixStream>>,
) -> Option<Status> {
    let result = tokio::time::timeout(Duration::from_millis(100), async {
        if connection.is_none() {
            *connection = Some(BufReader::new(UnixStream::connect(socket).await.ok()?));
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

fn run_x11(
    socket: PathBuf,
    repeat: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (connection, screen_num) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen_num].root;
    let mut last = Instant::now() - repeat;
    loop {
        let geometry = connection.get_geometry(root)?.reply()?;
        let pointer = connection.query_pointer(root)?.reply()?;
        if !pointer.same_screen {
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }
        let x = pointer.root_x as i32;
        let y = pointer.root_y as i32;
        let width = geometry.width as i32;
        let height = geometry.height as i32;
        let side = if x <= 0 {
            Some("left")
        } else if x >= width - 1 {
            Some("right")
        } else if y <= 0 {
            Some("top")
        } else if y >= height - 1 {
            Some("bottom")
        } else {
            None
        };
        if let Some(side) = side {
            if last.elapsed() >= repeat {
                last = Instant::now();
                let payload = json!({
                    "cmd": "edge",
                    "side": side,
                    "x": x,
                    "y": y,
                    "width": width,
                    "height": height,
                });
                if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
                    use std::io::Write as _;
                    let mut line = serde_json::to_vec(&payload)?;
                    line.push(b'\n');
                    let _ = stream.write_all(&line);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(args)
    }

    #[test]
    fn args_defaults_match_documented_values() {
        let args = parse_args(&["limina-bridge"]).expect("defaults parse");
        assert!(args.socket.is_none());
        assert_eq!(args.bus_name, "org.limina.Bridge");
        assert!(!args.x11);
        assert_eq!(args.edge_repeat_ms, 40);
    }

    #[test]
    fn args_parse_socket_bus_name_x11_and_repeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("control.sock");
        let socket_arg = socket.to_str().expect("utf-8 temp path");
        let args = parse_args(&[
            "limina-bridge",
            "--socket",
            socket_arg,
            "--bus-name",
            "org.example.Bridge",
            "--x11",
            "--edge-repeat-ms",
            "125",
        ])
        .expect("explicit options parse");
        assert_eq!(args.socket.as_deref(), Some(socket.as_path()));
        assert_eq!(args.bus_name, "org.example.Bridge");
        assert!(args.x11);
        assert_eq!(args.edge_repeat_ms, 125);
    }

    #[test]
    fn args_reject_invalid_edge_repeat() {
        let err = parse_args(&["limina-bridge", "--edge-repeat-ms", "soon"])
            .expect_err("non-numeric repeat interval is rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn args_reject_missing_socket_value() {
        assert!(parse_args(&["limina-bridge", "--socket"]).is_err());
    }

    #[test]
    fn args_reject_unknown_flag() {
        assert!(parse_args(&["limina-bridge", "--no-such-flag"]).is_err());
    }

    #[test]
    fn frame_ends_with_exactly_one_newline() {
        let frame = encode_frame(&json!({ "cmd": "status" })).expect("frame encodes");
        assert_eq!(frame, b"{\"cmd\":\"status\"}\n");
        assert_eq!(frame.iter().filter(|byte| **byte == b'\n').count(), 1);
        let value: serde_json::Value =
            serde_json::from_slice(&frame[..frame.len() - 1]).expect("frame body is JSON");
        assert_eq!(value, json!({ "cmd": "status" }));
    }

    #[test]
    fn status_frame_is_a_single_json_line() {
        assert_eq!(STATUS_FRAME.last(), Some(&b'\n'));
        let body = &STATUS_FRAME[..STATUS_FRAME.len() - 1];
        assert!(!body.contains(&b'\n'));
        let value: serde_json::Value = serde_json::from_slice(body).expect("status frame is JSON");
        assert_eq!(value, json!({ "cmd": "status" }));
    }

    #[test]
    fn edge_payload_serializes_synthetic_arguments() {
        let payload = edge_payload(65535, "bottom", -1, 1079, 1920, 1080);
        assert_eq!(
            payload,
            json!({
                "cmd": "edge",
                "output": 65535,
                "side": "bottom",
                "x": -1,
                "y": 1079,
                "width": 1920,
                "height": 1080,
            })
        );
    }

    #[test]
    fn screens_payload_wraps_output_array() {
        let outputs = parse_screens_json(r#"[{"id":3,"width":1920}]"#).expect("outputs parse");
        assert_eq!(
            screens_payload(outputs),
            json!({
                "cmd": "report_outputs",
                "outputs": [{ "id": 3, "width": 1920 }],
            })
        );
    }

    #[test]
    fn edge_side_accepts_each_outer_side() {
        for side in ["left", "right", "top", "bottom"] {
            assert_eq!(parse_edge_side(side), Ok(side));
        }
    }

    #[test]
    fn edge_side_rejects_unknown_values() {
        assert_eq!(
            parse_edge_side("centre").unwrap_err(),
            "invalid edge side: centre"
        );
        assert_eq!(
            parse_edge_side("Left").unwrap_err(),
            "invalid edge side: Left"
        );
        assert!(parse_edge_side("").is_err());
    }

    #[test]
    fn output_id_accepts_the_full_u16_range() {
        assert_eq!(parse_output_id(0), Ok(0));
        assert_eq!(parse_output_id(1), Ok(1));
        assert_eq!(parse_output_id(65535), Ok(65535));
    }

    #[test]
    fn output_id_rejects_negative_and_overflowing_ids() {
        assert_eq!(parse_output_id(-1).unwrap_err(), "invalid output id: -1");
        assert_eq!(
            parse_output_id(65536).unwrap_err(),
            "invalid output id: 65536"
        );
        assert_eq!(
            parse_output_id(i32::MAX).unwrap_err(),
            format!("invalid output id: {}", i32::MAX)
        );
    }

    #[test]
    fn screens_json_accepts_output_arrays() {
        let outputs = parse_screens_json(r#"[{"id":0,"width":1920},{"id":7,"height":1080}]"#)
            .expect("output array parses");
        assert_eq!(outputs.as_array().map(Vec::len), Some(2));
        assert!(
            parse_screens_json("[]")
                .expect("empty array parses")
                .as_array()
                .expect("array")
                .is_empty()
        );
    }

    #[test]
    fn screens_json_rejects_malformed_json() {
        let err = parse_screens_json("[{").unwrap_err();
        assert!(
            err.starts_with("invalid screens JSON: "),
            "unexpected error: {err}"
        );
        assert!(parse_screens_json("").is_err());
    }

    #[test]
    fn screens_json_rejects_non_array_payloads() {
        for payload in ["{}", "null", "3", "\"outputs\"", "true"] {
            assert_eq!(
                parse_screens_json(payload).unwrap_err(),
                "screens payload must be an array"
            );
        }
    }

    #[test]
    fn reply_parses_a_trimmed_valid_frame() {
        let reply =
            parse_reply(" {\"ok\":true,\"message\":\"edge accepted\"}\n").expect("reply parses");
        assert!(reply.ok);
        assert_eq!(reply.message, "edge accepted");
        assert!(reply.status.is_none());
    }

    #[test]
    fn reply_rejects_malformed_json() {
        for line in ["{not json", "", "null", "{\"ok\":true}"] {
            assert!(parse_reply(line).is_none(), "accepted: {line}");
        }
    }

    #[test]
    fn edge_repeat_interval_clamps_to_ten_milliseconds() {
        assert_eq!(edge_repeat_interval(0), Duration::from_millis(10));
        assert_eq!(edge_repeat_interval(9), Duration::from_millis(10));
        assert_eq!(edge_repeat_interval(10), Duration::from_millis(10));
        assert_eq!(edge_repeat_interval(40), Duration::from_millis(40));
        assert_eq!(edge_repeat_interval(200), Duration::from_millis(200));
    }

    #[test]
    fn forwarding_retries_once_before_reporting_failure() {
        assert!(!final_forward_attempt(0));
        assert!(final_forward_attempt(1));
        assert!(final_forward_attempt(FORWARD_ATTEMPTS));
    }
}
