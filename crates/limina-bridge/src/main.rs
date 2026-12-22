//! Session bridge from desktop compositors to the daemon control socket.
//! Backends only forward cursor hints and visibility requests. The bridge has
//! no input device access and cannot grant focus.

#![forbid(unsafe_code)]

mod backend;
mod clipboard;
mod control;
mod gnome;
mod kwin;
mod layer_shell;
mod none;
mod x11;

use std::path::{Path, PathBuf};
use std::time::Duration;

use backend::{Backend, EffectiveBackend, Resolution, RouteReason, resolve_backend};
use clap::Parser;
use limina_ipc::Reply;
use serde_json::json;

#[derive(Debug, Parser)]
#[command(name = "limina-bridge", version = env!("LIMINA_VERSION_DISPLAY"), about = "Limina desktop edge bridge")]
struct Args {
    /// Daemon control socket.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Session-bus service name.
    #[arg(long, default_value = "org.limina.Bridge")]
    bus_name: String,
    /// Desktop integration backend.
    #[arg(long, value_enum, default_value_t = Backend::Auto)]
    backend: Backend,
    /// X11 edge repeat interval in milliseconds.
    #[arg(long, default_value_t = 40)]
    edge_repeat_ms: u64,
    /// Bridge the Wayland clipboard through the daemon. Off by default.
    #[arg(long)]
    clipboard: bool,
}

/// One control-socket request is a single compact JSON line.
fn encode_frame(payload: &serde_json::Value) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(payload)?;
    line.push(b'\n');
    Ok(line)
}

const STATUS_FRAME: &[u8] = b"{\"cmd\":\"status\"}\n";

/// Greeting frame sent first on every control connection.
pub(crate) fn hello_frame() -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(&limina_ipc::hello_command(env!("CARGO_PKG_VERSION")))?;
    line.push(b'\n');
    Ok(line)
}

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

fn edge_position_payload(
    output: u16,
    side: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> serde_json::Value {
    json!({
        "cmd": "edge_position",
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

fn edge_cancel_payload() -> serde_json::Value {
    json!({ "cmd": "edge_cancel" })
}

fn edge_repeat_interval(millis: u64) -> Duration {
    Duration::from_millis(millis.max(10))
}

async fn shutdown_signal() -> std::io::Result<()> {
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

fn log_none_backend(
    resolution: Resolution,
    session_type: Option<&str>,
    current_desktop: Option<&str>,
) {
    if resolution.reason == RouteReason::UnsupportedDesktop {
        eprintln!(
            "limina-bridge: no supported desktop backend (XDG_SESSION_TYPE={}, XDG_CURRENT_DESKTOP={}); falling back to none",
            session_type.unwrap_or("unset"),
            current_desktop.unwrap_or("unset"),
        );
    }
    println!("limina-bridge: none backend; running headless until Ctrl-C or SIGTERM");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let resolution = resolve_backend(
        args.backend,
        session_type.as_deref(),
        current_desktop.as_deref(),
    );
    let socket = args
        .socket
        .clone()
        .or_else(limina_ipc::default_control_socket);
    if resolution.backend == EffectiveBackend::None {
        log_none_backend(
            resolution,
            session_type.as_deref(),
            current_desktop.as_deref(),
        );
        let mut clipboard = start_clipboard(args.clipboard, socket.as_deref());
        let result = none::run()
            .await
            .map_err(|err| -> Box<dyn std::error::Error> { err.into() });
        if let Some(clipboard) = clipboard.as_mut() {
            clipboard.stop();
        }
        result?;
        return Ok(());
    }
    let socket = socket.ok_or("no control socket configured")?;
    let mut clipboard = args
        .clipboard
        .then(|| clipboard::Clipboard::spawn(socket.clone()));
    let result: Result<(), Box<dyn std::error::Error>> = match resolution.backend {
        EffectiveBackend::Kwin => kwin::run(socket, &args.bus_name).await,
        EffectiveBackend::Gnome => gnome::run(socket)
            .await
            .map_err(|err| -> Box<dyn std::error::Error> { err }),
        EffectiveBackend::X11 => {
            println!("limina-bridge: X11 polling -> {}", socket.display());
            x11::run(socket, edge_repeat_interval(args.edge_repeat_ms))
                .await
                .map_err(|err| -> Box<dyn std::error::Error> { err })
        }
        EffectiveBackend::LayerShell => {
            println!("limina-bridge: Wayland layer-shell -> {}", socket.display());
            match layer_shell::run(socket, edge_repeat_interval(args.edge_repeat_ms)).await {
                Ok(()) => Ok(()),
                Err(err) => {
                    // A desktop session without layer-shell (or one where the
                    // protocol dropped) must not crash-loop the bridge. Stay
                    // headless until the next SIGINT/SIGTERM.
                    eprintln!("limina-bridge: {err}; falling back to none (headless)");
                    none::run()
                        .await
                        .map_err(|err| -> Box<dyn std::error::Error> { err.into() })
                }
            }
        }
        EffectiveBackend::None => Ok(()),
    };
    if let Some(clipboard) = clipboard.as_mut() {
        clipboard.stop();
    }
    result
}

/// Start the opt-in clipboard worker only when a control socket exists.
fn start_clipboard(enabled: bool, socket: Option<&Path>) -> Option<clipboard::Clipboard> {
    if !enabled {
        return None;
    }
    let Some(socket) = socket else {
        eprintln!("limina-bridge: clipboard requested but no control socket configured");
        return None;
    };
    Some(clipboard::Clipboard::spawn(socket.to_owned()))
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
        assert_eq!(args.backend, Backend::Auto);
        assert_eq!(args.edge_repeat_ms, 40);
        assert!(!args.clipboard);
    }

    #[test]
    fn args_parse_socket_bus_name_backend_and_repeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("control.sock");
        let socket_arg = socket.to_str().expect("utf-8 temp path");
        let args = parse_args(&[
            "limina-bridge",
            "--socket",
            socket_arg,
            "--bus-name",
            "org.example.Bridge",
            "--backend",
            "x11",
            "--edge-repeat-ms",
            "125",
            "--clipboard",
        ])
        .expect("explicit options parse");
        assert_eq!(args.socket.as_deref(), Some(socket.as_path()));
        assert_eq!(args.bus_name, "org.example.Bridge");
        assert_eq!(args.backend, Backend::X11);
        assert_eq!(args.edge_repeat_ms, 125);
        assert!(args.clipboard);
        assert!(parse_args(&["limina-bridge", "--x11"]).is_err());
    }

    #[test]
    fn args_parse_each_backend_value() {
        for (value, backend) in [
            ("auto", Backend::Auto),
            ("kwin", Backend::Kwin),
            ("x11", Backend::X11),
            ("layer-shell", Backend::LayerShell),
            ("gnome", Backend::Gnome),
            ("none", Backend::None),
        ] {
            let args = parse_args(&["limina-bridge", "--backend", value]).expect("backend parses");
            assert_eq!(args.backend, backend, "backend {value}");
        }
    }

    #[test]
    fn args_reject_unknown_backend() {
        assert!(parse_args(&["limina-bridge", "--backend", "wayland"]).is_err());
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
    fn edge_position_payload_updates_the_active_cursor_coordinate() {
        let payload = edge_position_payload(1, "right", 1920, 700, 1920, 1080);
        assert_eq!(
            payload,
            json!({
                "cmd": "edge_position",
                "output": 1,
                "side": "right",
                "x": 1920,
                "y": 700,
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
