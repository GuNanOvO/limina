//! Control command handlers grouped by domain.
//!
//! `handle_control` owns the connection: it enforces the line cap, decodes one
//! command at a time, and writes the reply before reading again. Everything
//! that only reads or mutates daemon state lives here so the transport loop
//! stays a thin dispatch.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use limina_ipc::{Command, PeerIdentity, Reply, ReplyCode, SettingsPatch, Status};
use limina_layout::{Layout, LayoutAnnounce};
use limina_proto::{ClipboardMessage, OutputAnnounce};
use tokio::sync::{mpsc, oneshot};

use crate::events::Event;
use crate::layout_store::persist_layout;
use crate::pairing::PairingService;

/// Daemon state a control command may touch.
pub(super) struct CommandContext {
    pub(super) status: Arc<Mutex<Status>>,
    pub(super) layout: Arc<Mutex<Layout>>,
    pub(super) layout_path: PathBuf,
    pub(super) pairing: Arc<PairingService>,
    pub(super) events: mpsc::Sender<Event>,
    pub(super) peer: PeerIdentity,
    pub(super) service_mode: bool,
}

/// How the transport loop finishes a command.
pub(super) enum Outcome {
    /// Write the reply and keep reading commands.
    Reply(Reply),
    /// Write the reply and close the connection.
    Close(Reply),
    /// Hand the connection to the clipboard subscription stream.
    ClipboardSubscription,
}

/// Dispatch one decoded command to its domain handler.
pub(super) async fn execute(command: Command, context: &CommandContext) -> Outcome {
    match command {
        // Status and layout reporting.
        Command::Status => Outcome::Reply(status(context)),
        Command::ReportOutputs { outputs } => Outcome::Reply(report_outputs(context, outputs)),
        Command::Layout { announce } => Outcome::Reply(apply_layout(context, announce)),

        // Pairing.
        Command::PairStart { listen } => {
            Outcome::Reply(context.pairing.start(listen.as_deref()).await)
        }
        Command::PairConnect {
            connect,
            code,
            name,
        } => Outcome::Reply(
            context
                .pairing
                .connect(&connect, &code, name.as_deref())
                .await,
        ),
        Command::PairCancel => {
            context.pairing.cancel().await;
            Outcome::Reply(Reply::ok("pairing cancelled", context.pairing.snapshot()))
        }

        // Network membership and lifecycle.
        Command::NetworkCreate { name } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkCreate {
                name,
                reply,
            })
            .await,
        ),
        Command::NetworkActivate { id } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkActivate {
                id,
                reply,
            })
            .await,
        ),
        Command::NetworkLeave { network } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkLeave {
                network,
                reply,
            })
            .await,
        ),
        Command::NetworkClose { network } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkClose {
                network,
                reply,
            })
            .await,
        ),
        Command::NetworkRename { id, name } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkRename {
                id,
                name,
                reply,
            })
            .await,
        ),
        Command::SetTopology {
            topology,
            expected_network_id,
            expected_revision,
        } => Outcome::Reply(
            request(&context.events, |reply| Event::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
                reply,
            })
            .await,
        ),
        Command::SetDeviceName { name } => Outcome::Reply(
            request(&context.events, |reply| Event::SetDeviceName {
                name,
                reply,
            })
            .await,
        ),
        Command::Away => {
            Outcome::Reply(request(&context.events, |reply| Event::Away { reply }).await)
        }
        Command::ResumeNetwork => {
            Outcome::Reply(request(&context.events, |reply| Event::ResumeNetwork { reply }).await)
        }

        // Focus and manual input routing.
        Command::TakeFocus => {
            Outcome::Reply(request(&context.events, |reply| Event::TakeFocus { reply }).await)
        }
        Command::Operate { target } => {
            Outcome::Reply(request(&context.events, |reply| Event::Operate { target, reply }).await)
        }
        Command::ReleaseTarget => {
            Outcome::Reply(request(&context.events, |reply| Event::ReleaseTarget { reply }).await)
        }

        // Capture and edge hints.
        Command::Capture { enabled } => Outcome::Reply(
            request(&context.events, |reply| Event::Capture { enabled, reply }).await,
        ),
        Command::EdgePrepare => {
            let _ = context.events.send(Event::EdgePrepare).await;
            Outcome::Reply(Reply::ok("edge approach acknowledged", None))
        }
        Command::EdgeCancel => {
            let _ = context.events.send(Event::EdgeCancel).await;
            Outcome::Reply(Reply::ok("edge cancel acknowledged", None))
        }
        command @ Command::Edge { .. } => edge(command, context).await,

        // Clipboard.
        Command::ClipboardSubscribe => Outcome::ClipboardSubscription,
        Command::ClipboardLocal { message } => {
            Outcome::Reply(clipboard_local(context, message).await)
        }

        // Receiver-local settings.
        Command::UpdateSettings { patch } => {
            if cfg!(windows)
                && privileged_windows_opt_in(&patch)
                && !control_peer_is_elevated(&context.peer)
            {
                return Outcome::Reply(Reply::coded(
                    ReplyCode::SettingsRejected,
                    "enabling Windows admin-window or lock-screen input requires an elevated control client",
                ));
            }
            Outcome::Reply(
                request(&context.events, |reply| Event::UpdateSettings {
                    patch,
                    reply,
                })
                .await,
            )
        }

        // Diagnostics and daemon lifecycle.
        Command::ReadNodeLog { max_lines } => Outcome::Reply(read_node_log(max_lines)),
        Command::FeatureUnavailable { feature } => Outcome::Reply(
            Reply::coded(
                ReplyCode::NotImplemented,
                format!("{feature} is not implemented yet"),
            )
            .with_param("feature", feature),
        ),
        Command::Reconnect => {
            Outcome::Reply(request(&context.events, |reply| Event::Reconnect { reply }).await)
        }
        Command::Shutdown => {
            if let Some(reply) = service_mode_shutdown_reply(context.service_mode) {
                Outcome::Reply(reply)
            } else {
                Outcome::Reply(request(&context.events, |reply| Event::Shutdown { reply }).await)
            }
        }
    }
}

fn service_mode_shutdown_reply(service_mode: bool) -> Option<Reply> {
    service_mode.then(|| {
        Reply::error(
            "shutdown is managed by the Windows Service Control Manager for the Limina service",
        )
    })
}

fn read_node_log(max_lines: u16) -> Reply {
    let Some(path) = std::env::var_os("LIMINA_LOG_FILE") else {
        return Reply::coded(
            ReplyCode::NotImplemented,
            "node log file is unavailable in this mode",
        );
    };
    let lines = usize::from(max_lines.clamp(1, 400));
    match read_log_tail(std::path::Path::new(&path), 64 * 1024, lines) {
        Ok(Some(tail)) => Reply::ok(tail, None),
        Ok(None) => Reply::error("node log file is unavailable"),
        Err(err) => Reply::error(format!("node log unavailable: {err}")),
    }
}

fn read_log_tail(
    path: &std::path::Path,
    max_bytes: u64,
    max_lines: usize,
) -> std::io::Result<Option<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut length = file.metadata()?.len();
    let mut start = length.saturating_sub(max_bytes);
    let read_bounded = |file: &mut std::fs::File, start: u64| -> std::io::Result<Vec<u8>> {
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity(max_bytes.min(usize::MAX as u64) as usize);
        (&mut *file).take(max_bytes).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let mut bytes = read_bounded(&mut file, start)?;
    if bytes.is_empty() && start > 0 {
        // The log may have been truncated between metadata() and the seek.
        length = file.metadata()?.len();
        start = length.saturating_sub(max_bytes);
        bytes = read_bounded(&mut file, start)?;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > 0 {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        text.as_ref()
    };
    Ok(Some(tail_lines(text, max_lines)))
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn privileged_windows_opt_in(patch: &SettingsPatch) -> bool {
    patch.allow_admin_windows == Some(true)
        || patch.remote_unlock == Some(true)
        || patch.remote_unlock_keep_after_unlock == Some(true)
}

fn control_peer_is_elevated(peer: &PeerIdentity) -> bool {
    #[cfg(windows)]
    {
        return peer
            .pid
            .and_then(|pid| limina_ipc::process_is_elevated(pid).ok())
            .unwrap_or(false);
    }
    #[cfg(not(windows))]
    {
        let _ = peer;
        true
    }
}

fn status(context: &CommandContext) -> Reply {
    Reply::ok(
        "status",
        context.status.lock().ok().map(|status| status.clone()),
    )
}

fn report_outputs(context: &CommandContext, outputs: Vec<OutputAnnounce>) -> Reply {
    let mut graph = context.layout.lock().expect("layout mutex");
    if graph.outputs() == outputs.as_slice() {
        // KWin can re-report identical geometry on cursor movement.
        // Do not bump the revision or synchronously rewrite disk.
        return Reply::ok("outputs unchanged", None);
    }
    let output_ids: std::collections::HashSet<u16> =
        outputs.iter().map(|output| output.id).collect();
    let edges = graph
        .edges()
        .iter()
        .filter(|edge| output_ids.contains(&edge.from_output))
        .cloned()
        .collect();
    match graph.set(outputs, edges) {
        Ok(()) => {
            let announcement = graph.announcement();
            let _ = persist_layout(&context.layout_path, &announcement);
            if let Ok(mut status) = context.status.lock() {
                status.layout_revision = Some(announcement.revision);
                status.layout = Some(announcement.clone());
            }
            let _ = context.events.try_send(Event::OutputsReported {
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

fn apply_layout(context: &CommandContext, announce: LayoutAnnounce) -> Reply {
    let mut graph = context.layout.lock().expect("layout mutex");
    match graph.set(announce.outputs, announce.edges) {
        Ok(()) => {
            let announcement = graph.announcement();
            if let Err(err) = persist_layout(&context.layout_path, &announcement) {
                Reply::coded(
                    ReplyCode::LayoutNotPersisted,
                    format!("layout not persisted: {err}"),
                )
            } else {
                if let Ok(mut status) = context.status.lock() {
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

async fn edge(command: Command, context: &CommandContext) -> Outcome {
    let (side, along) = match (command.side(), command.along()) {
        (Some(side), Some(along)) => (side, along),
        _ => {
            return Outcome::Close(Reply::coded(
                ReplyCode::InvalidEdgeHint,
                "invalid edge hint",
            ));
        }
    };
    let output = command.output();
    Outcome::Reply(
        request(&context.events, |reply| Event::Edge {
            output,
            side,
            along,
            reply,
        })
        .await,
    )
}

async fn clipboard_local(context: &CommandContext, message: ClipboardMessage) -> Reply {
    if !message.validate() {
        Reply::coded(ReplyCode::InvalidCommand, "invalid clipboard payload")
    } else if context
        .events
        .send(Event::ClipboardLocal { message })
        .await
        .is_err()
    {
        daemon_stopped()
    } else {
        Reply::ok("clipboard queued", None)
    }
}

/// Forward a command to the runtime event loop and wait for its reply.
async fn request(
    events: &mpsc::Sender<Event>,
    event: impl FnOnce(oneshot::Sender<Reply>) -> Event,
) -> Reply {
    let (tx, rx) = oneshot::channel();
    if events.send(event(tx)).await.is_err() {
        daemon_stopped()
    } else {
        rx.await.unwrap_or_else(|_| daemon_stopped())
    }
}

fn daemon_stopped() -> Reply {
    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
}

#[cfg(test)]
mod tests {
    use super::{
        privileged_windows_opt_in, read_log_tail, service_mode_shutdown_reply, tail_lines,
    };
    use limina_ipc::SettingsPatch;
    use std::io::Write;

    #[test]
    fn service_mode_rejects_ipc_shutdown_but_portable_mode_allows_it() {
        let rejected =
            service_mode_shutdown_reply(true).expect("service mode must reject shutdown");
        assert!(!rejected.ok);
        assert!(rejected.message.contains("Service Control Manager"));
        assert!(service_mode_shutdown_reply(false).is_none());
    }

    #[test]
    fn tail_lines_keeps_only_the_requested_history() {
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc");
        assert_eq!(tail_lines("only", 10), "only");
        assert_eq!(tail_lines("", 3), "");
    }

    #[test]
    fn read_log_tail_is_bounded_and_handles_missing_and_partial_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("node.log");
        assert_eq!(read_log_tail(&path, 64, 3).expect("missing"), None);
        let mut file = std::fs::File::create(&path).expect("create");
        for index in 0..2000 {
            writeln!(file, "line-{index}").expect("write");
        }
        drop(file);
        let tail = read_log_tail(&path, 128, 3)
            .expect("read")
            .expect("present");
        assert!(
            tail.starts_with("line-1997\nline-1998\nline-1999"),
            "{tail}"
        );
        assert!(!tail.contains("line-0\n"));
        let mut file = std::fs::File::options()
            .append(true)
            .open(&path)
            .expect("open");
        writeln!(file, "final").expect("append");
        drop(file);
        let tail = read_log_tail(&path, 24, 2).expect("read").expect("present");
        assert_eq!(tail, "line-1999\nfinal");
    }

    #[test]
    fn privileged_windows_opt_in_detects_only_enabling_patches() {
        assert!(!privileged_windows_opt_in(&SettingsPatch::default()));
        assert!(privileged_windows_opt_in(&SettingsPatch {
            allow_admin_windows: Some(true),
            ..SettingsPatch::default()
        }));
        assert!(privileged_windows_opt_in(&SettingsPatch {
            remote_unlock: Some(true),
            ..SettingsPatch::default()
        }));
        assert!(privileged_windows_opt_in(&SettingsPatch {
            remote_unlock_keep_after_unlock: Some(true),
            ..SettingsPatch::default()
        }));
        assert!(
            !privileged_windows_opt_in(&SettingsPatch {
                remote_unlock_grace_ms: Some(120_000),
                ..SettingsPatch::default()
            }),
            "tuning the grace period does not enable privileged input"
        );
        assert!(!privileged_windows_opt_in(&SettingsPatch {
            allow_admin_windows: Some(false),
            remote_unlock: Some(false),
            remote_unlock_keep_after_unlock: Some(false),
            ..SettingsPatch::default()
        }));
    }
}
