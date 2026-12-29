//! Control command handlers grouped by domain.
//!
//! `handle_control` owns the connection: it enforces the line cap, decodes one
//! command at a time, and writes the reply before reading again. Everything
//! that only reads or mutates daemon state lives here so the transport loop
//! stays a thin dispatch.

use crate::status_feed::StatusFeed;
use std::sync::{Arc, Mutex};

use limina_ipc::{
    ClipboardEvent, Command, DirectFileEvent, DirectFileReceiveEvent, IPC_PROTOCOL_VERSION,
    PeerIdentity, Reply, ReplyCode, SettingsPatch, version_mismatch_reply,
};
use limina_layout::Layout;
use limina_proto::OutputAnnounce;
use tokio::sync::{mpsc, oneshot};

use crate::audit::{self, AuditLog};
use crate::bulk::{BulkCoordinator, BulkRoute, BulkUpgrade, ClipboardGateState};
use crate::direct_send::{DIRECT_EVENT_CHANNEL_CAPACITY, SenderSubscriptionGuard};
use crate::events::Event;
use crate::pairing::PairingService;

/// Daemon state a control command may touch.
pub(super) struct CommandContext {
    pub(super) status: Arc<StatusFeed>,
    pub(super) layout: Arc<Mutex<Layout>>,
    pub(super) pairing: Arc<PairingService>,
    pub(super) events: mpsc::Sender<Event>,
    pub(super) peer: PeerIdentity,
    pub(super) service_mode: bool,
    pub(super) audit: Option<Arc<AuditLog>>,
    pub(super) bulk: Arc<BulkCoordinator>,
    pub(super) clipboard_gate: tokio::sync::watch::Receiver<ClipboardGateState>,
    pub(super) clipboard_events: tokio::sync::broadcast::Sender<ClipboardEvent>,
    pub(super) direct: crate::direct_send::DirectSendCoordinator,
}

/// How the transport loop finishes a command.
pub(super) enum Outcome {
    /// Write the reply and keep reading commands.
    Reply(Reply),
    /// Write the reply and close the connection.
    Close(Reply),
    /// Hand the connection to the clipboard subscription stream.
    ClipboardSubscription,
    /// Hand the connection to a direct-file sender event stream.
    DirectFileSubscription {
        reply: Reply,
        events: mpsc::Receiver<DirectFileEvent>,
        guard: SenderSubscriptionGuard,
    },
    /// Hand the connection to a direct-file receiver event stream.
    DirectFileReceiveSubscription {
        reply: Reply,
        events: tokio::sync::broadcast::Receiver<DirectFileReceiveEvent>,
        replay: Vec<DirectFileReceiveEvent>,
    },
    /// Hand the connection to the authoritative status subscription stream.
    StatusSubscription,
    /// Acknowledge `OpenBulkStream` and relay the upgraded binary connection.
    BulkUpgrade(Box<BulkUpgrade>),
}

/// Dispatch one decoded command to its domain handler.
pub(super) async fn execute(command: Command, context: &CommandContext) -> Outcome {
    let kind = audit::command_kind(&command);
    if let Some(operation) = kind
        && let Some(log) = context.audit.as_ref()
        && let Err(err) = log.control_start(operation)
    {
        tracing::error!(%err, operation, "security audit unavailable; refusing command");
        return Outcome::Close(Reply::error("security audit unavailable"));
    }
    let outcome = execute_inner(command, context).await;
    if let Some(operation) = kind
        && let Some(log) = context.audit.as_ref()
    {
        let (result, code) = match &outcome {
            Outcome::Reply(reply) | Outcome::Close(reply) => (audit::outcome_of(reply), reply.code),
            Outcome::BulkUpgrade(upgrade) => {
                (audit::outcome_of(&upgrade.reply), upgrade.reply.code)
            }
            Outcome::DirectFileSubscription { reply, .. }
            | Outcome::DirectFileReceiveSubscription { reply, .. } => {
                (audit::outcome_of(reply), reply.code)
            }
            Outcome::ClipboardSubscription | Outcome::StatusSubscription => ("accepted", None),
        };
        if let Err(err) = log.control_command(operation, result, code) {
            tracing::warn!(%err, "control audit write failed");
        }
    }
    outcome
}

async fn execute_inner(command: Command, context: &CommandContext) -> Outcome {
    match command {
        // Protocol greeting and status streams.
        Command::Hello {
            ipc_version,
            app_version,
        } => Outcome::Reply(if ipc_version == IPC_PROTOCOL_VERSION {
            Reply::ok(format!("hello from Limina ({app_version})"), None)
        } else {
            version_mismatch_reply(Some(ipc_version))
        }),
        Command::StatusSubscribe => Outcome::StatusSubscription,
        Command::IdentifyScreen { target, output } => Outcome::Reply(
            request(&context.events, |reply| Event::IdentifyScreen {
                target,
                output,
                reply,
            })
            .await,
        ),
        Command::SetEdgeSuppress { suppressed } => Outcome::Reply(
            request(&context.events, |reply| Event::SetEdgeSuppress {
                suppressed,
                reply,
            })
            .await,
        ),
        Command::SetGameMode { enabled } => Outcome::Reply(
            request(&context.events, |reply| Event::SetGameMode {
                enabled,
                reply,
            })
            .await,
        ),
        // Status and output reporting.
        Command::Status => Outcome::Reply(status(context)),
        Command::ReportOutputs { outputs } => {
            Outcome::Reply(report_outputs(context, outputs).await)
        }
        Command::ReportTouchpadPrefs {
            tap_to_click,
            natural_scroll,
        } => {
            if context
                .events
                .send(Event::TouchpadPrefsReported {
                    tap_to_click,
                    natural_scroll,
                })
                .await
                .is_err()
            {
                return Outcome::Close(Reply::error("daemon event loop stopped"));
            }
            Outcome::Reply(Reply::ok("touchpad preferences reported", None))
        }

        // Pairing.
        Command::PairStart { listen, intent } => Outcome::Reply(
            context
                .pairing
                .start_with_target(listen.as_deref(), intent)
                .await,
        ),
        Command::PairConnect {
            connect,
            code,
            name,
            expected_peer_id,
            expected_session_id,
            intent,
        } => Outcome::Reply(
            context
                .pairing
                .connect_with_target(
                    &connect,
                    &code,
                    name.as_deref(),
                    expected_peer_id,
                    expected_session_id.as_deref(),
                    intent,
                )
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
        Command::NetworkRemoveMember {
            network_id,
            peer_id,
        } => Outcome::Reply(
            request(&context.events, |reply| Event::NetworkRemoveMember {
                network_id,
                peer_id,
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
        Command::SetPeerPinnedAddress { peer_id, address } => Outcome::Reply(
            request(&context.events, |reply| Event::SetPeerPinnedAddress {
                peer_id,
                address,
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
        command @ Command::EdgePosition { .. } => edge_position(command, context).await,
        Command::CalibrationOpen { session } => {
            let _ = context
                .events
                .send(Event::CalibrationOpen { session })
                .await;
            Outcome::Reply(Reply::ok("calibration session", None))
        }
        Command::CalibrationDraft {
            session,
            seam,
            start,
            end,
            revision,
        } => {
            if start >= end || end > 1000 {
                return Outcome::Reply(Reply::error("invalid calibration range"));
            }
            let _ = context
                .events
                .send(Event::CalibrationDraft {
                    session,
                    seam,
                    start,
                    end,
                    revision,
                })
                .await;
            Outcome::Reply(Reply::ok("calibration draft", None))
        }
        Command::CalibrationPointer {
            session,
            output,
            x_norm,
            y_norm,
        } => {
            if x_norm > 1000 || y_norm > 1000 {
                return Outcome::Reply(Reply::error("invalid calibration pointer"));
            }
            let _ = context
                .events
                .send(Event::CalibrationPointer {
                    session,
                    output,
                    x_norm,
                    y_norm,
                })
                .await;
            Outcome::Reply(Reply::ok("calibration pointer", None))
        }
        Command::CalibrationGesture { session, dragging } => {
            let _ = context
                .events
                .send(Event::CalibrationGesture { session, dragging })
                .await;
            Outcome::Reply(Reply::ok("calibration gesture", None))
        }
        Command::CalibrationAction { session, action } => {
            if !matches!(action.as_str(), "save" | "reset" | "cancel") {
                return Outcome::Reply(Reply::error("invalid calibration action"));
            }
            let _ = context
                .events
                .send(Event::CalibrationAction { session, action })
                .await;
            Outcome::Reply(Reply::ok("calibration action", None))
        }

        // Clipboard.
        Command::ClipboardSubscribe => {
            if clipboard_sharing_enabled(context) {
                Outcome::ClipboardSubscription
            } else {
                Outcome::Reply(clipboard_disabled())
            }
        }
        Command::ClipboardAnnounce { announce } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardLocalAnnounce {
                announce,
                reply,
            })
            .await,
        ),
        Command::ClipboardRevoke { revoke } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardLocalRevoke {
                revoke,
                reply,
            })
            .await,
        ),
        Command::ClipboardPendingOffer { pending } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardPendingOffer {
                pending,
                reply,
            })
            .await,
        ),
        Command::ClipboardAcceptOffer { offer_id } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardAcceptOffer {
                offer_id,
                reply,
            })
            .await,
        ),
        Command::ClipboardDeclineOffer { offer_id } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardDeclineOffer {
                offer_id,
                reply,
            })
            .await,
        ),
        Command::ClipboardTransferProgress { progress } => Outcome::Reply(
            request(&context.events, |reply| Event::ClipboardTransferProgress {
                progress,
                reply,
            })
            .await,
        ),
        Command::DirectFileOfferSubscribe {
            target_peer,
            offer_id,
            file_summary,
        } => {
            let (events_tx, events_rx) = mpsc::channel(DIRECT_EVENT_CHANNEL_CAPACITY);
            let reply = request(&context.events, |reply| Event::DirectFileOfferSubscribe {
                target_peer,
                offer_id,
                file_summary,
                events: events_tx,
                reply,
            })
            .await;
            if reply.ok {
                let guard = context.direct.sender_guard(offer_id);
                Outcome::DirectFileSubscription {
                    reply,
                    events: events_rx,
                    guard,
                }
            } else {
                Outcome::Reply(reply)
            }
        }
        Command::DirectFileReceiveSubscribe => {
            let (events, replay) = context.direct.subscribe_receive_with_replay();
            Outcome::DirectFileReceiveSubscription {
                reply: Reply::ok("direct file receive subscribed", None),
                events,
                replay,
            }
        }
        Command::RespondDirectFileOffer {
            offer_id,
            accepted,
            reason,
        } => Outcome::Reply(
            request(&context.events, |reply| Event::RespondDirectFileOffer {
                offer_id,
                accepted,
                reason,
                reply,
            })
            .await,
        ),
        Command::OpenBulkStream {
            transfer_id,
            role,
            max_bytes,
        } => {
            let direct = context
                .direct
                .open_bulk(transfer_id, role.clone(), max_bytes)
                .await;
            let result = match direct {
                Ok(Some(upgrade)) => Ok(upgrade),
                Ok(None) => {
                    context
                        .bulk
                        .prepare_open(transfer_id, role, max_bytes, context.clipboard_gate.clone())
                        .await
                }
                Err(message) => Err(message),
            };
            match result {
                Ok(upgrade) => Outcome::BulkUpgrade(Box::new(upgrade)),
                Err(message) => Outcome::Reply(Reply::error(message)),
            }
        }
        Command::CancelTransfer { transfer_id } => {
            if let Some((route, offer_id, _)) = context.bulk.transfer_info(transfer_id) {
                match route {
                    BulkRoute::Direct => context
                        .direct
                        .notify_transfer_cancelled(offer_id, transfer_id),
                    BulkRoute::Clipboard => {
                        let _ = context
                            .clipboard_events
                            .send(ClipboardEvent::TransferCancelled { transfer_id });
                    }
                }
            } else {
                let _ = context
                    .clipboard_events
                    .send(ClipboardEvent::TransferCancelled { transfer_id });
            }
            context
                .bulk
                .cancel_transfer(transfer_id, limina_mesh::CLOSE_USER_CANCELLED)
                .await;
            Outcome::Reply(Reply::ok("transfer cancelled", None))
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
        Command::Reconnect => {
            Outcome::Reply(request(&context.events, |reply| Event::Reconnect { reply }).await)
        }
        Command::PrepareQuit => {
            Outcome::Reply(request(&context.events, |reply| Event::PrepareQuit { reply }).await)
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
        || patch.remote_sas == Some(true)
}

fn control_peer_is_elevated(peer: &PeerIdentity) -> bool {
    #[cfg(windows)]
    {
        peer.pid
            .and_then(|pid| limina_ipc::process_is_elevated(pid).ok())
            .unwrap_or(false)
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

async fn report_outputs(context: &CommandContext, outputs: Vec<OutputAnnounce>) -> Reply {
    {
        let graph = context
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if graph.outputs() == outputs.as_slice() {
            // KWin can re-report identical geometry on cursor movement.
            // Do not bump the revision or synchronously rewrite disk.
            return Reply::ok("outputs unchanged", None);
        }
    }
    // Validate before emitting; the runtime event handler is the single
    // owner that mutates the layout graph and detects dropped edges.
    let mut probe = limina_layout::Layout::new();
    if let Err(err) = probe.set(outputs.clone(), Vec::new()) {
        return Reply::coded(
            ReplyCode::OutputsRejected,
            format!("outputs rejected: {err:?}"),
        );
    }
    if context
        .events
        .send(Event::OutputsReported {
            revision: 0,
            outputs,
        })
        .await
        .is_err()
    {
        return daemon_stopped();
    }
    Reply::ok("outputs updated", None)
}

async fn edge_position(command: Command, context: &CommandContext) -> Outcome {
    let (side, along) = match (command.side(), command.along()) {
        (Some(side), Some(along)) => (side, along),
        _ => {
            return Outcome::Reply(Reply::coded(
                ReplyCode::InvalidEdgeHint,
                "invalid edge position",
            ));
        }
    };
    let output = command.output();
    let position = command.position();
    if context
        .events
        .send(Event::EdgePosition {
            output,
            side,
            along,
            position,
        })
        .await
        .is_err()
    {
        return Outcome::Reply(daemon_stopped());
    }
    Outcome::Reply(Reply::ok("edge position updated", None))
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
    let position = command.position();
    Outcome::Reply(
        request(&context.events, |reply| Event::Edge {
            output,
            side,
            along,
            position,
            reply,
        })
        .await,
    )
}

fn clipboard_sharing_enabled(context: &CommandContext) -> bool {
    context
        .status
        .lock()
        .map(|status| status.clipboard_enabled)
        .unwrap_or(false)
}

fn clipboard_disabled() -> Reply {
    Reply::error("clipboard sharing is disabled")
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

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use limina_config::{Identity, NetworkStore, PeerStore};
    use limina_ipc::{PeerIdentity, Status};
    use limina_layout::Layout;
    use limina_node::network::NetworkState;
    use tokio::sync::mpsc;

    use super::{Command, CommandContext, Outcome, execute};
    use crate::bulk::ClipboardGateState;
    use crate::events::Event;
    use crate::pairing::PairingService;
    use crate::status_feed::StatusFeed;

    struct RunningControl {
        client: limina_ipc::ControlClient,
        handler: tokio::task::JoinHandle<std::io::Result<()>>,
        status: Arc<StatusFeed>,
        feed: tokio::task::JoinHandle<()>,
        _test: TestControl,
    }

    async fn spawn_control_connection(test: TestControl) -> RunningControl {
        let socket = crate::control::test_control_path(test._dir.path());
        let mut listener = crate::control::bind_test_control(&socket)
            .await
            .expect("bind test control");
        let client = crate::control::connect_test_control(&socket)
            .await
            .expect("connect test control");
        let connection = listener.accept().await.expect("accept test control");
        let (_clipboard_gate_tx, clipboard_gate_rx) =
            tokio::sync::watch::channel(ClipboardGateState::opened());
        let status = test.context.status.clone();
        let (clipboard_events, _) = tokio::sync::broadcast::channel(8);
        let deps = crate::control::ControlDeps {
            clipboard_gate: clipboard_gate_rx,
            clipboard_events,
            direct: test.context.direct.clone(),
            bulk: test.context.bulk.clone(),
            shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let handler = tokio::spawn(crate::control::handle_control(
            connection,
            status.clone(),
            test.context.layout.clone(),
            test.context.pairing.clone(),
            test.context.events.clone(),
            deps,
            test.context.peer.clone(),
            false,
            test.context.audit.clone(),
        ));
        let feed = tokio::spawn(status.clone().run());
        RunningControl {
            client,
            handler,
            status,
            feed,
            _test: test,
        }
    }

    struct TestControl {
        context: CommandContext,
        events: mpsc::Receiver<Event>,
        _dir: tempfile::TempDir,
    }

    fn control_context(clipboard_enabled: bool) -> TestControl {
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = Arc::new(Identity::load_or_create(dir.path()).expect("identity"));
        let local = identity.peer_id();
        let peers = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peers"),
        ));
        let networks = Arc::new(Mutex::new(
            NetworkState::load(
                NetworkStore::load(dir.path().join("networks.toml")).expect("networks"),
                local,
            )
            .expect("network state"),
        ));
        let status = Arc::new(StatusFeed::new(Status {
            clipboard_enabled,
            ..Status::default()
        }));
        let (events, events_rx) = mpsc::channel(8);
        let pairing = Arc::new(PairingService {
            identity,
            store: peers,
            status: status.clone(),
            local,
            default_listen: "127.0.0.1:0".to_owned(),
            session_port: 0,
            task: Arc::new(Mutex::new(None)),
            events: events.clone(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks,
            local_name: Arc::new(Mutex::new("Desk".to_owned())),
            discovery_announcement: None,
            connect_cancel: Arc::new(Mutex::new(None)),
            install_token: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: Duration::from_secs(120),
            audit: None,
        });
        let (clipboard_events, _) = tokio::sync::broadcast::channel(8);
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let direct = crate::direct_send::DirectSendCoordinator::new(
            local,
            None,
            status.clone(),
            bulk.clone(),
        );
        let context = CommandContext {
            status,
            layout: Arc::new(Mutex::new(Layout::default())),
            pairing,
            events,
            peer: PeerIdentity::default(),
            service_mode: false,
            audit: None,
            bulk,
            clipboard_gate: tokio::sync::watch::channel(ClipboardGateState::opened()).1,
            clipboard_events,
            direct,
        };
        TestControl {
            context,
            events: events_rx,
            _dir: dir,
        }
    }

    #[tokio::test]
    async fn cancel_transfer_broadcasts_clipboard_event() {
        let test = control_context(true);
        let mut events = test.context.clipboard_events.subscribe();
        let outcome = execute(
            Command::CancelTransfer {
                transfer_id: [9; 16],
            },
            &test.context,
        )
        .await;
        assert!(matches!(outcome, Outcome::Reply(reply) if reply.ok));
        assert!(matches!(
            events.try_recv(),
            Ok(limina_ipc::ClipboardEvent::TransferCancelled { transfer_id }) if transfer_id == [9; 16]
        ));
    }

    #[tokio::test]
    async fn clipboard_subscribe_requires_clipboard_sharing() {
        let test = control_context(false);
        assert!(matches!(
            execute(Command::ClipboardSubscribe, &test.context).await,
            Outcome::Reply(_)
        ));
        let enabled = control_context(true);
        assert!(matches!(
            execute(Command::ClipboardSubscribe, &enabled.context).await,
            Outcome::ClipboardSubscription
        ));
    }

    #[tokio::test]
    async fn direct_file_receive_subscribe_streams_without_clipboard_mode() {
        use limina_ipc::{DirectFileReceiveEvent, PendingDirectOffer};
        use limina_proto::{DirectFileOffer, PeerId};

        let test = control_context(false);
        let outcome = execute(Command::DirectFileReceiveSubscribe, &test.context).await;
        let Outcome::DirectFileReceiveSubscription {
            reply,
            mut events,
            replay,
        } = outcome
        else {
            panic!("expected direct receive subscription");
        };
        assert!(reply.ok, "{}", reply.message);
        assert!(replay.is_empty());
        let peer = PeerId([0x66; 16]);
        let offer = DirectFileOffer {
            offer_id: [0x12; 16],
            origin: peer,
            file_summary: limina_proto::FileOfferSummary {
                entries: 1,
                total_bytes: 8,
                skipped_symlinks: 0,
                preview_names: vec!["a.bin".to_owned()],
            },
        };
        test.context
            .direct
            .handle_offer(peer, offer, "desk".to_owned(), true, false)
            .await;
        let event = events.try_recv().expect("direct receive event");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Offer { offer: PendingDirectOffer { offer_id, .. } }
                if offer_id == [0x12; 16]
        ));
        assert_eq!(
            test.context.status.snapshot().pending_direct_offers.len(),
            1
        );
        test.context
            .direct
            .respond_offer([0x12; 16], false, Some("no".to_owned()), true)
            .await
            .expect("decline direct offer");
        let revoke = events.try_recv().expect("direct revoke event");
        assert!(matches!(
            revoke,
            DirectFileReceiveEvent::Revoke { offer_id } if offer_id == [0x12; 16]
        ));
        assert!(
            test.context
                .status
                .snapshot()
                .pending_direct_offers
                .is_empty()
        );
    }

    #[tokio::test]
    async fn direct_file_receive_subscribe_replays_pending_and_accepted_offers() {
        use limina_ipc::DirectFileReceiveEvent;
        use limina_proto::{DirectFileOffer, FileOfferSummary, PeerId};

        let test = control_context(false);
        let peer = PeerId([0x68; 16]);
        let pending_id = [0x13; 16];
        let accepted_id = [0x14; 16];
        for offer_id in [pending_id, accepted_id] {
            test.context
                .direct
                .handle_offer(
                    peer,
                    DirectFileOffer {
                        offer_id,
                        origin: peer,
                        file_summary: FileOfferSummary {
                            entries: 1,
                            total_bytes: 5,
                            skipped_symlinks: 0,
                            preview_names: vec!["a.bin".to_owned()],
                        },
                    },
                    "desk".to_owned(),
                    true,
                    false,
                )
                .await;
        }
        test.context
            .direct
            .respond_offer(accepted_id, true, None, true)
            .await
            .expect("accept direct offer");
        let outcome = execute(Command::DirectFileReceiveSubscribe, &test.context).await;
        let Outcome::DirectFileReceiveSubscription { reply, replay, .. } = outcome else {
            panic!("expected direct receive subscription");
        };
        assert!(reply.ok, "{}", reply.message);
        assert_eq!(replay.len(), 2);
        assert!(replay.iter().any(|event| matches!(
            event,
            DirectFileReceiveEvent::Offer { offer } if offer.offer_id == pending_id
        )));
        assert!(replay.iter().any(|event| matches!(
            event,
            DirectFileReceiveEvent::DownloadGranted { offer } if offer.offer_id == accepted_id
        )));
    }

    #[tokio::test]
    async fn direct_file_offer_subscribe_rejects_invalid_inputs_as_replies() {
        use limina_ipc::Reply;
        use limina_proto::FileOfferSummary;

        let mut test = control_context(false);
        let summary = FileOfferSummary {
            entries: 1,
            total_bytes: 4,
            skipped_symlinks: 0,
            preview_names: Vec::new(),
        };
        let TestControl {
            context, events, ..
        } = &mut test;
        let (outcome, ()) = tokio::join!(
            execute(
                Command::DirectFileOfferSubscribe {
                    target_peer: "not-a-peer".to_owned(),
                    offer_id: [0x21; 16],
                    file_summary: summary,
                },
                context,
            ),
            async {
                match events.recv().await.expect("direct offer subscribe event") {
                    Event::DirectFileOfferSubscribe { reply, .. } => {
                        reply
                            .send(Reply::error("invalid target peer id"))
                            .expect("reply channel");
                    }
                    _ => panic!("expected DirectFileOfferSubscribe event"),
                }
            }
        );
        match outcome {
            Outcome::Reply(reply) => assert!(!reply.ok),
            _ => panic!("invalid direct subscribe must not upgrade connection"),
        }
    }

    #[tokio::test]
    async fn direct_file_offer_subscribe_success_returns_sender_subscription() {
        use limina_ipc::Reply;
        use limina_proto::FileOfferSummary;

        let mut test = control_context(false);
        let TestControl {
            context, events, ..
        } = &mut test;
        let (outcome, ()) = tokio::join!(
            execute(
                Command::DirectFileOfferSubscribe {
                    target_peer: "03030303030303030303030303030303".to_owned(),
                    offer_id: [0x22; 16],
                    file_summary: FileOfferSummary {
                        entries: 1,
                        total_bytes: 4,
                        skipped_symlinks: 0,
                        preview_names: Vec::new(),
                    },
                },
                context,
            ),
            async {
                match events.recv().await.expect("direct offer subscribe event") {
                    Event::DirectFileOfferSubscribe { reply, .. } => {
                        reply
                            .send(Reply::ok("direct file offer subscribed", None))
                            .expect("reply channel");
                    }
                    _ => panic!("expected DirectFileOfferSubscribe event"),
                }
            }
        );
        let Outcome::DirectFileSubscription {
            reply,
            mut events,
            guard,
        } = outcome
        else {
            panic!("expected direct sender subscription");
        };
        assert!(reply.ok, "{}", reply.message);
        assert!(events.try_recv().is_err());
        drop(guard);
    }

    #[tokio::test]
    async fn respond_direct_file_offer_unknown_fails_without_closing() {
        let mut test = control_context(false);
        let TestControl {
            context, events, ..
        } = &mut test;
        let (outcome, ()) = tokio::join!(
            execute(
                Command::RespondDirectFileOffer {
                    offer_id: [0x23; 16],
                    accepted: true,
                    reason: None,
                },
                context,
            ),
            async {
                match events.recv().await.expect("respond direct offer event") {
                    Event::RespondDirectFileOffer { reply, .. } => {
                        reply
                            .send(limina_ipc::Reply::error(
                                "unknown or expired direct file offer",
                            ))
                            .expect("reply channel");
                    }
                    _ => panic!("expected RespondDirectFileOffer event"),
                }
            }
        );
        match outcome {
            Outcome::Reply(reply) => assert!(!reply.ok),
            _ => panic!("unknown respond must return an error reply"),
        }
    }

    #[tokio::test]
    async fn prepare_quit_is_forwarded_even_in_service_mode() {
        let mut test = control_context(false);
        test.context.service_mode = true;
        let context = &test.context;
        let events = &mut test.events;
        let (outcome, ()) = tokio::join!(execute(Command::PrepareQuit, context), async {
            match events.recv().await.expect("prepare event") {
                Event::PrepareQuit { reply } => {
                    reply
                        .send(limina_ipc::Reply::ok("input released", None))
                        .expect("reply channel");
                }
                _ => panic!("PrepareQuit must forward the release event"),
            }
        });
        match outcome {
            Outcome::Reply(reply) => assert!(reply.ok, "{}", reply.message),
            _ => panic!("PrepareQuit must reply instead of closing"),
        }
    }

    #[tokio::test]
    async fn control_rejects_ipc_version_mismatch_with_version_code() {
        use limina_ipc::{IPC_PROTOCOL_VERSION, Reply, ReplyCode};
        let mut running = spawn_control_connection(control_context(false)).await;
        running
            .client
            .write_json_line(&Command::Hello {
                ipc_version: IPC_PROTOCOL_VERSION + 1,
                app_version: "older".to_owned(),
            })
            .await
            .expect("write mismatched hello");
        let mut line = String::new();
        assert!(
            running
                .client
                .read_line(&mut line)
                .await
                .expect("read reply")
                > 0
        );
        let reply: Reply = serde_json::from_str(line.trim()).expect("decode mismatch reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::VersionMismatch));
        assert!(reply.message.contains("version mismatch"));
        assert_eq!(
            reply.params.get("expected_ipc_version").map(String::as_str),
            Some(IPC_PROTOCOL_VERSION.to_string().as_str())
        );
        assert_eq!(
            reply.params.get("found_ipc_version").map(String::as_str),
            Some((IPC_PROTOCOL_VERSION + 1).to_string().as_str())
        );
        line.clear();
        assert_eq!(
            running
                .client
                .read_line(&mut line)
                .await
                .expect("connection closes"),
            0
        );
        running
            .handler
            .await
            .expect("handler joins")
            .expect("handler ok");
        running.feed.abort();
        let _ = running.feed.await;
    }

    #[tokio::test]
    async fn control_requires_hello_before_operational_commands() {
        use limina_ipc::{Reply, ReplyCode};
        let mut running = spawn_control_connection(control_context(false)).await;
        running
            .client
            .write_json_line(&Command::Status)
            .await
            .expect("write pre-handshake status");
        let mut line = String::new();
        assert!(
            running
                .client
                .read_line(&mut line)
                .await
                .expect("read reply")
                > 0
        );
        let reply: Reply = serde_json::from_str(line.trim()).expect("decode mismatch reply");
        assert_eq!(reply.code, Some(ReplyCode::VersionMismatch));
        line.clear();
        assert_eq!(
            running
                .client
                .read_line(&mut line)
                .await
                .expect("connection closes"),
            0
        );
        running
            .handler
            .await
            .expect("handler joins")
            .expect("handler ok");
        running.feed.abort();
        let _ = running.feed.await;
    }

    #[tokio::test]
    async fn status_subscription_pushes_changes_within_100ms_and_is_idle_silent() {
        use limina_ipc::{Reply, Status};
        use std::time::Instant;

        let mut running = spawn_control_connection(control_context(false)).await;
        let hello = running.client.handshake("test").await.expect("handshake");
        assert!(hello.ok, "{}", hello.message);
        running
            .client
            .write_json_line(&Command::StatusSubscribe)
            .await
            .expect("subscribe");

        let mut line = String::new();
        assert!(running.client.read_line(&mut line).await.expect("ack") > 0);
        let ack: Reply = serde_json::from_str(line.trim()).expect("decode ack");
        assert!(ack.ok, "{}", ack.message);
        assert_eq!(
            ack.status.as_ref().map(|status| status.connected),
            Some(false)
        );

        let changed_at = Instant::now();
        {
            let mut status = running.status.lock().expect("status mutex");
            status.connected = true;
            status.local_name = Some("pushed".to_owned());
        }
        running.status.mark_dirty();
        line.clear();
        tokio::time::timeout(
            Duration::from_millis(100),
            running.client.read_line(&mut line),
        )
        .await
        .expect("status push must arrive within 100ms")
        .expect("read pushed status");
        assert!(
            changed_at.elapsed() < Duration::from_millis(100),
            "status push took {:?}",
            changed_at.elapsed()
        );
        let pushed: Status = serde_json::from_str(line.trim()).expect("decode raw status");
        assert!(pushed.connected);
        assert_eq!(pushed.local_name.as_deref(), Some("pushed"));

        let idle_at = Instant::now();
        line.clear();
        let idle =
            tokio::time::timeout(Duration::from_secs(3), running.client.read_line(&mut line)).await;
        assert!(
            idle.is_err(),
            "idle status stream pushed unexpectedly: {:?}",
            idle.ok().and_then(Result::ok)
        );
        assert!(idle_at.elapsed() >= Duration::from_secs(3));
        running.handler.abort();
        let _ = running.handler.await;
        running.feed.abort();
        let _ = running.feed.await;
    }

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
        assert!(!privileged_windows_opt_in(&SettingsPatch {
            allow_admin_windows: Some(false),
            remote_unlock: Some(false),
            ..SettingsPatch::default()
        }));
    }

    #[tokio::test]
    async fn edge_command_preserves_raw_position_and_report_outputs_defers_graph_mutation() {
        let mut test = control_context(false);
        let outputs = vec![limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 2160,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        match execute(
            Command::ReportOutputs {
                outputs: outputs.clone(),
            },
            &test.context,
        )
        .await
        {
            Outcome::Reply(reply) => assert!(reply.ok, "{}", reply.message),
            _ => panic!("ReportOutputs must reply"),
        }
        assert!(
            test.context
                .layout
                .lock()
                .expect("layout")
                .outputs()
                .is_empty(),
            "ReportOutputs must not pre-mutate the shared layout graph"
        );
        match test.events.try_recv().expect("outputs event") {
            Event::OutputsReported {
                outputs: reported, ..
            } => assert_eq!(reported, outputs),
            _ => panic!("expected OutputsReported event"),
        }

        let command = Command::Edge {
            output: 0,
            side: "right".to_owned(),
            x: 0,
            y: 15,
            width: 1920,
            height: 2160,
        };
        let mut future = Box::pin(super::edge(command, &test.context));
        let event = tokio::select! {
            event = test.events.recv() => event.expect("edge event"),
            outcome = &mut future => panic!(
                "edge command completed before reply: {:?}",
                match outcome { Outcome::Reply(reply) => reply.message, _ => "close".to_owned() }
            ),
        };
        match event {
            Event::Edge {
                position,
                along,
                reply,
                ..
            } => {
                assert_eq!(position, Some(15), "raw edge position must be preserved");
                assert_eq!(along, 6, "normalized along is still available");
                let _ = reply.send(limina_ipc::Reply::ok("ok", None));
            }
            _ => panic!("expected Event::Edge"),
        }
        assert!(matches!(
            future.await,
            Outcome::Reply(reply) if reply.ok
        ));
    }
}
