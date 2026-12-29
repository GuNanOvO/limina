use super::*;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;

use limina_clipboard::direct_file::{
    DirectFileClient, DirectSendOutcome, DirectSendTiming, max_bytes_for_mib, new_offer_id,
    send_direct_offer,
};
use limina_clipboard::file_transfer::{capture_files, progress_percent};

enum ControlJob {
    Pending {
        pending: PendingAction,
        command: Command,
    },
    UpdateSettings(SettingsPatch),
    SetDeviceName(String),
    SetPeerPinnedAddress {
        peer_id: String,
        address: Option<String>,
    },
    SetTopology {
        topology: limina_proto::TopologyAnnounce,
        expected_network_id: String,
        expected_revision: u64,
    },
    NetworkCreate,
    NetworkActivate(String),
    NetworkLeave(String),
    NetworkClose(String),
    NetworkRename(String),
    NetworkRemoveMember {
        network_id: String,
        peer_id: String,
    },
    IdentifyScreen {
        peer: String,
        output: u16,
    },
    CalibrationOpen {
        session: u64,
    },
    CalibrationGesture {
        session: u64,
        dragging: bool,
    },
    CalibrationAction {
        session: u64,
        action: String,
    },
    SetEdgeSuppress(bool),
    SetGameMode(bool),
    Capture {
        enabled: bool,
        generation: u64,
        auto_resume: bool,
    },
    ClipboardAcceptOffer([u8; 16]),
    ClipboardDeclineOffer([u8; 16]),
    ClipboardCancelTransfer([u8; 16]),
    RespondDirectFileOffer {
        offer_id: [u8; 16],
        accepted: bool,
    },
    SendDirectFiles {
        peer_id: String,
        paths: Vec<PathBuf>,
    },
}

#[derive(Debug, Clone)]
struct PendingCalibrationDraft {
    session: u64,
    start: u16,
    end: u16,
    revision: u64,
}

#[derive(Debug, Clone)]
struct PendingCalibrationPointer {
    session: u64,
    output: u16,
    x_norm: u16,
    y_norm: u16,
}

#[derive(Debug, Default)]
struct CalibrationOutbox {
    session: u64,
    drafts: HashMap<limina_layout::SeamKey, PendingCalibrationDraft>,
    pointer: Option<PendingCalibrationPointer>,
}

impl CalibrationOutbox {
    fn set_session(&mut self, session: u64) {
        if self.session != session {
            self.session = session;
            self.drafts.clear();
            self.pointer = None;
        }
    }

    fn push_draft(
        &mut self,
        session: u64,
        seam: limina_layout::SeamKey,
        start: u16,
        end: u16,
        revision: u64,
    ) {
        self.set_session(session);
        self.drafts.insert(
            seam,
            PendingCalibrationDraft {
                session,
                start,
                end,
                revision,
            },
        );
    }

    fn push_pointer(&mut self, session: u64, output: u16, x_norm: u16, y_norm: u16) {
        self.set_session(session);
        self.pointer = Some(PendingCalibrationPointer {
            session,
            output,
            x_norm,
            y_norm,
        });
    }

    fn clear_session(&mut self, session: u64) {
        if self.session == session {
            self.session = 0;
            self.drafts.clear();
            self.pointer = None;
        }
    }
}

async fn flush_calibration_outbox(
    socket: &Path,
    client: &mut Option<limina_ipc::ControlClient>,
    outbox: &Arc<Mutex<CalibrationOutbox>>,
) {
    let (drafts, pointer) = {
        let Ok(mut outbox) = outbox.lock() else {
            return;
        };
        outbox.session = 0;
        (std::mem::take(&mut outbox.drafts), outbox.pointer.take())
    };
    let mut drafts: Vec<(limina_layout::SeamKey, PendingCalibrationDraft)> =
        drafts.into_iter().collect();
    drafts.sort_by_key(|(seam, _)| {
        (
            seam.first.peer.0,
            seam.first.output,
            seam.first.side as u8,
            seam.second.peer.0,
            seam.second.output,
            seam.second.side as u8,
        )
    });
    for (seam, draft) in drafts {
        let _ = calibration_command(
            socket,
            client,
            &Command::CalibrationDraft {
                session: draft.session,
                seam,
                start: draft.start,
                end: draft.end,
                revision: draft.revision,
            },
        )
        .await;
    }
    if let Some(pointer) = pointer {
        let _ = calibration_command(
            socket,
            client,
            &Command::CalibrationPointer {
                session: pointer.session,
                output: pointer.output,
                x_norm: pointer.x_norm,
                y_norm: pointer.y_norm,
            },
        )
        .await;
    }
}

#[cfg(not(test))]
const STATUS_RETRY_DELAY: Duration = Duration::from_secs(1);
#[cfg(test)]
const STATUS_RETRY_DELAY: Duration = Duration::from_millis(20);

fn network_display_name(model: &Model, id: &str) -> String {
    model
        .server
        .status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(id))
        .map(|network| i18n::display_network_name(&network.name).to_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            let id = id.trim();
            if id.chars().count() > 8 {
                format!("{}…", id.chars().take(8).collect::<String>())
            } else {
                id.to_owned()
            }
        })
}

fn pairing_exit_needed(model: &Model) -> bool {
    model.pairing.is_some()
        || model.pairing_start_pending
        || (model.view == View::Pairing && model.busy)
}

fn cancel_pair_start(
    token: &mut u64,
    pending: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> bool {
    if pending.take().is_some() {
        *token = token.wrapping_add(1);
        true
    } else {
        false
    }
}

async fn leave_pairing_if_active(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    pairing_token: &mut u64,
    pairing_start_cancel: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> bool {
    let canceled_start = cancel_pair_start(pairing_token, pairing_start_cancel);
    let active = model
        .lock()
        .map(|model| pairing_exit_needed(&model))
        .unwrap_or(false);
    if active {
        *pairing_token = pairing_token.wrapping_add(1);
        cancel(socket, model).await;
    }
    canceled_start
}

const DISCOVERY_ROUND_DELAY: Duration = Duration::from_millis(300);
const DISCOVERY_ERROR_RETRY_DELAY: Duration = Duration::from_secs(1);

async fn cancel_pair_quiet(socket: &Path, model: &Arc<Mutex<Model>>) {
    let active = model
        .lock()
        .map(|model| pairing_exit_needed(&model))
        .unwrap_or(false);
    if active {
        let _ = control(socket, &Command::PairCancel).await;
        if let Ok(mut model) = model.lock() {
            model.busy = false;
            model.pairing_start_pending = false;
            model.pairing_stage = PairingStage::None;
            model.pairing = None;
            model.pairing_expired = false;
        }
    }
}

fn spawn_discovery_round(
    actions_tx: &tokio::sync::mpsc::UnboundedSender<Action>,
    token: u64,
    delay: Duration,
) {
    let actions_tx = actions_tx.clone();
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        match discover_round_peers().await {
            Ok(peers) => {
                for peer in &peers {
                    let _ = actions_tx.send(Action::DiscoveryPeer {
                        token,
                        peer: Box::new(peer.clone()),
                    });
                }
                let _ = actions_tx.send(Action::Discovered {
                    token,
                    result: Ok(peers),
                });
            }
            Err(err) => {
                let error = i18n::format(Key::ErrorDiscoveryFailed, &[("error", &err.to_string())]);
                let _ = actions_tx.send(Action::Discovered {
                    token,
                    result: Err(error),
                });
            }
        }
    });
}

async fn discover_round_peers() -> Result<Vec<limina_discovery::Discovered>, String> {
    let timeout = Duration::from_secs(2);
    let filter = limina_discovery::InterfaceFilter::from_env();
    let udp = limina_discovery::discover_with(limina_discovery::DiscoverOptions {
        timeout,
        target: None,
        filter: filter.clone(),
    });
    let mdns = limina_discovery::mdns::discover(timeout, &filter);
    let (udp_result, mdns_result) = tokio::join!(udp, mdns);
    merge_discovery_sources(
        udp_result.map_err(|err| err.to_string()),
        mdns_result.map_err(|err| err.to_string()),
    )
}

fn merge_discovery_sources(
    udp: Result<Vec<limina_discovery::Discovered>, String>,
    mdns: Result<Vec<limina_discovery::Discovered>, String>,
) -> Result<Vec<limina_discovery::Discovered>, String> {
    match (udp, mdns) {
        (Ok(mut peers), Ok(mdns_peers)) => {
            let _ = limina_discovery::mdns::merge_discovered(&mut peers, mdns_peers);
            Ok(peers)
        }
        (Ok(peers), Err(_)) => Ok(peers),
        (Err(_), Ok(mdns_peers)) => {
            let mut peers = Vec::new();
            let _ = limina_discovery::mdns::merge_discovered(&mut peers, mdns_peers);
            Ok(peers)
        }
        (Err(udp_err), Err(mdns_err)) => Err(format!("udp: {udp_err}; mdns: {mdns_err}")),
    }
}

pub(crate) fn read_log_tail(path: &Path, max_bytes: u64, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(log_tail(&String::from_utf8_lossy(&bytes), max_lines))
}

pub(crate) fn log_tail(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn apply_status_update(
    model: &Arc<Mutex<Model>>,
    status: Box<Status>,
    backend: Option<ControlBackend>,
) -> bool {
    #[cfg(windows)]
    let visual_cue = status
        .visual_cue
        .as_ref()
        .filter(|_| status.visual_cues)
        .cloned();
    let incoming_calibration = status.calibration_session.is_some();
    let retry_resume = model
        .lock()
        .map(|mut model| {
            apply_server_status(&mut model, *status, backend);
            if incoming_calibration && !model.visible {
                model.visible = true;
            }
            model.auto_resume_pending
                && !model.server.status.enabled
                && model.link_error.is_none()
                && !model.server.status.local_peer_id.is_empty()
        })
        .unwrap_or(false);
    #[cfg(windows)]
    crate::platform::notify_visual_cue(visual_cue.as_ref());
    retry_resume
}

const CONTROL_JOB_QUEUE: usize = 256;

async fn enqueue_auto_resume(
    control_tx: &tokio::sync::mpsc::Sender<ControlJob>,
    model: &Arc<Mutex<Model>>,
    resume_generation: &Arc<AtomicU64>,
    auto_resume_busy: &Arc<AtomicBool>,
) {
    if auto_resume_busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let wanted = model
        .lock()
        .map(|model| {
            model.auto_resume_pending
                && !model.server.status.enabled
                && model.link_error.is_none()
                && !model.server.status.local_peer_id.is_empty()
        })
        .unwrap_or(false);
    if !wanted {
        auto_resume_busy.store(false, Ordering::SeqCst);
        return;
    }
    if control_tx
        .send(ControlJob::Capture {
            enabled: true,
            generation: resume_generation.load(Ordering::SeqCst),
            auto_resume: true,
        })
        .await
        .is_err()
    {
        auto_resume_busy.store(false, Ordering::SeqCst);
    }
}

async fn send_direct_files_task(
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    repaint: Arc<Mutex<Option<RepaintHandle>>>,
    peer_id: String,
    paths: Vec<PathBuf>,
) {
    let (peer_label, max_file_mib) = match model.lock() {
        Ok(model) => {
            let label = DeviceDirectory::from_status(&model.server.status).label(&peer_id);
            (label, model.server.status.clipboard_max_file_mib)
        }
        Err(_) => return,
    };
    let offer_id = match new_offer_id() {
        Ok(offer_id) => offer_id,
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                model.error = Some(i18n::format(
                    Key::NoticeFilesSendFailed,
                    &[("error", &err.to_string())],
                ));
            }
            wake(&repaint, false);
            return;
        }
    };
    let max_bytes = max_bytes_for_mib(max_file_mib);
    let captured =
        tokio::task::spawn_blocking(move || capture_files(offer_id, &paths, max_bytes)).await;
    let offer = match captured {
        Ok(Ok(offer)) => offer,
        Ok(Err(err)) => {
            if let Ok(mut model) = model.lock() {
                model.error = Some(i18n::format(Key::NoticeFilesSendFailed, &[("error", &err)]));
            }
            wake(&repaint, false);
            return;
        }
        Err(_) => {
            if let Ok(mut model) = model.lock() {
                model.error = Some(i18n::format(
                    Key::NoticeFilesSendFailed,
                    &[("error", "file capture task failed")],
                ));
            }
            wake(&repaint, false);
            return;
        }
    };
    if let Ok(mut model) = model.lock() {
        model.error = None;
        model.notice = Some(i18n::format(Key::NoticeSendingFiles, &[("percent", "0")]));
    }
    wake(&repaint, false);
    let client = DirectFileClient::connect(&socket, env!("CARGO_PKG_VERSION"));
    let progress_model = Arc::clone(&model);
    let progress_repaint = Arc::clone(&repaint);
    let mut last_percent: Option<u8> = None;
    let outcome = send_direct_offer(
        &client,
        peer_id,
        &offer,
        DirectSendTiming::default(),
        |progress| {
            let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
            if last_percent == Some(percent) {
                return;
            }
            last_percent = Some(percent);
            if let Ok(mut model) = progress_model.lock() {
                model.error = None;
                model.notice = Some(i18n::format(
                    Key::NoticeSendingFiles,
                    &[("percent", &percent.to_string())],
                ));
            }
            wake(&progress_repaint, false);
        },
    )
    .await;
    if let Ok(mut model) = model.lock() {
        match outcome {
            Ok(DirectSendOutcome::Sent { .. }) => {
                model.error = None;
                model.notice = Some(i18n::format(
                    Key::NoticeFilesSent,
                    &[("device", &peer_label)],
                ));
            }
            Ok(DirectSendOutcome::Declined { reason }) => {
                let message = match reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    Some(reason) => format!(
                        "{} ({reason})",
                        i18n::format(Key::NoticeFilesDeclined, &[("device", &peer_label)],)
                    ),
                    None => i18n::format(Key::NoticeFilesDeclined, &[("device", &peer_label)]),
                };
                model.notice = None;
                model.error = Some(message);
            }
            Err(err) => {
                model.notice = None;
                model.error = Some(i18n::format(Key::NoticeFilesSendFailed, &[("error", &err)]));
            }
        }
    }
    wake(&repaint, false);
}

struct ControlTaskDeps {
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    repaint: Arc<Mutex<Option<RepaintHandle>>>,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
    resume_generation: Arc<AtomicU64>,
    auto_resume_busy: Arc<AtomicBool>,
    calibration_outbox: Arc<Mutex<CalibrationOutbox>>,
    calibration_wake: Arc<Notify>,
}

async fn run_control_task(
    deps: ControlTaskDeps,
    mut jobs: tokio::sync::mpsc::Receiver<ControlJob>,
) {
    let ControlTaskDeps {
        socket,
        model,
        repaint,
        actions_tx,
        resume_generation,
        auto_resume_busy,
        calibration_outbox,
        calibration_wake,
    } = deps;
    let mut calibration_client = None;
    loop {
        let job = tokio::select! {
            biased;
            maybe_job = jobs.recv() => match maybe_job {
                Some(job) => job,
                None => break,
            },
            _ = calibration_wake.notified() => {
                flush_calibration_outbox(&socket, &mut calibration_client, &calibration_outbox).await;
                continue;
            }
        };
        if matches!(
            &job,
            ControlJob::CalibrationAction { action, .. } if action == "save"
        ) {
            flush_calibration_outbox(&socket, &mut calibration_client, &calibration_outbox).await;
        }
        match job {
            ControlJob::Pending { pending, command } => {
                let result = control(&socket, &command).await;
                if let Ok(mut model) = model.lock() {
                    model.pending_action = None;
                    match result {
                        Ok(reply) if reply.ok => {
                            let status = reply.status.as_ref().unwrap_or(&model.server.status);
                            let notice = pending_action_success_notice(&pending, status);
                            model.error = None;
                            model.notice = Some(notice);
                        }
                        Ok(reply) => {
                            model.error = Some(reply_error_text(&reply));
                        }
                        Err(err) => {
                            model.error = Some(err);
                        }
                    }
                }
                refresh(&socket, &model).await;
                let _ = actions_tx.send(Action::PendingControlDone);
            }
            ControlJob::UpdateSettings(patch) => {
                update_settings(&socket, &model, patch).await;
            }
            ControlJob::ClipboardAcceptOffer(offer_id) => {
                let result = control(
                    &socket,
                    &Command::ClipboardAcceptOffer {
                        offer_id: Some(offer_id),
                    },
                )
                .await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => model.error = None,
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::ClipboardDeclineOffer(offer_id) => {
                let result = control(
                    &socket,
                    &Command::ClipboardDeclineOffer {
                        offer_id: Some(offer_id),
                    },
                )
                .await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => model.error = None,
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::ClipboardCancelTransfer(transfer_id) => {
                let result = control(&socket, &Command::CancelTransfer { transfer_id }).await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => model.error = None,
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::RespondDirectFileOffer { offer_id, accepted } => {
                let result = control(
                    &socket,
                    &Command::RespondDirectFileOffer {
                        offer_id,
                        accepted,
                        reason: None,
                    },
                )
                .await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => model.error = None,
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::SendDirectFiles { peer_id, paths } => {
                let task_socket = socket.clone();
                let task_model = Arc::clone(&model);
                let task_repaint = Arc::clone(&repaint);
                tokio::spawn(async move {
                    send_direct_files_task(task_socket, task_model, task_repaint, peer_id, paths)
                        .await;
                });
            }
            ControlJob::SetDeviceName(name) => {
                set_device_name(&socket, &model, name).await;
                refresh(&socket, &model).await;
            }
            ControlJob::SetPeerPinnedAddress { peer_id, address } => {
                set_peer_pinned_address(&socket, &model, peer_id, address).await;
                refresh(&socket, &model).await;
            }
            ControlJob::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => {
                let reset_network = expected_network_id.clone();
                let reset_revision = expected_revision;
                let result = control(
                    &socket,
                    &Command::SetTopology {
                        topology,
                        expected_network_id,
                        expected_revision,
                    },
                )
                .await;
                match result {
                    Ok(reply) if reply.ok => {
                        if let Ok(mut model) = model.lock() {
                            model.error = None;
                            model.notice = Some(t(Key::NoticeTopologyUpdated).to_owned());
                        }
                    }
                    Ok(reply) => set_topology_error(
                        &model,
                        reply_error_text(&reply),
                        reset_network,
                        reset_revision,
                    ),
                    Err(err) => set_topology_error(&model, err, reset_network, reset_revision),
                }
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkCreate => {
                let result = control(&socket, &Command::NetworkCreate { name: None }).await;
                match result {
                    Ok(reply) if reply.ok => {
                        if let Ok(mut model) = model.lock() {
                            model.error = None;
                            model.notice = Some(t(Key::NoticeNetworkCreated).to_owned());
                        }
                    }
                    Ok(reply) => set_error(&model, reply_error_text(&reply)),
                    Err(err) => set_error(&model, err),
                }
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkActivate(id) => {
                let label = model
                    .lock()
                    .map(|model| network_display_name(&model, &id))
                    .unwrap_or_else(|_| id.clone());
                let notice = i18n::format(Key::NoticeNetworkActivated, &[("network", &label)]);
                let result = control(&socket, &Command::NetworkActivate { id }).await;
                match result {
                    Ok(reply) if reply.ok => {
                        if let Ok(mut model) = model.lock() {
                            model.error = None;
                            model.notice = Some(notice);
                        }
                    }
                    Ok(reply) => set_error(&model, reply_error_text(&reply)),
                    Err(err) => set_error(&model, err),
                }
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkLeave(network) => {
                let label = model
                    .lock()
                    .map(|model| network_display_name(&model, &network))
                    .unwrap_or_else(|_| network.clone());
                let notice = i18n::format(Key::NoticeNetworkLeft, &[("network", &label)]);
                let result = control(&socket, &Command::NetworkLeave { network }).await;
                match result {
                    Ok(reply) if reply.ok => {
                        if let Ok(mut model) = model.lock() {
                            model.error = None;
                            model.notice = Some(notice);
                        }
                    }
                    Ok(reply) => set_error(&model, reply_error_text(&reply)),
                    Err(err) => set_error(&model, err),
                }
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkClose(network) => {
                let label = model
                    .lock()
                    .map(|model| network_display_name(&model, &network))
                    .unwrap_or_else(|_| network.clone());
                let notice = i18n::format(Key::NoticeNetworkClosed, &[("network", &label)]);
                let result = control(&socket, &Command::NetworkClose { network }).await;
                match result {
                    Ok(reply) if reply.ok => {
                        if let Ok(mut model) = model.lock() {
                            model.error = None;
                            model.notice = Some(notice);
                        }
                    }
                    Ok(reply) => set_error(&model, reply_error_text(&reply)),
                    Err(err) => set_error(&model, err),
                }
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkRename(name) => {
                rename_network(&socket, &model, name).await;
                refresh(&socket, &model).await;
            }
            ControlJob::NetworkRemoveMember {
                network_id,
                peer_id,
            } => {
                remove_network_member(&socket, &model, network_id, peer_id).await;
                refresh(&socket, &model).await;
            }
            ControlJob::IdentifyScreen { peer, output } => {
                let result = control(
                    &socket,
                    &Command::IdentifyScreen {
                        target: Some(peer),
                        output,
                    },
                )
                .await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => {
                            model.error = None;
                            model.notice = Some(t(Key::NoticeScreenCueSent).to_owned());
                        }
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
            }
            ControlJob::CalibrationOpen { session } => {
                let _ = calibration_command(
                    &socket,
                    &mut calibration_client,
                    &Command::CalibrationOpen { session },
                )
                .await;
            }
            ControlJob::CalibrationGesture { session, dragging } => {
                let _ = control(&socket, &Command::CalibrationGesture { session, dragging }).await;
            }
            ControlJob::CalibrationAction { session, action } => {
                let _ = control(&socket, &Command::CalibrationAction { session, action }).await;
            }
            ControlJob::SetEdgeSuppress(suppressed) => {
                let result = control(&socket, &Command::SetEdgeSuppress { suppressed }).await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => {
                            model.error = None;
                        }
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::SetGameMode(enabled) => {
                let result = control(&socket, &Command::SetGameMode { enabled }).await;
                if let Ok(mut model) = model.lock() {
                    match result {
                        Ok(reply) if reply.ok => model.error = None,
                        Ok(reply) => model.error = Some(reply_error_text(&reply)),
                        Err(err) => model.error = Some(err),
                    }
                }
                refresh(&socket, &model).await;
            }
            ControlJob::Capture {
                enabled,
                generation,
                auto_resume,
            } => {
                let mut stale = generation != resume_generation.load(Ordering::SeqCst);
                if !stale && auto_resume {
                    stale = !model
                        .lock()
                        .map(|model| {
                            model.auto_resume_pending
                                && !model.server.status.enabled
                                && model.link_error.is_none()
                                && !model.server.status.local_peer_id.is_empty()
                        })
                        .unwrap_or(false);
                }
                if stale {
                    if auto_resume {
                        auto_resume_busy.store(false, Ordering::SeqCst);
                    }
                } else {
                    let result = control(&socket, &Command::Capture { enabled }).await;
                    if generation == resume_generation.load(Ordering::SeqCst)
                        && let Ok(mut model) = model.lock()
                    {
                        match result {
                            Ok(reply) if reply.ok => {
                                model.error = None;
                                if auto_resume {
                                    model.auto_resume_pending = false;
                                }
                            }
                            Ok(reply) => model.error = Some(reply_error_text(&reply)),
                            Err(err) => model.error = Some(err),
                        }
                    }
                    if auto_resume {
                        auto_resume_busy.store(false, Ordering::SeqCst);
                    }
                    refresh(&socket, &model).await;
                }
            }
        }
        wake(&repaint, false);
    }
}

fn spawn_status_subscription(
    socket: PathBuf,
    actions: tokio::sync::mpsc::UnboundedSender<Action>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_error: Option<String> = None;
        loop {
            let mut on_status = || last_error = None;
            match status_subscription_once(&socket, &actions, &mut on_status).await {
                Ok(()) => last_error = None,
                Err(err) => {
                    if last_error.as_deref() != Some(err.as_str()) {
                        let _ = actions.send(Action::StatusSubscriptionError(err.clone()));
                        last_error = Some(err);
                    }
                }
            }
            tokio::time::sleep(STATUS_RETRY_DELAY).await;
        }
    })
}

#[derive(Clone, Copy)]
struct WorkerQuit {
    force: bool,
}

struct Worker {
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
    actions: UnboundedReceiver<Action>,
    repaint: Arc<Mutex<Option<RepaintHandle>>>,
    tray: Option<crate::tray::TrayHandle>,
    pairing_token: u64,
    discovery_token: u64,
    commute_token: u64,
    update_check_token: u64,
    local_log_generation: u64,
    pairing_start_cancel: Option<tokio::sync::oneshot::Sender<()>>,
    queued_actions: VecDeque<Action>,
    resume_generation: Arc<AtomicU64>,
    auto_resume_busy: Arc<AtomicBool>,
    control_tx: tokio::sync::mpsc::Sender<ControlJob>,
    control_task: tokio::task::JoinHandle<()>,
    status_task: tokio::task::JoinHandle<()>,
    calibration_outbox: Arc<Mutex<CalibrationOutbox>>,
    calibration_wake: Arc<Notify>,
}

impl Worker {
    fn new(
        socket: PathBuf,
        model: Arc<Mutex<Model>>,
        actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
        actions: UnboundedReceiver<Action>,
        repaint: Arc<Mutex<Option<RepaintHandle>>>,
        tray: Option<crate::tray::TrayHandle>,
    ) -> Self {
        let resume_generation = Arc::new(AtomicU64::new(0));
        let auto_resume_busy = Arc::new(AtomicBool::new(false));
        let (control_tx, control_rx) = tokio::sync::mpsc::channel::<ControlJob>(CONTROL_JOB_QUEUE);
        let calibration_outbox = Arc::new(Mutex::new(CalibrationOutbox::default()));
        let calibration_wake = Arc::new(Notify::new());
        let control_task = tokio::spawn(run_control_task(
            ControlTaskDeps {
                socket: socket.clone(),
                model: Arc::clone(&model),
                repaint: Arc::clone(&repaint),
                actions_tx: actions_tx.clone(),
                resume_generation: Arc::clone(&resume_generation),
                auto_resume_busy: Arc::clone(&auto_resume_busy),
                calibration_outbox: Arc::clone(&calibration_outbox),
                calibration_wake: Arc::clone(&calibration_wake),
            },
            control_rx,
        ));
        let status_task = spawn_status_subscription(socket.clone(), actions_tx.clone());
        Self {
            socket,
            model,
            actions_tx,
            actions,
            repaint,
            tray,
            pairing_token: 0,
            discovery_token: 0,
            commute_token: 0,
            update_check_token: 0,
            local_log_generation: 0,
            pairing_start_cancel: None,
            queued_actions: VecDeque::new(),
            resume_generation,
            auto_resume_busy,
            control_tx,
            control_task,
            status_task,
            calibration_outbox,
            calibration_wake,
        }
    }

    async fn run(mut self) {
        while let Some(action) = self.next_event().await {
            let Some(quit) = self.handle_event(action).await else {
                if let Some(tray) = self.tray.as_ref() {
                    tray.update().await;
                }
                // Background work only repaints; explicit reveal actions
                // already sent their focus request above.
                wake(&self.repaint, false);
                continue;
            };
            if !self.shutdown(quit).await {
                continue;
            }
            break;
        }
        if let Ok(mut model) = self.model.lock() {
            model.pending_action = None;
        }
        self.status_task.abort();
        self.control_task.abort();
    }

    /// Pull the next non-duplicate event, preferring the queued pending
    /// actions once the daemon has answered the previous one.
    async fn next_event(&mut self) -> Option<Action> {
        loop {
            let pending_free = self
                .model
                .lock()
                .map(|model| model.pending_action.is_none())
                .unwrap_or(true);
            let action = if pending_free && let Some(action) = self.queued_actions.pop_front() {
                action
            } else {
                self.actions.recv().await?
            };
            if action_clears_notice(&action)
                && let Ok(mut model) = self.model.lock()
            {
                begin_action(&mut model);
            }
            let duplicate = self
                .model
                .lock()
                .map(|model| action_pending(&model, &action))
                .unwrap_or(false);
            if !duplicate {
                return Some(action);
            }
        }
    }

    async fn handle_event(&mut self, action: Action) -> Option<WorkerQuit> {
        match action {
            action @ (Action::Show
            | Action::Refresh
            | Action::OpenNetworkSettings
            | Action::Minimize
            | Action::Hide
            | Action::LanguageChanged) => self.handle_window(action).await,
            action @ (Action::RequestQuit
            | Action::RequestExit
            | Action::DismissQuit
            | Action::Quit { .. }) => return self.handle_quit(action),
            action @ (Action::Away
            | Action::ResumeNetwork
            | Action::Reconnect
            | Action::Operate(_)
            | Action::ReleaseTarget
            | Action::TakeFocus
            | Action::Suspend
            | Action::AutoResume
            | Action::Resume) => self.handle_link(action).await,
            action @ (Action::Initialize
            | Action::Initialized(_)
            | Action::StartPortableNode
            | Action::PortableNodeStarted(_)) => self.handle_setup(action).await,
            action @ (Action::Pair
            | Action::PairingBack
            | Action::StartPairing
            | Action::PairStartResult { .. }) => self.handle_pairing(action).await,
            action @ (Action::Discover
            | Action::DiscoveryPeer { .. }
            | Action::Discovered { .. }) => self.handle_pairing_scan(action).await,
            action @ (Action::Submit { .. }
            | Action::PairingStage { .. }
            | Action::PairConnectResult { .. }) => self.handle_pairing_submit(action),
            action @ (Action::ShowSettings
            | Action::ShowNetworks
            | Action::ShowLayout
            | Action::ShowAbout) => self.handle_navigation(action).await,
            action @ (Action::SetDeviceName(_)
            | Action::SetPeerPinnedAddress { .. }
            | Action::IdentifyScreen { .. }
            | Action::SetTopology { .. }
            | Action::NetworkCreate
            | Action::NetworkActivate(_)
            | Action::NetworkLeave(_)
            | Action::NetworkClose(_)
            | Action::NetworkRename(_)
            | Action::NetworkRemoveMember { .. }
            | Action::UpdateSettings(_)
            | Action::ClipboardAcceptOffer(_)
            | Action::ClipboardDeclineOffer(_)
            | Action::ClipboardCancelTransfer(_)
            | Action::RespondDirectFileOffer { .. }
            | Action::SendDirectFiles { .. }
            | Action::PendingControlDone) => self.handle_control(action).await,
            action @ (Action::CalibrationOpen { .. }
            | Action::CalibrationDraft { .. }
            | Action::CalibrationPointer { .. }
            | Action::CalibrationGesture { .. }
            | Action::RelayCalibration { .. }
            | Action::SetEdgeSuppress(_)
            | Action::SetGameMode(_)) => self.handle_calibration(action).await,
            action @ (Action::LoadNodeLog
            | Action::LoadLocalLog(_)
            | Action::LocalLogLoaded { .. }) => self.handle_logs(action).await,
            action @ (Action::CheckForUpdate | Action::UpdateCheckResult { .. }) => {
                self.handle_update(action)
            }
            action @ (Action::StatusUpdate { .. } | Action::StatusSubscriptionError(_)) => {
                self.handle_status(action).await
            }
        }
        None
    }

    async fn handle_window(&mut self, action: Action) {
        match action {
            Action::Show => {
                // Reveal immediately; cancelling an old pairing request must
                // never delay the window behind IPC latency.
                if let Ok(mut model) = self.model.lock() {
                    model.visible = true;
                    model.error = None;
                }
                wake(&self.repaint, true);
                let canceled_start = leave_pairing_if_active(
                    &self.socket,
                    &self.model,
                    &mut self.pairing_token,
                    &mut self.pairing_start_cancel,
                )
                .await;
                self.discovery_token = self.discovery_token.wrapping_add(1);
                if let Ok(mut model) = self.model.lock() {
                    if canceled_start {
                        model.busy = false;
                        model.pairing_start_pending = false;
                    }
                    set_view(&mut model, View::Status);
                    reset_discovery(&mut model);
                }
                wake(&self.repaint, true);
                refresh(&self.socket, &self.model).await;
            }
            Action::Refresh => refresh(&self.socket, &self.model).await,
            Action::OpenNetworkSettings => {
                #[cfg(windows)]
                if let Err(error) = crate::platform::open_network_settings()
                    && let Ok(mut model) = self.model.lock()
                {
                    let _ = error;
                    model.error = Some(t(Key::ErrorOpenNetworkSettings).to_owned());
                }
                wake(&self.repaint, false);
            }
            Action::Minimize => {
                // A real taskbar minimize on every platform; hiding to the
                // tray is the close button's configured behavior.
                minimize(&self.repaint);
            }
            Action::Hide => {
                if !self
                    .model
                    .lock()
                    .map(|model| model.tray_available)
                    .unwrap_or(false)
                {
                    if let Ok(mut model) = self.model.lock() {
                        model.visible = true;
                        model.close_request = true;
                    }
                } else {
                    set_visible(&self.model, false);
                    hide(&self.repaint);
                }
            }
            Action::LanguageChanged => {
                if let Some(tray) = self.tray.as_ref() {
                    tray.update().await;
                }
            }
            _ => {}
        }
    }

    fn handle_quit(&mut self, action: Action) -> Option<WorkerQuit> {
        match action {
            Action::RequestQuit => {
                if let Ok(mut model) = self.model.lock() {
                    model.visible = true;
                    model.close_request = true;
                    model.quit_confirm = false;
                    model.error = None;
                }
                wake(&self.repaint, true);
                None
            }
            Action::RequestExit => {
                let active = self
                    .model
                    .lock()
                    .map(|model| has_active_cross_screen_session(&model.server.status))
                    .unwrap_or(false);
                if active {
                    if let Ok(mut model) = self.model.lock() {
                        model.visible = true;
                        model.quit_confirm = true;
                        model.error = None;
                    }
                    wake(&self.repaint, true);
                    None
                } else {
                    if let Ok(mut model) = self.model.lock() {
                        model.pending_action = None;
                        model.quit_confirm = false;
                    }
                    Some(WorkerQuit { force: false })
                }
            }
            Action::DismissQuit => {
                if let Ok(mut model) = self.model.lock() {
                    model.quit_confirm = false;
                }
                wake(&self.repaint, true);
                None
            }
            Action::Quit { force } => {
                if let Ok(mut model) = self.model.lock() {
                    model.pending_action = None;
                    model.quit_confirm = false;
                }
                Some(WorkerQuit { force })
            }
            _ => None,
        }
    }

    async fn handle_navigation(&mut self, action: Action) {
        let view = match action {
            Action::ShowSettings => View::Settings,
            Action::ShowNetworks => View::Networks,
            Action::ShowLayout => View::Layout,
            Action::ShowAbout => View::About,
            _ => return,
        };
        self.show_view(view).await;
    }

    async fn show_view(&mut self, view: View) {
        let settings = view == View::Settings;
        if let Ok(mut model) = self.model.lock() {
            model.visible = true;
            model.error = None;
        }
        wake(&self.repaint, true);
        let canceled_start = leave_pairing_if_active(
            &self.socket,
            &self.model,
            &mut self.pairing_token,
            &mut self.pairing_start_cancel,
        )
        .await;
        self.discovery_token = self.discovery_token.wrapping_add(1);
        if let Ok(mut model) = self.model.lock() {
            if canceled_start {
                model.busy = false;
                model.pairing_start_pending = false;
            }
            set_view(&mut model, view);
            reset_discovery(&mut model);
            if settings {
                model.shortcut_capture = None;
                model.emergency_capture = None;
            }
        }
        wake(&self.repaint, true);
        refresh(&self.socket, &self.model).await;
        if settings
            && let Ok(mut model) = self.model.lock()
            && !model.server.status.local_peer_id.is_empty()
        {
            let before = model.draft.receiver.clone();
            model.draft.receiver = ReceiverSettings::from_status(&model.server.status);
            if model.draft.receiver != before {
                model.draft.touch_receiver();
            }
        }
    }

    async fn handle_link(&mut self, action: Action) {
        match action {
            Action::Away => {
                self.queue_pending(Action::Away, PendingAction::Away, Command::Away)
                    .await
            }
            Action::ResumeNetwork => {
                self.queue_pending(
                    Action::ResumeNetwork,
                    PendingAction::ResumeNetwork,
                    Command::ResumeNetwork,
                )
                .await
            }
            Action::Reconnect => {
                self.queue_pending(
                    Action::Reconnect,
                    PendingAction::Reconnect,
                    Command::Reconnect,
                )
                .await
            }
            Action::Operate(target) => {
                let pending = PendingAction::Operate(target.clone());
                self.queue_pending(
                    Action::Operate(target.clone()),
                    pending,
                    Command::Operate { target },
                )
                .await;
            }
            Action::ReleaseTarget => {
                self.queue_pending(
                    Action::ReleaseTarget,
                    PendingAction::ReleaseTarget,
                    Command::ReleaseTarget,
                )
                .await
            }
            Action::TakeFocus => {
                self.queue_pending(
                    Action::TakeFocus,
                    PendingAction::TakeFocus,
                    Command::TakeFocus,
                )
                .await
            }
            Action::Suspend => {
                let generation = self
                    .resume_generation
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                if let Ok(mut model) = self.model.lock() {
                    model.auto_resume_pending = false;
                }
                let _ = self
                    .control_tx
                    .send(ControlJob::Capture {
                        enabled: false,
                        generation,
                        auto_resume: false,
                    })
                    .await;
            }
            Action::AutoResume => {
                if let Ok(mut model) = self.model.lock() {
                    model.auto_resume_pending = true;
                }
                enqueue_auto_resume(
                    &self.control_tx,
                    &self.model,
                    &self.resume_generation,
                    &self.auto_resume_busy,
                )
                .await;
            }
            Action::Resume => {
                let generation = self
                    .resume_generation
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                if let Ok(mut model) = self.model.lock() {
                    model.auto_resume_pending = false;
                }
                let _ = self
                    .control_tx
                    .send(ControlJob::Capture {
                        enabled: true,
                        generation,
                        auto_resume: false,
                    })
                    .await;
            }
            _ => {}
        }
    }

    async fn handle_setup(&mut self, action: Action) {
        match action {
            Action::Initialize => {
                if let Ok(mut model) = self.model.lock() {
                    model.busy = true;
                    model.error = None;
                }
                let actions_tx = self.actions_tx.clone();
                tokio::spawn(async move {
                    let result = match crate::platform::setup::run().await {
                        Ok(message) => Ok(message),
                        Err(error) => Err(setup_error_text(error)),
                    };
                    let _ = actions_tx.send(Action::Initialized(result));
                });
            }
            Action::StartPortableNode => {
                if let Ok(mut model) = self.model.lock() {
                    model.busy = true;
                    model.error = None;
                }
                wake(&self.repaint, false);
                let actions_tx = self.actions_tx.clone();
                let socket = self.socket.clone();
                tokio::spawn(async move {
                    let result = match crate::platform::start_portable_node() {
                        Ok(()) => {
                            let mut ready = false;
                            for _ in 0..25 {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                if control(&socket, &Command::Status).await.is_ok() {
                                    ready = true;
                                    break;
                                }
                            }
                            if ready {
                                Ok(t(Key::NoticePortableStarted).to_owned())
                            } else {
                                Err(t(Key::ErrorPortableNotReady).to_owned())
                            }
                        }
                        Err(error) => Err(crate::platform::ActionError::from_io(&error)
                            .unwrap_or(crate::platform::ActionError::PortableStartFailed)
                            .message()),
                    };
                    let _ = actions_tx.send(Action::PortableNodeStarted(result));
                });
            }
            Action::PortableNodeStarted(result) => {
                if let Ok(mut model) = self.model.lock() {
                    model.busy = false;
                    match result {
                        Ok(message) => {
                            model.error = None;
                            model.notice = Some(message);
                        }
                        Err(message) => model.error = Some(message),
                    }
                }
                wake(&self.repaint, false);
                refresh(&self.socket, &self.model).await;
            }
            Action::Initialized(result) => {
                cancel_pair_start(&mut self.pairing_token, &mut self.pairing_start_cancel);
                if let Ok(mut model) = self.model.lock() {
                    self.discovery_token = self.discovery_token.wrapping_add(1);
                    model.busy = false;
                    model.pairing_start_pending = false;
                    set_view(&mut model, View::Status);
                    reset_discovery(&mut model);
                    match result {
                        Ok(message) => {
                            model.error = None;
                            model.notice = Some(if message.is_empty() {
                                t(Key::SetupDaemonInitialized).to_owned()
                            } else {
                                message
                            });
                        }
                        Err(message) => {
                            model.error = Some(if message.is_empty() {
                                t(Key::SetupFailed).to_owned()
                            } else {
                                message
                            });
                        }
                    }
                }
                refresh(&self.socket, &self.model).await;
            }
            _ => {}
        }
    }

    async fn handle_pairing(&mut self, action: Action) {
        match action {
            Action::Pair => {
                let canceled_start =
                    cancel_pair_start(&mut self.pairing_token, &mut self.pairing_start_cancel);
                self.discovery_token = self.discovery_token.wrapping_add(1);
                let had_pairing = self
                    .model
                    .lock()
                    .map(|model| model.pairing.is_some())
                    .unwrap_or(false);
                if !had_pairing {
                    let active = self
                        .model
                        .lock()
                        .map(|model| pairing_exit_needed(&model))
                        .unwrap_or(false);
                    if active {
                        self.pairing_token = self.pairing_token.wrapping_add(1);
                        cancel_pair_quiet(&self.socket, &self.model).await;
                    }
                }
                if canceled_start && let Ok(mut model) = self.model.lock() {
                    model.busy = false;
                    model.pairing_start_pending = false;
                }
                let mode = if had_pairing {
                    PairingMode::ShowCode
                } else {
                    PairingMode::Choose
                };
                show_pair(&self.model, mode);
                if let Ok(mut model) = self.model.lock() {
                    model.pairing_auto_address = None;
                }
                wake(&self.repaint, true);
                refresh(&self.socket, &self.model).await;
            }
            Action::PairingBack => {
                let canceled_start = leave_pairing_if_active(
                    &self.socket,
                    &self.model,
                    &mut self.pairing_token,
                    &mut self.pairing_start_cancel,
                )
                .await;
                self.discovery_token = self.discovery_token.wrapping_add(1);
                if let Ok(mut model) = self.model.lock() {
                    if canceled_start {
                        model.busy = false;
                    }
                    let return_view = model.pairing_return;
                    set_view(&mut model, return_view);
                    model.visible = true;
                    model.error = None;
                    model.pairing_expired = false;
                    model.pairing_start_pending = false;
                    model.pairing_auto_address = None;
                    model.pairing_mode = PairingMode::Choose;
                    reset_discovery(&mut model);
                }
                wake(&self.repaint, true);
                refresh(&self.socket, &self.model).await;
            }
            Action::StartPairing => {
                cancel_pair_start(&mut self.pairing_token, &mut self.pairing_start_cancel);
                self.discovery_token = self.discovery_token.wrapping_add(1);
                self.pairing_token = self.pairing_token.wrapping_add(1);
                let token = self.pairing_token;
                show_pair(&self.model, PairingMode::ShowCode);
                if let Ok(mut model) = self.model.lock() {
                    model.pairing_auto_address = None;
                }
                begin_pairing_start(&self.model);
                wake(&self.repaint, true);
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                self.pairing_start_cancel = Some(cancel_tx);
                let socket = self.socket.clone();
                let actions_tx = self.actions_tx.clone();
                tokio::spawn(async move {
                    if let Some(result) = pair_start(&socket, cancel_rx).await {
                        let _ = actions_tx.send(Action::PairStartResult {
                            token,
                            result: Box::new(result),
                        });
                    }
                });
            }
            Action::PairStartResult { token, result } if token == self.pairing_token => {
                self.pairing_start_cancel = None;
                apply_pair_start_result(&self.model, *result);
            }
            _ => {}
        }
    }

    async fn handle_pairing_scan(&mut self, action: Action) {
        match action {
            Action::Discover => {
                cancel_pair_start(&mut self.pairing_token, &mut self.pairing_start_cancel);
                self.pairing_token = self.pairing_token.wrapping_add(1);
                self.discovery_token = self.discovery_token.wrapping_add(1);
                let token = self.discovery_token;
                let active = self
                    .model
                    .lock()
                    .map(|model| pairing_exit_needed(&model))
                    .unwrap_or(false);
                if active {
                    cancel_pair_quiet(&self.socket, &self.model).await;
                }
                show_pair(&self.model, PairingMode::JoinDevice);
                if let Ok(mut model) = self.model.lock() {
                    model.address.clear();
                    model.pairing_auto_address = None;
                    model.discovery_busy = true;
                    model.discovery_completed = false;
                }
                wake(&self.repaint, true);
                spawn_discovery_round(&self.actions_tx, token, Duration::ZERO);
            }
            Action::DiscoveryPeer { token, peer } => {
                if let Ok(mut model) = self.model.lock() {
                    let id = peer_hex(peer.announcement.peer_id);
                    model
                        .commute_discovered
                        .retain(|known| peer_hex(known.announcement.peer_id) != id);
                    model.commute_discovered.push(*peer.clone());
                }
                if token == self.discovery_token
                    && let Ok(mut model) = self.model.lock()
                    && model.view == View::Pairing
                    && model.pairing_mode == PairingMode::JoinDevice
                {
                    crate::model::merge_pairing_discovered(&mut model, *peer);
                    model.error = None;
                    wake(&self.repaint, true);
                }
            }
            Action::Discovered { token, result } => {
                let mut reschedule = None;
                if token == self.discovery_token
                    && let Ok(mut model) = self.model.lock()
                    && model.view == View::Pairing
                    && model.pairing_mode == PairingMode::JoinDevice
                {
                    match result {
                        Ok(peers) => {
                            update_pairing_discovered(&mut model, peers);
                            model.error = None;
                            reschedule = Some(DISCOVERY_ROUND_DELAY);
                        }
                        Err(err) => {
                            model.discovery_busy = true;
                            model.discovery_completed = false;
                            model.error = Some(err);
                            reschedule = Some(DISCOVERY_ERROR_RETRY_DELAY);
                        }
                    }
                }
                if let Some(delay) = reschedule {
                    spawn_discovery_round(&self.actions_tx, token, delay);
                }
                if token == self.commute_token {
                    let keep_scanning = self.model.lock().ok().is_some_and(|model| {
                        model
                            .server
                            .status
                            .networks
                            .iter()
                            .find(|network| {
                                Some(network.id.as_str())
                                    == model.server.status.active_network.as_deref()
                            })
                            .is_some_and(|network| {
                                !network.members.iter().any(|member| member.connected)
                            })
                    });
                    if keep_scanning {
                        spawn_discovery_round(&self.actions_tx, token, Duration::from_secs(30));
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_pairing_submit(&mut self, action: Action) {
        match action {
            Action::Submit { address, code } => {
                let Ok(address) = normalize_pairing_address(&address) else {
                    if let Ok(mut model) = self.model.lock() {
                        model.busy = false;
                        model.pairing_start_pending = false;
                        model.pairing_stage = PairingStage::None;
                        model.error = Some(i18n::format(
                            Key::ErrorCodePairingInvalidAddress,
                            &[("address", address.trim())],
                        ));
                    }
                    wake(&self.repaint, false);
                    return;
                };
                let Some(code) = limina_proto::pairing_input::normalize_pairing_code(&code) else {
                    if let Ok(mut model) = self.model.lock() {
                        model.busy = false;
                        model.pairing_start_pending = false;
                        model.pairing_stage = PairingStage::None;
                        model.error = Some(t(Key::ErrorCodePairingCodeInvalid).to_owned());
                    }
                    wake(&self.repaint, false);
                    return;
                };
                cancel_pair_start(&mut self.pairing_token, &mut self.pairing_start_cancel);
                self.discovery_token = self.discovery_token.wrapping_add(1);
                let plan = self
                    .model
                    .lock()
                    .map(|model| pairing_connect_plan(&model, &address))
                    .unwrap_or_default();
                if let Ok(mut model) = self.model.lock() {
                    model.address = address.clone();
                    model.busy = true;
                    model.pairing_start_pending = false;
                    model.pairing_stage = PairingStage::Connecting;
                    model.error = None;
                }
                self.pairing_token = self.pairing_token.wrapping_add(1);
                let token = self.pairing_token;
                let socket = self.socket.clone();
                let actions_tx = self.actions_tx.clone();
                let stage_actions = actions_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if stage_actions
                        .send(Action::PairingStage {
                            token,
                            stage: PairingStage::Verifying,
                        })
                        .is_err()
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    let _ = stage_actions.send(Action::PairingStage {
                        token,
                        stage: PairingStage::Syncing,
                    });
                });
                tokio::spawn(async move {
                    let result = control(
                        &socket,
                        &Command::PairConnect {
                            connect: address,
                            code,
                            name: None,
                            expected_peer_id: plan.expected_peer_id,
                            expected_session_id: plan.expected_session_id,
                            intent: plan.intent,
                        },
                    )
                    .await;
                    let _ = actions_tx.send(Action::PairConnectResult {
                        token,
                        result: Box::new(result),
                    });
                });
            }
            Action::PairingStage { token, stage } => {
                if token == self.pairing_token
                    && let Ok(mut model) = self.model.lock()
                    && model.busy
                    && model.pairing_stage != PairingStage::None
                {
                    model.pairing_stage = stage;
                    wake(&self.repaint, false);
                }
            }
            Action::PairConnectResult { token, result } => {
                let mut resume_scan = false;
                if token == self.pairing_token {
                    if let Ok(mut model) = self.model.lock() {
                        model.pairing_stage = PairingStage::None;
                    }
                    match *result {
                        Ok(reply) => {
                            if reply.code == Some(ReplyCode::PairingCancelled) {
                                if let Ok(mut model) = self.model.lock() {
                                    model.busy = false;
                                    model.notice = Some(t(Key::NoticePairingCancelled).to_owned());
                                }
                            } else {
                                let ok = reply.ok;
                                apply_reply(&self.model, reply);
                                if ok && let Ok(mut model) = self.model.lock() {
                                    let return_view = model.pairing_return;
                                    set_view(&mut model, return_view);
                                    model.code.clear();
                                    model.address.clear();
                                    model.pairing_auto_address = None;
                                    model.pairing_expired = false;
                                    model.notice = Some(t(Key::NoticePairingJoined).to_owned());
                                    reset_discovery(&mut model);
                                }
                            }
                        }
                        Err(err) => {
                            if let Ok(mut model) = self.model.lock() {
                                model.busy = false;
                                model.error = Some(err);
                            }
                        }
                    }
                    if let Ok(mut model) = self.model.lock()
                        && !model.busy
                        && model.view == View::Pairing
                        && model.pairing_mode == PairingMode::JoinDevice
                    {
                        reset_discovery(&mut model);
                        model.discovery_busy = true;
                        resume_scan = true;
                    }
                }
                if resume_scan {
                    self.discovery_token = self.discovery_token.wrapping_add(1);
                    spawn_discovery_round(&self.actions_tx, self.discovery_token, Duration::ZERO);
                }
            }
            _ => {}
        }
    }

    async fn handle_control(&mut self, action: Action) {
        match action {
            Action::SetDeviceName(name) => {
                let _ = self.control_tx.send(ControlJob::SetDeviceName(name)).await;
            }
            Action::SetPeerPinnedAddress { peer_id, address } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::SetPeerPinnedAddress { peer_id, address })
                    .await;
            }
            Action::IdentifyScreen { peer, output } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::IdentifyScreen { peer, output })
                    .await;
            }
            Action::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::SetTopology {
                        topology,
                        expected_network_id,
                        expected_revision,
                    })
                    .await;
            }
            Action::NetworkCreate => {
                let _ = self.control_tx.send(ControlJob::NetworkCreate).await;
            }
            Action::NetworkActivate(id) => {
                let _ = self.control_tx.send(ControlJob::NetworkActivate(id)).await;
            }
            Action::NetworkLeave(network) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::NetworkLeave(network))
                    .await;
            }
            Action::NetworkClose(network) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::NetworkClose(network))
                    .await;
            }
            Action::NetworkRename(name) => {
                let _ = self.control_tx.send(ControlJob::NetworkRename(name)).await;
            }
            Action::NetworkRemoveMember {
                network_id,
                peer_id,
            } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::NetworkRemoveMember {
                        network_id,
                        peer_id,
                    })
                    .await;
            }
            Action::UpdateSettings(patch) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::UpdateSettings(patch))
                    .await;
            }
            Action::ClipboardAcceptOffer(offer_id) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::ClipboardAcceptOffer(offer_id))
                    .await;
            }
            Action::ClipboardDeclineOffer(offer_id) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::ClipboardDeclineOffer(offer_id))
                    .await;
            }
            Action::ClipboardCancelTransfer(transfer_id) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::ClipboardCancelTransfer(transfer_id))
                    .await;
            }
            Action::RespondDirectFileOffer { offer_id, accepted } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::RespondDirectFileOffer { offer_id, accepted })
                    .await;
            }
            Action::SendDirectFiles { peer_id, paths } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::SendDirectFiles { peer_id, paths })
                    .await;
            }
            Action::PendingControlDone => {}
            _ => {}
        }
    }

    async fn handle_calibration(&mut self, action: Action) {
        match action {
            Action::CalibrationOpen { session } => {
                if let Ok(mut outbox) = self.calibration_outbox.lock() {
                    outbox.set_session(session);
                }
                let _ = self
                    .control_tx
                    .send(ControlJob::CalibrationOpen { session })
                    .await;
            }
            Action::CalibrationDraft {
                session,
                seam,
                start,
                end,
                revision,
            } => {
                if let Ok(mut outbox) = self.calibration_outbox.lock() {
                    outbox.push_draft(session, seam, start, end, revision);
                }
                self.calibration_wake.notify_one();
            }
            Action::CalibrationPointer {
                session,
                output,
                x_norm,
                y_norm,
            } => {
                if let Ok(mut outbox) = self.calibration_outbox.lock() {
                    outbox.push_pointer(session, output, x_norm, y_norm);
                }
                self.calibration_wake.notify_one();
            }
            Action::CalibrationGesture { session, dragging } => {
                let _ = self
                    .control_tx
                    .send(ControlJob::CalibrationGesture { session, dragging })
                    .await;
            }
            Action::RelayCalibration { session, action } => {
                if action != "save"
                    && let Ok(mut outbox) = self.calibration_outbox.lock()
                {
                    outbox.clear_session(session);
                }
                let _ = self
                    .control_tx
                    .send(ControlJob::CalibrationAction { session, action })
                    .await;
            }
            Action::SetEdgeSuppress(suppressed) => {
                let _ = self
                    .control_tx
                    .send(ControlJob::SetEdgeSuppress(suppressed))
                    .await;
            }
            Action::SetGameMode(enabled) => {
                let _ = self.control_tx.send(ControlJob::SetGameMode(enabled)).await;
            }
            _ => {}
        }
    }

    async fn handle_logs(&mut self, action: Action) {
        match action {
            Action::LoadNodeLog => {
                let result = control(&self.socket, &Command::ReadNodeLog { max_lines: 160 }).await;
                if let Ok(mut model) = self.model.lock() {
                    model.node_log_loading = false;
                    model.node_log_tail = match result {
                        Ok(reply) if reply.ok => Some(reply.message),
                        _ => None,
                    };
                }
            }
            Action::LoadLocalLog(path) => {
                self.local_log_generation = self.local_log_generation.wrapping_add(1);
                let generation = self.local_log_generation;
                if let Ok(mut model) = self.model.lock() {
                    model.local_log_loading = true;
                }
                let actions_tx = self.actions_tx.clone();
                tokio::spawn(async move {
                    let result =
                        tokio::task::spawn_blocking(move || read_log_tail(&path, 64 * 1024, 160))
                            .await
                            .ok()
                            .flatten();
                    let _ = actions_tx.send(Action::LocalLogLoaded {
                        generation,
                        tail: result,
                    });
                });
            }
            Action::LocalLogLoaded { generation, tail }
                if generation == self.local_log_generation =>
            {
                if let Ok(mut model) = self.model.lock() {
                    model.local_log_tail = tail;
                    model.local_log_loading = false;
                    model.local_log_loaded = true;
                }
            }
            _ => {}
        }
    }

    fn handle_update(&mut self, action: Action) {
        match action {
            Action::CheckForUpdate => {
                let start = self
                    .model
                    .lock()
                    .map(|model| {
                        !matches!(
                            model.update_check,
                            crate::update::UpdateCheckState::Checking
                        )
                    })
                    .unwrap_or(false);
                if start {
                    self.update_check_token = self.update_check_token.wrapping_add(1);
                    let token = self.update_check_token;
                    if let Ok(mut model) = self.model.lock() {
                        model.update_check = crate::update::UpdateCheckState::Checking;
                    }
                    let actions_tx = self.actions_tx.clone();
                    tokio::spawn(async move {
                        let result =
                            crate::update::check_latest_release(env!("CARGO_PKG_VERSION")).await;
                        let _ = actions_tx.send(Action::UpdateCheckResult { token, result });
                    });
                }
            }
            Action::UpdateCheckResult { token, result } => {
                if token == self.update_check_token
                    && let Ok(mut model) = self.model.lock()
                {
                    model.update_check = match result {
                        Ok(crate::update::UpdateOutcome::UpToDate { latest }) => {
                            crate::update::UpdateCheckState::UpToDate { latest }
                        }
                        Ok(crate::update::UpdateOutcome::Available { latest, url, notes }) => {
                            crate::update::UpdateCheckState::Available { latest, url, notes }
                        }
                        Err(err) => crate::update::UpdateCheckState::Failed(err),
                    };
                }
            }
            _ => {}
        }
    }

    async fn handle_status(&mut self, action: Action) {
        match action {
            Action::StatusUpdate { status, backend } => {
                let retry_resume = apply_status_update(&self.model, status, backend);
                if retry_resume {
                    enqueue_auto_resume(
                        &self.control_tx,
                        &self.model,
                        &self.resume_generation,
                        &self.auto_resume_busy,
                    )
                    .await;
                }
                let scan = self.model.lock().ok().is_some_and(|mut model| {
                    let active = model.server.status.networks.iter().find(|network| {
                        Some(network.id.as_str()) == model.server.status.active_network.as_deref()
                    });
                    let offline = active.is_some_and(|network| {
                        !network.members.iter().any(|member| member.connected)
                    });
                    if offline
                        && model
                            .commute_scan_at
                            .is_none_or(|at| at.elapsed() >= Duration::from_secs(30))
                    {
                        model.commute_discovered.clear();
                        model.commute_scan_at = Some(std::time::Instant::now());
                        true
                    } else {
                        false
                    }
                });
                if scan {
                    self.commute_token = self.commute_token.wrapping_add(1);
                    spawn_discovery_round(&self.actions_tx, self.commute_token, Duration::ZERO);
                }
            }
            Action::StatusSubscriptionError(err) => {
                if let Ok(mut model) = self.model.lock() {
                    apply_status_disconnect(&mut model, err);
                }
            }
            _ => {}
        }
    }

    async fn queue_pending(&mut self, action: Action, pending: PendingAction, command: Command) {
        if self
            .model
            .lock()
            .map(|model| model.pending_action.is_some())
            .unwrap_or(false)
        {
            let pending_kind = pending_action_for(&action);
            let duplicate_queued = pending_kind.is_some_and(|pending| {
                self.queued_actions
                    .iter()
                    .any(|queued| pending_action_for(queued) == Some(pending.clone()))
            });
            if !duplicate_queued {
                self.queued_actions.push_back(action);
            }
        } else {
            if let Ok(mut model) = self.model.lock() {
                model.pending_action = Some(pending.clone());
                model.error = None;
            }
            wake(&self.repaint, false);
            let _ = self
                .control_tx
                .send(ControlJob::Pending { pending, command })
                .await;
        }
    }

    async fn shutdown(&mut self, quit: WorkerQuit) -> bool {
        let result = shutdown_for_quit(
            &self.socket,
            &self.model,
            crate::platform::service::stop_bridge,
        )
        .await;
        if let Err(error) = result {
            if quit.force {
                tracing::warn!(%error, "forced quit could not stop every component");
            } else {
                if let Ok(mut model) = self.model.lock() {
                    model.visible = true;
                    model.error = Some(error);
                }
                wake(&self.repaint, true);
                return false;
            }
        }
        // Drop the tray before process::exit skips destructors;
        // the handle's drop removes the icon and joins its
        // thread with a bounded wait.
        drop(self.tray.take());
        #[cfg(test)]
        {
            true
        }
        #[cfg(not(test))]
        {
            std::process::exit(0)
        }
    }
}

pub async fn worker(
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
    actions: UnboundedReceiver<Action>,
    repaint: Arc<Mutex<Option<RepaintHandle>>>,
    tray: Option<crate::tray::TrayHandle>,
) {
    Worker::new(socket, model, actions_tx, actions, repaint, tray)
        .run()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::model::mock_accept_command;
    #[cfg(unix)]
    use limina_ipc::PairingInfo;

    #[test]
    fn discovery_sources_merge_dedup_and_tolerate_one_failure() {
        let announcement =
            limina_discovery::Announcement::node(limina_proto::PeerId([2; 16]), "Desk", 29381)
                .with_pair_port(29382);
        let udp = limina_discovery::Discovered {
            announcement: announcement.clone(),
            address: "192.0.2.20:29383".parse().expect("udp source"),
        };
        let mdns_duplicate = limina_discovery::Discovered {
            announcement: announcement.clone(),
            address: "192.0.2.20:5353".parse().expect("mdns duplicate"),
        };
        let mdns_other = limina_discovery::Discovered {
            announcement: limina_discovery::Announcement::node(
                limina_proto::PeerId([3; 16]),
                "Laptop",
                29381,
            )
            .with_pair_port(29382),
            address: "192.0.2.21:5353".parse().expect("mdns other"),
        };
        let merged =
            merge_discovery_sources(Ok(vec![udp]), Ok(vec![mdns_duplicate, mdns_other.clone()]))
                .expect("merged sources");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].address, "192.0.2.20:29383".parse().unwrap());
        assert_eq!(merged[1].address, "192.0.2.21:5353".parse().unwrap());
        assert_eq!(
            merge_discovery_sources(
                Err("udp down".to_owned()),
                Ok(vec![mdns_other.clone(), mdns_other.clone()])
            )
            .expect("mdns fallback")
            .len(),
            1
        );
        assert_eq!(
            merge_discovery_sources(Ok(vec![mdns_other.clone()]), Err("mdns down".to_owned()))
                .expect("udp fallback"),
            vec![mdns_other]
        );
        let error =
            merge_discovery_sources(Err("udp down".to_owned()), Err("mdns down".to_owned()))
                .expect_err("both failed");
        assert!(error.contains("udp down"));
        assert!(error.contains("mdns down"));
    }

    #[test]
    fn diagnostics_tail_is_bounded_and_keeps_the_newest_lines() {
        let text = (0..200)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text, 3);
        assert_eq!(tail, "line 197\nline 198\nline 199");
        assert_eq!(log_tail("only", 3), "only");
    }

    #[test]
    fn calibration_outbox_coalesces_drafts_and_pointer_latest_wins() {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let key = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: remote,
                output: 0,
                side: limina_proto::Side::Left,
            },
        );
        let mut outbox = CalibrationOutbox::default();
        outbox.push_draft(9, key.clone(), 100, 900, 1);
        outbox.push_draft(9, key.clone(), 200, 800, 2);
        outbox.push_pointer(9, 0, 100, 200);
        outbox.push_pointer(9, 0, 300, 400);
        assert_eq!(outbox.drafts.len(), 1);
        let draft = outbox.drafts.get(&key).expect("latest draft");
        assert_eq!((draft.start, draft.end, draft.revision), (200, 800, 2));
        let pointer = outbox.pointer.as_ref().expect("latest pointer");
        assert_eq!((pointer.x_norm, pointer.y_norm), (300, 400));
        // A new session id discards queued frames from the previous one.
        outbox.push_draft(10, key.clone(), 0, 1000, 1);
        assert_eq!(outbox.session, 10);
        assert!(outbox.pointer.is_none());
        assert_eq!(outbox.drafts.len(), 1);
        assert_eq!(outbox.drafts.get(&key).unwrap().start, 0);
    }

    #[test]
    fn cancel_pair_start_bumps_only_when_a_start_is_pending() {
        let mut token = 7u64;
        let mut pending = None;
        assert!(!cancel_pair_start(&mut token, &mut pending));
        assert_eq!(token, 7);
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        pending = Some(cancel_tx);
        assert!(cancel_pair_start(&mut token, &mut pending));
        assert_eq!(token, 8);
        assert!(pending.is_none());
        assert!(!cancel_pair_start(&mut token, &mut pending));
        assert_eq!(token, 8);
    }

    #[test]
    fn pairing_exit_needed_covers_pending_start_and_busy_pairing_view() {
        let mut model = Model::default();
        assert!(!pairing_exit_needed(&model));
        model.pairing_start_pending = true;
        assert!(pairing_exit_needed(&model));
        model.pairing_start_pending = false;
        model.view = View::Pairing;
        model.busy = true;
        assert!(pairing_exit_needed(&model));
        model.busy = false;
        assert!(!pairing_exit_needed(&model));
    }

    #[tokio::test]
    async fn local_log_loads_in_background_and_caches_result() {
        let dir = tempfile::tempdir().expect("temporary log directory");
        let path = dir.path().join("local.log");
        std::fs::write(&path, "older line\nnewest line\n").expect("write test log");
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            PathBuf::from("/nonexistent/limina-agent-local-log.sock"),
            Arc::clone(&model),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::LoadLocalLog(path))
            .expect("queue local log load");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if model.lock().expect("model mutex").local_log_loaded {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "local log did not load"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let model = model.lock().expect("model mutex");
            assert!(model.local_log_loaded);
            assert!(!model.local_log_loading);
            assert_eq!(
                model.local_log_tail.as_deref(),
                Some("older line\nnewest line")
            );
        }
        worker_handle.abort();
        let _ = worker_handle.await;
    }

    #[tokio::test]
    async fn stale_discovery_completion_does_not_overwrite_current_scan() {
        let initial = Model {
            view: View::Pairing,
            discovery_busy: true,
            ..Default::default()
        };
        let model = Arc::new(Mutex::new(initial));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            PathBuf::from("/nonexistent/limina-agent-discover-stale.sock"),
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        let peer = limina_discovery::Discovered {
            announcement: limina_discovery::Announcement::node(
                limina_proto::PeerId([3; 16]),
                "Stale peer",
                29381,
            ),
            address: "192.0.2.30:29381".parse().expect("address"),
        };
        actions_tx
            .send(Action::Discovered {
                token: 99,
                result: Ok(vec![peer]),
            })
            .expect("queue stale discovery result");
        actions_tx
            .send(Action::RequestQuit)
            .expect("queue barrier action");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = model
                    .lock()
                    .map(|model| model.close_request)
                    .unwrap_or(false);
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker processes stale discovery barrier");
        worker_handle.abort();
        let _ = worker_handle.await;
        let model = model.lock().expect("model mutex");
        assert!(model.discovery_busy);
        assert!(!model.discovery_completed);
        assert!(model.discovered.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leaving_pairing_view_cancels_active_pairing() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server_commands = commands.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                server_commands.lock().expect("commands mutex").push(line);
                let _ = stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await;
            }
        });
        let initial = Model {
            view: View::Pairing,
            pairing: Some(PairingInfo {
                code: "12345678".to_owned(),
                address: "127.0.0.1:29382".to_owned(),
                network_id: None,
                network_name: None,
                expires_at_unix_ms: None,
                source: None,
                single_use: true,
            }),
            ..Default::default()
        };
        let model = Arc::new(Mutex::new(initial));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::ShowSettings)
            .expect("queue settings navigation");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = model
                    .lock()
                    .map(|model| model.view == View::Settings && model.pairing.is_none())
                    .unwrap_or(false);
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker leaves pairing and cancels listener");
        let commands = commands.lock().expect("commands mutex").clone();
        assert!(
            commands
                .iter()
                .any(|line| line.contains("\"cmd\":\"pair_cancel\"")),
            "missing pair_cancel request: {commands:?}"
        );
        worker_handle.abort();
        let _ = worker_handle.await;
        server.abort();
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quit_interrupts_inflight_pending_control_wait() {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_stream, line) = mock_accept_command(&listener).await;
            let _ = request_tx.send(line);
            let _ = release_rx.await;
        });
        let model = Arc::new(Mutex::new(Model {
            control_backend: Some(ControlBackend::Service),
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::Away)
            .expect("queue pending control action");
        let request = tokio::time::timeout(Duration::from_secs(2), request_rx)
            .await
            .expect("pending control reached mock server")
            .expect("pending control request");
        assert!(
            request.contains("\"cmd\":\"away\""),
            "unexpected pending control request: {request:?}"
        );
        actions_tx
            .send(Action::Quit { force: true })
            .expect("queue quit while pending control waits");
        let exited = tokio::time::timeout(Duration::from_secs(5), &mut worker_handle).await;
        if exited.is_err() {
            worker_handle.abort();
            let _ = worker_handle.await;
        }
        let _ = release_tx.send(());
        let _ = server.await;
        exited
            .expect("Action::Quit must cancel the in-flight control wait")
            .expect("worker task");
        assert!(model.lock().expect("model mutex").pending_action.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_stream_reports_updates_before_disconnect_error() {
        use limina_ipc::Reply;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept status stream");
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read hello");
            assert!(
                line.contains("\"cmd\":\"hello\""),
                "unexpected hello: {line}"
            );
            let hello =
                serde_json::to_string(&Reply::ok("hello", None)).expect("hello reply") + "\n";
            write
                .write_all(hello.as_bytes())
                .await
                .expect("write hello");
            line.clear();
            reader
                .read_line(&mut line)
                .await
                .expect("read status subscribe");
            assert!(
                line.contains("\"cmd\":\"status_subscribe\""),
                "unexpected subscribe: {line}"
            );
            let initial = Status {
                local_peer_id: "peer-1".to_owned(),
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("status subscribed", Some(initial)))
                .expect("subscribe reply")
                + "\n";
            write
                .write_all(reply.as_bytes())
                .await
                .expect("write subscribe");
            let update = serde_json::to_string(&Status {
                local_peer_id: "peer-2".to_owned(),
                ..Default::default()
            })
            .expect("status update");
            write
                .write_all(format!("{update}\n").as_bytes())
                .await
                .expect("write status update");
            write.flush().await.expect("flush status updates");
        });

        let (actions_tx, mut actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut callbacks = 0usize;
        let result = status_subscription_once(&socket, &actions_tx, &mut || callbacks += 1).await;
        assert!(result.is_err(), "closing stream must report an error");
        assert_eq!(callbacks, 2);
        let mut peers = Vec::new();
        while let Ok(action) = actions_rx.try_recv() {
            match action {
                Action::StatusUpdate { status, .. } => peers.push(status.local_peer_id),
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert_eq!(peers, ["peer-1", "peer-2"]);
        server.await.expect("mock status server");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_stream_recovers_across_three_daemon_restarts() {
        use limina_ipc::Reply;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let (release_tx, mut release_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let server = tokio::spawn(async move {
            for cycle in 1u64..=3 {
                let (stream, _) = listener.accept().await.expect("accept status stream");
                let (read, mut write) = tokio::io::split(stream);
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read hello");
                assert!(
                    line.contains("\"cmd\":\"hello\""),
                    "unexpected hello: {line}"
                );
                let hello =
                    serde_json::to_string(&Reply::ok("hello", None)).expect("hello reply") + "\n";
                write
                    .write_all(hello.as_bytes())
                    .await
                    .expect("write hello");
                line.clear();
                reader
                    .read_line(&mut line)
                    .await
                    .expect("read status subscribe");
                assert!(
                    line.contains("\"cmd\":\"status_subscribe\""),
                    "unexpected subscribe: {line}"
                );
                let initial = Status {
                    local_peer_id: format!("{cycle:032x}"),
                    ..Default::default()
                };
                let reply = serde_json::to_string(&Reply::ok("status subscribed", Some(initial)))
                    .expect("subscribe reply")
                    + "\n";
                write
                    .write_all(reply.as_bytes())
                    .await
                    .expect("write subscribe");
                write.flush().await.expect("flush subscribe");
                release_rx.recv().await.expect("wait for release");
            }
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx,
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        for cycle in 1u64..=3 {
            let expected_peer = format!("{cycle:032x}");
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let online = model
                        .lock()
                        .map(|model| {
                            model.link_error.is_none()
                                && model.server.status.local_peer_id == expected_peer
                        })
                        .unwrap_or(false);
                    if online {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("status stream should come online");
            release_tx.send(()).expect("release status stream");
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let offline = model
                        .lock()
                        .map(|model| {
                            model.link_error.is_some()
                                && model.server.status.local_peer_id.is_empty()
                        })
                        .unwrap_or(false);
                    if offline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("status stream should report offline after restart");
        }
        worker_handle.abort();
        let _ = worker_handle.await;
        server.await.expect("mock restart server");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn request_quit_is_processed_while_pending_control_waits() {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_stream, line) = mock_accept_command(&listener).await;
            let _ = request_tx.send(line);
            let _ = release_rx.await;
        });
        let model = Arc::new(Mutex::new(Model {
            control_backend: Some(ControlBackend::Service),
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::Away)
            .expect("queue pending control action");
        let request = tokio::time::timeout(Duration::from_secs(2), request_rx)
            .await
            .expect("pending control reached mock server")
            .expect("pending control request");
        assert!(request.contains("\"cmd\":\"away\""), "{request}");
        actions_tx
            .send(Action::RequestQuit)
            .expect("queue quit request while control waits");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let close_requested = model
                    .lock()
                    .map(|model| model.close_request)
                    .unwrap_or(false);
                if close_requested {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("RequestQuit must not wait behind the pending control");
        actions_tx
            .send(Action::Quit { force: true })
            .expect("queue quit while control waits");
        let exited = tokio::time::timeout(Duration::from_secs(5), worker_handle).await;
        let _ = release_tx.send(());
        let _ = server.await;
        exited
            .expect("Action::Quit must exit promptly")
            .expect("worker task");
        assert!(model.lock().expect("model mutex").pending_action.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mutating_controls_are_applied_in_request_order() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server_commands = Arc::clone(&commands);
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, line) = mock_accept_command(&listener).await;
                server_commands
                    .lock()
                    .expect("commands mutex")
                    .push(line.clone());
                let reply = if line.contains("set_edge_suppress") {
                    Reply::ok("edge switching changed", None)
                } else {
                    Reply::ok("status", Some(Status::default()))
                };
                let text = serde_json::to_string(&reply).expect("reply JSON") + "\n";
                let _ = stream.write_all(text.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::SetEdgeSuppress(true))
            .expect("queue pause");
        actions_tx
            .send(Action::SetEdgeSuppress(false))
            .expect("queue resume");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if commands.lock().expect("commands mutex").len() >= 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("ordered control jobs should finish");
        assert!(
            model.lock().expect("model mutex").notice.is_none(),
            "edge suppress feedback should rely on the daemon notice toast"
        );
        worker_handle.abort();
        let _ = worker_handle.await;
        let lines = commands.lock().expect("commands mutex").clone();
        let suppress_lines: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("set_edge_suppress"))
            .collect();
        assert_eq!(suppress_lines.len(), 2, "unexpected commands: {lines:?}");
        assert!(
            suppress_lines[0].contains("true") && suppress_lines[1].contains("false"),
            "controls must dispatch in request order: {lines:?}"
        );
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn send_direct_files_task_captures_and_serves_with_notice() {
        use limina_ipc::{BulkStreamRole, Command, ControlConnection, DirectFileEvent, Reply};
        use limina_proto::wire::{
            self as lw, BulkEntry, BulkEntryKind, BulkFetchHeader, BulkFetchMode,
        };
        use tokio::io::AsyncReadExt;

        async fn accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.expect("hello") > 0);
            assert!(matches!(
                serde_json::from_str::<Command>(line.trim()),
                Ok(Command::Hello { .. })
            ));
            connection
                .write_json_line(&Reply::ok("hello", None))
                .await
                .expect("hello reply");
            connection
        }
        async fn read_command(connection: &mut ControlConnection) -> Option<Command> {
            let mut line = String::new();
            match connection.read_line(&mut line).await {
                Ok(0) | Err(_) => None,
                Ok(_) => serde_json::from_str(line.trim()).ok(),
            }
        }
        async fn accept_serve(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
            let mut connection = accept_hello(listener).await;
            let Some(Command::OpenBulkStream {
                role: BulkStreamRole::ServeOffer { .. },
                ..
            }) = read_command(&mut connection).await
            else {
                panic!("expected serve bulk stream");
            };
            connection
                .write_json_line(&Reply::ok("ready", None))
                .await
                .expect("bulk ready");
            connection
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("report.txt");
        std::fs::write(&file, b"report").expect("write");
        let socket = temp.path().join("agent-send.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut subscription = accept_hello(&mut listener).await;
            let Some(Command::DirectFileOfferSubscribe {
                target_peer,
                offer_id,
                file_summary,
            }) = read_command(&mut subscription).await
            else {
                panic!("expected offer subscription");
            };
            assert_eq!(target_peer, "22".repeat(16));
            assert_eq!(file_summary.entries, 1);
            subscription
                .write_json_line(&Reply::ok("subscribed", None))
                .await
                .expect("ack");
            subscription
                .write_json_line(&DirectFileEvent::Decision {
                    offer_id,
                    accepted: true,
                    reason: None,
                })
                .await
                .expect("decision");
            let manifest_meta = BulkFetchHeader {
                offer_id,
                mode: BulkFetchMode::ManifestOnly,
            }
            .encode_meta()
            .expect("manifest meta");
            subscription
                .write_json_line(&DirectFileEvent::ServeStream {
                    transfer_id: [0x71; 16],
                    offer_id,
                    lane: 4,
                    meta_cbor: manifest_meta,
                    lz4_allowed: false,
                })
                .await
                .expect("manifest event");
            let file_meta = BulkFetchHeader {
                offer_id,
                mode: BulkFetchMode::FileRange {
                    file_index: 0,
                    start_offset: 0,
                },
            }
            .encode_meta()
            .expect("file meta");
            subscription
                .write_json_line(&DirectFileEvent::ServeStream {
                    transfer_id: [0x72; 16],
                    offer_id,
                    lane: 4,
                    meta_cbor: file_meta,
                    lz4_allowed: false,
                })
                .await
                .expect("file event");
            for transfer_id in [[0x71u8; 16], [0x72u8; 16]] {
                let bulk = accept_serve(&mut listener).await;
                let (mut read, _write) = bulk.into_split();
                let mut bytes = Vec::new();
                read.read_to_end(&mut bytes).await.expect("read bulk");
                assert!(!bytes.is_empty());
                subscription
                    .write_json_line(&DirectFileEvent::StreamFinished {
                        transfer_id,
                        ok: true,
                    })
                    .await
                    .expect("stream finished");
            }
            let _ = (
                BulkEntry {
                    rel_path: String::new(),
                    entry_kind: BulkEntryKind::File,
                    size: 0,
                    mtime_unix: 0,
                    executable: false,
                },
                lw::BulkManifest {
                    offer_id,
                    entries: Vec::new(),
                    skipped_symlinks: 0,
                },
            );
        });

        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    local_peer_id: "11".repeat(16),
                    clipboard_max_file_mib: 1,
                    peers: vec![limina_ipc::PeerView {
                        peer_id: "22".repeat(16),
                        name: "Desk".to_owned(),
                        address: None,
                        pinned_address: None,
                        connected: true,
                        app_version: None,
                        rtt_ms: None,
                        rttvar_ms: None,
                    }],
                    ..Status::default()
                },
            },
            ..Default::default()
        }));
        let repaint = Arc::new(Mutex::new(None));
        let task = tokio::spawn(send_direct_files_task(
            socket.clone(),
            Arc::clone(&model),
            Arc::clone(&repaint),
            "22".repeat(16),
            vec![file],
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let expected_en =
            i18n::text(i18n::Lang::En, Key::NoticeFilesSent).replace("{device}", "Desk");
        let expected_zh =
            i18n::text(i18n::Lang::Zh, Key::NoticeFilesSent).replace("{device}", "Desk");
        let mut final_notice = None;
        while tokio::time::Instant::now() < deadline {
            if let Ok(model) = model.lock()
                && let Some(notice) = model.notice.as_deref()
                && (notice == expected_en || notice == expected_zh)
            {
                final_notice = Some(notice.to_owned());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.await.expect("send task");
        server.await.expect("server task");
        assert!(
            final_notice.is_some(),
            "sender must finish with a sent notice"
        );
        assert!(model.lock().expect("model").error.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn respond_direct_file_offer_control_job_sends_command() {
        use tokio::io::AsyncWriteExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("agent-respond.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind");
        let offer_id = [0x66u8; 16];
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert!(
                request.contains("\"cmd\":\"respond_direct_file_offer\""),
                "{request}"
            );
            assert!(request.contains("\"accepted\":true"), "{request}");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"answered\"}\n")
                .await
                .expect("reply");
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                .await
                .expect("status");
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, _actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let (jobs_tx, jobs_rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(run_control_task(
            ControlTaskDeps {
                socket,
                model: Arc::clone(&model),
                repaint: Arc::new(Mutex::new(None)),
                actions_tx,
                resume_generation: Arc::new(AtomicU64::new(0)),
                auto_resume_busy: Arc::new(AtomicBool::new(false)),
                calibration_outbox: Arc::new(Mutex::new(CalibrationOutbox::default())),
                calibration_wake: Arc::new(Notify::new()),
            },
            jobs_rx,
        ));
        jobs_tx
            .send(ControlJob::RespondDirectFileOffer {
                offer_id,
                accepted: true,
            })
            .await
            .expect("queue job");
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server timeout")
            .expect("server task");
        task.abort();
        let _ = task.await;
        assert!(model.lock().expect("model").error.is_none());
    }
}
