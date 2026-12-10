use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use limina_ipc::{Command, Reply, ReplyCode, Status};
use limina_layout::Layout;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::pairing::PairingService;
use crate::runtime::{Event, gid_for_name, persist_layout, remap_output_edges};

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_control(
    socket: PathBuf,
    control_group: Option<String>,
    allowed_uid: u32,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) {
    if let Some(parent) = socket.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "control socket bind failed");
            return;
        }
    };
    let mode = if control_group.is_some() {
        0o660
    } else {
        0o600
    };
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(mode));
    if let Some(group) = control_group.as_deref() {
        if let Some(gid) = gid_for_name(group) {
            let _ = std::os::unix::fs::chown(&socket, None, Some(gid));
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        if cred.uid() != 0 && cred.uid() != allowed_uid {
            tracing::warn!(uid = cred.uid(), "control uid rejected");
            continue;
        }
        let status = status.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(err) =
                handle_control(stream, status, layout, layout_path, pairing, events).await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

pub(crate) async fn handle_control(
    stream: UnixStream,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) -> io::Result<()> {
    // Keep the control connection alive. The desktop bridge deliberately uses
    // one long-lived socket for Approach/Edge; closing after one request made
    // every edge hint pay a reconnect.
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line.len() > 64 * 1024 {
            write_reply(
                &mut write,
                &Reply::coded(ReplyCode::CommandTooLarge, "command too large"),
            )
            .await?;
            return Ok(());
        }
        let command: Command = match serde_json::from_str(line.trim()) {
            Ok(command) => command,
            Err(err) => {
                write_reply(
                    &mut write,
                    &Reply::coded(ReplyCode::InvalidCommand, format!("invalid command: {err}")),
                )
                .await?;
                return Ok(());
            }
        };
        let reply = match command {
            Command::Status => Reply::ok("status", status.lock().ok().map(|status| status.clone())),
            Command::PairStart { listen } => pairing.start(listen.as_deref()).await,
            Command::PairConnect {
                connect,
                code,
                name,
            } => pairing.connect(&connect, &code, name.as_deref()).await,
            Command::PairCancel => {
                pairing.cancel().await;
                Reply::ok("pairing cancelled", pairing.snapshot())
            }
            Command::ReportOutputs { outputs } => {
                let mut graph = layout.lock().expect("layout mutex");
                if graph.outputs() == outputs.as_slice() {
                    // KWin can re-report identical geometry on cursor movement.
                    // Do not bump the revision or synchronously rewrite disk.
                    Reply::ok("outputs unchanged", None)
                } else {
                    let edges = remap_output_edges(&outputs, graph.edges());
                    match graph.set(outputs, edges) {
                        Ok(()) => {
                            let announcement = graph.announcement();
                            let _ = persist_layout(&layout_path, &announcement);
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement.clone());
                            }
                            let _ = events.try_send(Event::OutputsReported {
                                revision: announcement.revision,
                                outputs: announcement.outputs,
                            });
                            Reply::ok("outputs updated", None)
                        }
                        Err(err) => Reply::coded(
                            ReplyCode::OutputsRejected,
                            format!("outputs rejected: {err:?}"),
                        ),
                    }
                }
            }
            Command::Layout { announce } => {
                let mut graph = layout.lock().expect("layout mutex");
                match graph.set(announce.outputs, announce.edges) {
                    Ok(()) => {
                        let announcement = graph.announcement();
                        if let Err(err) = persist_layout(&layout_path, &announcement) {
                            Reply::coded(
                                ReplyCode::LayoutNotPersisted,
                                format!("layout not persisted: {err}"),
                            )
                        } else {
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement);
                            }
                            Reply::ok(format!("layout revision {}", graph.revision()), None)
                        }
                    }
                    Err(err) => Reply::coded(
                        ReplyCode::LayoutRejected,
                        format!("layout rejected: {err:?}"),
                    ),
                }
            }
            Command::NetworkCreate { name } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkCreate { name, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkActivate { id } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkActivate { id, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkLeave { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkLeave { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkClose { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkClose { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::SetTopology { topology } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::SetTopology {
                        topology,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::TakeFocus => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::TakeFocus { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Reconnect => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Reconnect { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Suspend => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Suspend { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Resume => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Resume { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Shutdown => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Shutdown { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::EdgePrepare => {
                let _ = events.send(Event::EdgePrepare).await;
                Reply::ok("edge approach acknowledged", None)
            }
            command @ Command::Edge { .. } => {
                let (side, along) = match (command.side(), command.along()) {
                    (Some(side), Some(along)) => (side, along),
                    _ => {
                        write_reply(
                            &mut write,
                            &Reply::coded(ReplyCode::InvalidEdgeHint, "invalid edge hint"),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::Edge {
                        output: command.output(),
                        side,
                        along,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
        };
        write_reply(&mut write, &reply).await?;
    }
}

pub(crate) async fn write_reply<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    reply: &Reply,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.flush().await
}
