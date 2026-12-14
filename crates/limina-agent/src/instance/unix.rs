//! Single-instance behavior for the tray agent: a second invocation asks the
//! running agent to show its window instead of creating another GL surface.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;

use tokio::sync::mpsc::UnboundedSender;

use super::Request;
use crate::model::Action;

pub(crate) enum Instance {
    Primary(UnixListener),
    Secondary,
    Unavailable,
}

fn socket_path() -> Option<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")?;
    // Keep separate sessions independent: a test/agent on another display
    // must never swallow the Show request from the real desktop session.
    let session = env::var("XDG_SESSION_ID")
        .ok()
        .or_else(|| env::var("WAYLAND_DISPLAY").ok())
        .or_else(|| env::var("DISPLAY").ok())
        .unwrap_or_else(|| "default".to_owned());
    let tag: String = session
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    Some(PathBuf::from(runtime).join(format!("limina-agent-{tag}.sock")))
}

pub(crate) fn claim(request: Request) -> Instance {
    let Some(path) = socket_path() else {
        return Instance::Unavailable;
    };
    if let Ok(mut stream) = UnixStream::connect(&path) {
        let _ = stream.write_all(request.as_str().as_bytes());
        let _ = stream.write_all(b"\n");
        return Instance::Secondary;
    }
    // A crashed agent leaves a stale socket; a live one accepted above.
    let _ = fs::remove_file(&path);
    match UnixListener::bind(&path) {
        Ok(listener) => Instance::Primary(listener),
        Err(_err) => Instance::Unavailable,
    }
}

pub(crate) fn serve(listener: UnixListener, actions: UnboundedSender<Action>) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let mut bytes = Vec::new();
            let _ = stream.take(64).read_to_end(&mut bytes);
            if let Some(request) = Request::from_bytes(&bytes) {
                if let Some(action) = request.action() {
                    let _ = actions.send(action);
                }
            }
        }
    });
}
