//! Single-instance behavior for the tray agent: a second invocation asks the
//! running agent to show its window instead of creating another GL surface.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;

use tokio::sync::mpsc::UnboundedSender;

use crate::model::Action;

pub enum Instance {
    Primary(UnixListener),
    Secondary,
    Unavailable,
}

fn socket_path() -> Option<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join("limina-agent.sock"))
}

pub fn claim() -> Instance {
    let Some(path) = socket_path() else {
        return Instance::Unavailable;
    };
    if let Ok(mut stream) = UnixStream::connect(&path) {
        let _ = stream.write_all(b"show\n");
        return Instance::Secondary;
    }
    // A crashed agent leaves a stale socket; a live one accepted above.
    let _ = fs::remove_file(&path);
    match UnixListener::bind(&path) {
        Ok(listener) => Instance::Primary(listener),
        Err(err) => {
            eprintln!("limina-agent: cannot claim instance socket: {err}");
            Instance::Unavailable
        }
    }
}

pub fn serve(listener: UnixListener, actions: UnboundedSender<Action>) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let mut request = String::new();
            let _ = stream.take(64).read_to_string(&mut request);
            if request.trim() == "show" {
                let _ = actions.send(Action::Show);
            }
        }
    });
}
