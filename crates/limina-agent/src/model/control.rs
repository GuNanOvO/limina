use super::*;

use limina_ipc::ControlClient;

pub(super) fn command_timeout(command: &Command) -> Duration {
    match command {
        Command::Hello { .. }
        | Command::Status
        | Command::StatusSubscribe
        | Command::Shutdown
        | Command::PrepareQuit
        | Command::ReadNodeLog { .. }
        | Command::CalibrationOpen { .. }
        | Command::CalibrationDraft { .. }
        | Command::CalibrationPointer { .. }
        | Command::CalibrationGesture { .. }
        | Command::CalibrationAction { .. } => Duration::from_secs(2),
        _ => Duration::from_secs(40),
    }
}

fn connect_error(socket: &Path, err: std::io::Error) -> String {
    i18n::format(
        Key::ErrorDaemonUnavailable,
        &[("error", &format!("{}: {err}", socket.display()))],
    )
}

pub(super) async fn exchange(
    client: &mut ControlClient,
    command: &Command,
) -> Result<Reply, String> {
    let line = serde_json::to_string(command).map_err(|_| t(Key::ErrorInvalidReply).to_owned())?;
    client
        .write_line(&line)
        .await
        .map_err(|err| i18n::format(Key::ErrorControlWrite, &[("error", &err.to_string())]))?;
    let mut reply = String::new();
    client
        .read_line(&mut reply)
        .await
        .map_err(|err| i18n::format(Key::ErrorControlRead, &[("error", &err.to_string())]))?;
    serde_json::from_str(reply.trim())
        .map_err(|err| i18n::format(Key::ErrorInvalidReply, &[("error", &err.to_string())]))
}

pub(super) async fn control(socket: &Path, command: &Command) -> Result<Reply, String> {
    control_with_backend(socket, command)
        .await
        .map(|(reply, _)| reply)
}

/// Send idempotent calibration updates over one persistent control connection.
/// A broken connection is reconnected once; stale queued updates are already
/// collapsed to latest-wins by the caller's outbox.
pub(super) async fn calibration_command(
    socket: &Path,
    client: &mut Option<ControlClient>,
    command: &Command,
) -> Result<Reply, String> {
    tokio::time::timeout(command_timeout(command), async {
        if client.is_none() {
            let (connected, _backend) = connect_control(socket).await?;
            *client = Some(connected);
        }
        let Some(active) = client.as_mut() else {
            return Err(t(Key::ErrorDaemonTimeout).to_owned());
        };
        if let Ok(reply) = exchange(active, command).await {
            return Ok(reply);
        }
        *client = None;
        let (mut fresh, _backend) = connect_control(socket).await?;
        let reply = exchange(&mut fresh, command).await?;
        *client = Some(fresh);
        Ok(reply)
    })
    .await
    .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())?
}

pub(super) async fn control_with_backend(
    socket: &Path,
    command: &Command,
) -> Result<(Reply, ControlBackend), String> {
    tokio::time::timeout(
        command_timeout(command),
        control_inner_with_backend(socket, command),
    )
    .await
    .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())?
}

pub(super) async fn connect_control(
    socket: &Path,
) -> Result<(ControlClient, ControlBackend), String> {
    let (mut client, backend) = crate::platform::control::connect(socket)
        .await
        .map_err(|err| connect_error(socket, err))?;
    let hello = client
        .handshake(env!("CARGO_PKG_VERSION"))
        .await
        .map_err(|err| {
            i18n::format(
                Key::ErrorControlRead,
                &[("error", &format!("version handshake failed: {err}"))],
            )
        })?;
    if !hello.ok {
        return Err(reply_error_text(&hello));
    }
    Ok((client, backend))
}

async fn control_inner_with_backend(
    socket: &Path,
    command: &Command,
) -> Result<(Reply, ControlBackend), String> {
    let (mut client, backend) = connect_control(socket).await?;
    let reply = exchange(&mut client, command).await?;
    Ok((reply, backend))
}

/// One connection of the authoritative status push stream. The reply to
/// StatusSubscribe carries the initial snapshot; every subsequent line is a
/// raw `Status` snapshot for an actual change.
pub(super) async fn status_subscription_once(
    socket: &Path,
    actions: &tokio::sync::mpsc::UnboundedSender<Action>,
    on_status: &mut impl FnMut(),
) -> Result<(), String> {
    let (mut client, backend) = connect_control(socket).await?;
    let reply = tokio::time::timeout(
        command_timeout(&Command::StatusSubscribe),
        exchange(&mut client, &Command::StatusSubscribe),
    )
    .await
    .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())??;
    if !reply.ok {
        return Err(reply_error_text(&reply));
    }
    if let Some(status) = reply.status {
        if actions
            .send(Action::StatusUpdate {
                status: Box::new(status),
                backend: Some(backend),
            })
            .is_err()
        {
            return Ok(());
        }
        on_status();
    }
    loop {
        let mut line = String::new();
        let read = client
            .read_line(&mut line)
            .await
            .map_err(|err| i18n::format(Key::ErrorControlRead, &[("error", &err.to_string())]))?;
        if read == 0 {
            return Err(t(Key::ErrorStatusStreamClosed).to_owned());
        }
        let status: Status = serde_json::from_str(line.trim())
            .map_err(|err| i18n::format(Key::ErrorInvalidReply, &[("error", &err.to_string())]))?;
        if actions
            .send(Action::StatusUpdate {
                status: Box::new(status),
                backend: Some(backend),
            })
            .is_err()
        {
            return Ok(());
        }
        on_status();
    }
}

#[cfg(all(test, unix))]
pub(super) async fn control_inner(socket: &Path, command: &Command) -> Result<Reply, String> {
    control_inner_with_backend(socket, command)
        .await
        .map(|(reply, _)| reply)
}

/// Release every active lease and stop local capture without stopping the
/// daemon. Windows service mode uses this before the SCM stop so a failed
/// stop cannot leave an input grab behind.
#[cfg(windows)]
async fn prepare_service_quit(client: &mut ControlClient) -> Result<(), String> {
    let reply = tokio::time::timeout(
        command_timeout(&Command::PrepareQuit),
        exchange(client, &Command::PrepareQuit),
    )
    .await
    .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())??;
    if reply.ok {
        Ok(())
    } else {
        Err(reply_error_text(&reply))
    }
}

struct DaemonStopError {
    message: String,
    #[cfg(windows)]
    scm_attempted: bool,
}

impl DaemonStopError {
    fn before_scm(message: String) -> Self {
        Self {
            message,
            #[cfg(windows)]
            scm_attempted: false,
        }
    }

    #[cfg(windows)]
    fn after_scm(message: String) -> Self {
        Self {
            message,
            scm_attempted: true,
        }
    }
}

/// A daemon that was never connected or was explicitly portable has no
/// service to stop. A remembered service backend remains an error until SCM
/// confirms the stop.
fn accepts_missing_daemon(known: Option<ControlBackend>) -> bool {
    known.is_none() || known == Some(ControlBackend::Portable)
}

/// Windows may stop an installed service through the SCM when its control
/// pipe is unavailable, but never retry after `stop_node` already ran.
#[cfg(any(windows, test))]
fn should_try_scm_stop(
    known: Option<ControlBackend>,
    service_installed: bool,
    scm_attempted: bool,
) -> bool {
    !scm_attempted
        && (known == Some(ControlBackend::Service) || (known.is_none() && service_installed))
}

/// Stop a daemon that the agent owns, or one that exits cleanly on Shutdown.
/// Linux's system daemon and all portable daemons accept Shutdown; the Windows
/// service is stopped through the SCM after capture is released.
async fn stop_daemon(socket: &Path) -> Result<ControlBackend, DaemonStopError> {
    let connected =
        tokio::time::timeout(command_timeout(&Command::Shutdown), connect_control(socket))
            .await
            .map_err(|_| DaemonStopError::before_scm(t(Key::ErrorDaemonTimeout).to_owned()))?;
    let (mut client, backend) = connected.map_err(DaemonStopError::before_scm)?;
    match backend {
        ControlBackend::Portable => {
            // The daemon exits without a reply once it has released the
            // helper. A read error here is the expected close, not a failure.
            let _ = tokio::time::timeout(
                command_timeout(&Command::Shutdown),
                exchange(&mut client, &Command::Shutdown),
            )
            .await;
        }
        ControlBackend::Service => {
            #[cfg(windows)]
            {
                prepare_service_quit(&mut client)
                    .await
                    .map_err(DaemonStopError::before_scm)?;
                drop(client);
                tokio::task::spawn_blocking(crate::platform::service::stop_node)
                    .await
                    .map_err(|_| DaemonStopError::after_scm(t(Key::ErrorQuitInternal).to_owned()))?
                    .map_err(|err| {
                        DaemonStopError::after_scm(i18n::format(
                            Key::ErrorQuitFailed,
                            &[("error", &err.to_string())],
                        ))
                    })?;
            }
            #[cfg(not(windows))]
            {
                // The Linux system daemon handles a clean Shutdown itself and
                // releases helper devices before exiting.
                let _ = tokio::time::timeout(
                    command_timeout(&Command::Shutdown),
                    exchange(&mut client, &Command::Shutdown),
                )
                .await;
            }
        }
    }
    Ok(backend)
}

/// Quit sequence: release capture through IPC, stop the daemon, then stop the
/// user bridge. Only return Ok once every reachable component was asked to
/// stop; the caller exits the agent only on Ok.
pub(super) async fn shutdown_for_quit<F>(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    stop_bridge: F,
) -> Result<(), String>
where
    F: FnOnce() -> std::io::Result<()>,
{
    let (known, _windows_service_installed) = model
        .lock()
        .map(|model| (model.control_backend, model.windows_service_installed))
        .unwrap_or((None, false));
    let (backend, stop_result): (Option<ControlBackend>, Result<(), String>) =
        match stop_daemon(socket).await {
            Ok(backend) => (Some(backend), Ok(())),
            Err(err) => {
                // A Windows service may still be stoppable even when its
                // control pipe is unavailable. Do not retry SCM after
                // stop_node already ran and failed.
                #[cfg(windows)]
                if should_try_scm_stop(known, _windows_service_installed, err.scm_attempted) {
                    let stopped = tokio::task::spawn_blocking(crate::platform::service::stop_node)
                        .await
                        .map_err(|_| t(Key::ErrorQuitInternal).to_owned())?
                        .map_err(|err| {
                            i18n::format(Key::ErrorQuitFailed, &[("error", &err.to_string())])
                        });
                    (None, stopped)
                } else {
                    (
                        None,
                        if accepts_missing_daemon(known) {
                            Ok(())
                        } else {
                            Err(err.message)
                        },
                    )
                }
                #[cfg(not(windows))]
                {
                    (
                        None,
                        if accepts_missing_daemon(known) {
                            Ok(())
                        } else {
                            Err(err.message)
                        },
                    )
                }
            }
        };
    if let Ok(mut model) = model.lock() {
        model.control_backend = backend;
    }
    stop_result?;
    if let Err(err) = stop_bridge() {
        return Err(i18n::format(
            Key::ErrorQuitFailed,
            &[("error", &err.to_string())],
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn wake_notifies_event_loop_when_egui_callback_is_throttled() {
        use std::sync::atomic::AtomicUsize;

        let ctx = egui::Context::default();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let callback_count = Arc::clone(&callbacks);
        ctx.set_request_repaint_callback(move |_| {
            callback_count.fetch_add(1, Ordering::SeqCst);
        });
        // An immediate repaint requested during a pass leaves egui's cached
        // delay at zero. A following zero-delay request is intentionally
        // silent, which used to strand hidden-window calibration overlays.
        let _ = ctx.run(egui::RawInput::default(), |ctx| ctx.request_repaint());
        let before = callbacks.load(Ordering::SeqCst);
        let notified = Arc::new(AtomicUsize::new(0));
        let notify_count = Arc::clone(&notified);
        let handle = Arc::new(Mutex::new(Some(RepaintHandle::new(ctx, move || {
            notify_count.fetch_add(1, Ordering::SeqCst);
        }))));
        wake(&handle, false);
        assert_eq!(notified.load(Ordering::SeqCst), 1);
        assert_eq!(callbacks.load(Ordering::SeqCst), before);
    }

    #[test]
    fn reply_errors_drop_raw_english_details() {
        crate::i18n::set_lang(crate::i18n::Lang::Zh);
        for code in [
            ReplyCode::InvalidSettings,
            ReplyCode::SettingsRejected,
            ReplyCode::CaptureSuspended,
        ] {
            let reply = Reply::coded(code, "raw internal detail");
            let text = reply_error_text(&reply);
            assert_eq!(text, i18n::error_text(code, &reply.params));
            assert!(!text.contains("raw internal detail"));
        }
        let raw = Reply::error("internal protocol text");
        assert_eq!(reply_error_text(&raw), t(Key::ErrorInvalidReply));
        crate::i18n::set_lang(crate::i18n::Lang::En);
    }

    #[test]
    fn pairing_connect_errors_append_firewall_hint() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        for code in [
            ReplyCode::PairingConnectFailed,
            ReplyCode::PairingConnectTimeout,
        ] {
            let reply = Reply::coded(code, "raw detail");
            let text = reply_error_text(&reply);
            assert!(text.ends_with(t(Key::ErrorFirewallPairingHint)));
            assert!(!text.contains("raw detail"));
        }
        let other = Reply::coded(ReplyCode::InvalidSettings, "raw detail");
        assert!(!reply_error_text(&other).contains(t(Key::ErrorFirewallPairingHint)));
    }

    #[test]
    fn internal_quit_error_has_no_unfilled_placeholder() {
        assert!(!t(Key::ErrorQuitInternal).contains("{error}"));
    }

    #[test]
    fn missing_daemon_accepts_unknown_and_portable_only() {
        assert!(accepts_missing_daemon(None));
        assert!(accepts_missing_daemon(Some(ControlBackend::Portable)));
        assert!(!accepts_missing_daemon(Some(ControlBackend::Service)));
    }

    #[cfg(any(windows, test))]
    #[test]
    fn scm_stop_is_only_used_before_it_was_attempted() {
        assert!(should_try_scm_stop(
            Some(ControlBackend::Service),
            false,
            false
        ));
        assert!(should_try_scm_stop(None, true, false));
        assert!(!should_try_scm_stop(None, false, false));
        assert!(!should_try_scm_stop(
            Some(ControlBackend::Portable),
            true,
            false
        ));
        assert!(!should_try_scm_stop(
            Some(ControlBackend::Service),
            true,
            true
        ));
    }

    #[tokio::test]
    async fn quit_releases_and_stops_a_reachable_daemon_before_the_bridge() {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, line) = crate::model::mock_accept_command(&listener).await;
            stream
                .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                .await
                .expect("write shutdown reply");
            line
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_by_worker = stopped.clone();
        shutdown_for_quit(&socket, &model, move || {
            stopped_by_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await
        .expect("portable quit");
        let request = server.await.expect("server task");
        assert_eq!(request, "{\"cmd\":\"shutdown\"}\n");
        assert!(stopped.load(Ordering::SeqCst));
        assert_eq!(
            model.lock().expect("model mutex").control_backend,
            Some(ControlBackend::Portable)
        );
    }

    #[tokio::test]
    async fn unreachable_portable_daemon_is_already_stopped_but_bridge_is_stopped() {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("missing.sock");
        let model = Arc::new(Mutex::new(Model {
            control_backend: Some(ControlBackend::Portable),
            ..Default::default()
        }));
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_by_worker = stopped.clone();
        shutdown_for_quit(&socket, &model, move || {
            stopped_by_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await
        .expect("an unreachable portable daemon is gone");
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn unreachable_service_daemon_reports_failure_before_stopping_the_bridge() {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("missing.sock");
        let model = Arc::new(Mutex::new(Model {
            control_backend: Some(ControlBackend::Service),
            ..Default::default()
        }));
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_by_worker = stopped.clone();
        let result = shutdown_for_quit(&socket, &model, move || {
            stopped_by_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(
            result.is_err(),
            "a service daemon must be confirmed stopped"
        );
        assert!(!stopped.load(Ordering::SeqCst));
    }
}

pub(super) fn reply_error_text(reply: &Reply) -> String {
    let mut text = match reply.code {
        Some(code) => i18n::error_text(code, &reply.params),
        None => t(Key::ErrorInvalidReply).to_owned(),
    };
    if matches!(
        reply.code,
        Some(limina_ipc::ReplyCode::PairingConnectFailed)
            | Some(limina_ipc::ReplyCode::PairingConnectTimeout)
    ) {
        text.push('\n');
        text.push_str(t(Key::ErrorFirewallPairingHint));
    }
    text
}

pub(super) fn setup_error_text(error: SetupError) -> String {
    match error {
        SetupError::SudoFailed(error) => crate::platform::ActionError::from_code(&error)
            .map(crate::platform::ActionError::message)
            .unwrap_or_else(|| t(Key::SetupSudoFailed).to_owned()),
        SetupError::PkexecFailed(error) => crate::platform::ActionError::from_code(&error)
            .map(crate::platform::ActionError::message)
            .unwrap_or_else(|| t(Key::SetupPkexecFailed).to_owned()),
        SetupError::HelperMissing => t(Key::SetupHelperMissing).to_owned(),
        SetupError::Unsupported => t(Key::SetupFailed).to_owned(),
        SetupError::Multiple(errors) => errors
            .into_iter()
            .map(setup_error_text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn apply_server_status(
    model: &mut Model,
    status: Status,
    backend: Option<ControlBackend>,
) {
    if let Some(backend) = backend {
        model.control_backend = Some(backend);
    }
    let previous = model.server.status.clone();
    let was_offline = previous.local_peer_id.is_empty();
    if previous.active_network.as_deref() != status.active_network.as_deref() {
        model.topology_reset_generation = model.topology_reset_generation.wrapping_add(1);
        model.topology_reset_network = None;
        model.topology_reset_revision = None;
    }
    model.draft.sync_peer_pinned_addresses(&previous, &status);
    if let Some(target) = model.draft.network_name_target.as_deref() {
        let still_known = status.active_network.as_deref() == Some(target)
            || status
                .networks
                .iter()
                .any(|network| network.id == target && !network.closed);
        if !still_known {
            model.draft.network_name_draft = None;
            model.draft.network_name_target = None;
            model.draft.touch_network_name();
        }
    }
    let old_receiver = ReceiverSettings::from_status(&previous);
    let fresh_receiver = ReceiverSettings::from_status(&status);
    let before_receiver = model.draft.receiver.clone();
    let mut conflict = false;
    if was_offline {
        model.draft.receiver = fresh_receiver;
    } else {
        conflict = model
            .draft
            .receiver
            .sync_from_server(&old_receiver, &fresh_receiver);
    }
    if model.draft.receiver != before_receiver {
        model.draft.touch_receiver();
    }
    model.server.status = status;
    model.link_error = None;
    let pairing = model.server.status.pairing.clone();
    if let Some(error) = model.server.status.pairing_error.clone() {
        if pairing_error_is_expired(&error) {
            // The daemon clears its pairing info and starts a cooldown when a
            // code expires. Keep the explicit expired state so the regenerate
            // action remains available instead of replacing it with a raw
            // one-line daemon error.
            model.pairing_expired = true;
            if model.error.as_deref() == Some(error.as_str()) {
                model.error = None;
            }
            if !model.pairing_start_pending {
                model.busy = false;
            }
            if pairing.is_some() {
                model.pairing = pairing;
            }
        } else {
            model.error = Some(error);
            if !model.pairing_start_pending {
                model.busy = false;
            }
            model.pairing = None;
            model.pairing_expired = false;
        }
    } else if let Some(result) = model.server.status.pairing_result.clone() {
        if model.last_pairing_result.as_deref() != Some(result.as_str()) {
            if model.view == View::Pairing {
                let return_view = model.pairing_return;
                set_view(model, return_view);
                reset_discovery(model);
            }
            model.notice = Some(
                match (
                    model.server.status.pairing_peer_name.as_deref(),
                    model.server.status.local_name.as_deref(),
                ) {
                    (Some(peer), Some(local)) => i18n::format(
                        Key::NoticePairingCompletedDetail,
                        &[
                            ("peer", i18n::display_device_name(peer)),
                            ("local", i18n::display_device_name(local)),
                        ],
                    ),
                    _ => result.clone(),
                },
            );
            model.last_pairing_result = Some(result);
        }
        model.pairing = pairing;
        model.pairing_expired = false;
    } else if model.server.status.pairing_active {
        model.pairing_expired = false;
        if pairing.is_some() {
            model.pairing = pairing;
        }
    } else {
        if pairing.is_none() && model.pairing.is_some() {
            model.notice = Some(t(Key::PairingEnded).to_owned());
        }
        model.pairing = pairing;
        model.pairing_expired = false;
    }
    if conflict {
        model.notice = Some(t(Key::NoticeSettingsChangedExternally).to_owned());
    }
}

pub(super) fn apply_reply(model: &Arc<Mutex<Model>>, reply: Reply) {
    let error_text = (!reply.ok).then(|| reply_error_text(&reply));
    if let Ok(mut model) = model.lock() {
        if let Some(status) = reply.status {
            apply_server_status(&mut model, status, None);
        }
        model.busy = false;
        if reply.ok {
            model.error = None;
        } else {
            model.error = error_text;
        }
    }
}

pub(super) fn set_error(model: &Arc<Mutex<Model>>, error: String) {
    if let Ok(mut model) = model.lock() {
        model.busy = false;
        model.error = Some(error);
    }
}

pub(super) fn set_topology_error(
    model: &Arc<Mutex<Model>>,
    error: String,
    expected_network_id: String,
    expected_revision: u64,
) {
    if let Ok(mut model) = model.lock() {
        model.busy = false;
        model.error = Some(error);
        model.topology_reset_generation = model.topology_reset_generation.wrapping_add(1);
        model.topology_reset_network = Some(expected_network_id);
        model.topology_reset_revision = Some(expected_revision);
    }
}

pub(super) fn set_visible(model: &Arc<Mutex<Model>>, visible: bool) {
    if let Ok(mut model) = model.lock() {
        model.visible = visible;
    }
}

pub(super) fn apply_status_disconnect(model: &mut Model, err: String) {
    model.link_error = Some(err);
    model.busy = false;
    model.pairing = None;
    model.pairing_start_pending = false;
    model.pairing_expired = false;
    model.pairing_stage = PairingStage::None;
    model.pending_action = None;
    model.server.status.connected = false;
    model.server.status.pairing_active = false;
    model.server.status.pairing = None;
    model.server.status.local_peer_id.clear();
    model.server.status.session.clear();
    model.server.status.capture.clear();
    model.server.status.capture_effective = false;
    model.server.status.capture_block_reason = None;
    model.server.status.outbound = None;
    model.server.status.inbounds.clear();
    model.server.status.last_peer_error = None;
    model.server.status.network_sync_error = None;
    model.server.status.layout_warning = None;
}

pub(super) async fn refresh(socket: &Path, model: &Arc<Mutex<Model>>) {
    #[cfg(windows)]
    refresh_windows_probes(model).await;
    match control_with_backend(socket, &Command::Status).await {
        Ok((reply, backend)) => {
            if let Ok(mut model) = model.lock() {
                if let Some(status) = reply.status {
                    apply_server_status(&mut model, status, Some(backend));
                } else {
                    model.control_backend = Some(backend);
                    model.link_error = None;
                }
            }
        }
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                apply_status_disconnect(&mut model, err);
            }
        }
    }
}

/// Cached result of synchronous Windows SCM/COM probes.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct WindowsProbeCache {
    at: std::time::Instant,
    service_installed: bool,
    public_network: bool,
}

#[cfg(windows)]
async fn refresh_windows_probes(model: &Arc<Mutex<Model>>) {
    use std::sync::{LazyLock, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    const PROBE_TTL: Duration = Duration::from_secs(2);
    static CACHE: LazyLock<StdMutex<Option<WindowsProbeCache>>> =
        LazyLock::new(|| StdMutex::new(None));

    let cached = CACHE
        .lock()
        .ok()
        .and_then(|cache| *cache)
        .filter(|cache| cache.at.elapsed() < PROBE_TTL);
    let (service_installed, public_network) = match cached {
        Some(cache) => (cache.service_installed, cache.public_network),
        None => {
            let Ok((service_installed, public_network)) = tokio::task::spawn_blocking(|| {
                (
                    crate::platform::limina_service_installed(),
                    crate::platform::public_network_active(),
                )
            })
            .await
            else {
                return;
            };
            if let Ok(mut cache) = CACHE.lock() {
                *cache = Some(WindowsProbeCache {
                    at: Instant::now(),
                    service_installed,
                    public_network,
                });
            }
            (service_installed, public_network)
        }
    };
    if let Ok(mut model) = model.lock() {
        model.windows_service_installed = service_installed;
        model.public_network = public_network;
    }
}

/// Reveal the pairing window without waiting for a status round-trip; the
/// caller refreshes afterwards.
pub(super) fn show_pair(model: &Arc<Mutex<Model>>, mode: PairingMode) {
    if let Ok(mut model) = model.lock() {
        model.visible = true;
        if model.view != View::Pairing {
            model.pairing_return = model.view;
        }
        set_view(&mut model, View::Pairing);
        model.pairing_mode = mode;
        model.pairing_stage = PairingStage::None;
        model.error = None;
        reset_discovery(&mut model);
    }
}

pub(super) fn begin_pairing_start(model: &Arc<Mutex<Model>>) {
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.pairing_start_pending = true;
        model.pairing_stage = PairingStage::None;
        model.error = None;
        reset_discovery(&mut model);
    }
}

/// Run PairStart outside the worker loop. The daemon starts a short cooldown
/// after an expired code; retry it here so regenerating works, while selecting
/// on `cancel` keeps Cancel/Back responsive and aborts a pending retry.
pub(super) async fn pair_start(
    socket: &Path,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Option<Result<Reply, String>> {
    let mut cooldown_retries = 0;
    loop {
        let next = tokio::select! {
            _ = &mut cancel => return None,
            next = control(
                socket,
                &Command::PairStart {
                    listen: None,
                    intent: limina_ipc::PairingTarget::Auto,
                },
            ) => next,
        };
        let wait = match &next {
            Ok(reply) => pairing_cooldown_wait_seconds(reply),
            Err(_) => None,
        };
        if let Some(wait) = wait
            && cooldown_retries < 2
        {
            cooldown_retries += 1;
            tokio::select! {
                _ = &mut cancel => return None,
                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            }
            continue;
        }
        return Some(next);
    }
}

pub(super) fn apply_pair_start_result(model: &Arc<Mutex<Model>>, result: Result<Reply, String>) {
    match result {
        Ok(reply) => {
            let pairing = reply
                .status
                .as_ref()
                .and_then(|status| status.pairing.clone());
            let ok = reply.ok;
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                model.pairing_start_pending = false;
                if let Some(pairing) = pairing {
                    model.pairing = Some(pairing);
                    model.pairing_expired = false;
                } else if ok {
                    model.pairing_expired = false;
                }
                model.notice = None;
            }
        }
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                model.busy = false;
                model.pairing_start_pending = false;
                model.error = Some(err);
            }
        }
    }
}

pub(super) async fn cancel(socket: &Path, model: &Arc<Mutex<Model>>) {
    let result = control(socket, &Command::PairCancel).await;
    if let Ok(mut model) = model.lock() {
        model.busy = false;
        model.pairing_start_pending = false;
        model.pairing_stage = PairingStage::None;
        if result.is_ok() {
            model.pairing = None;
            model.pairing_expired = false;
            reset_discovery(&mut model);
            model.notice = Some(t(Key::NoticePairingCancelled).to_owned());
        } else if let Err(err) = result {
            model.error = Some(err);
        }
    }
}

pub(super) async fn set_device_name(socket: &Path, model: &Arc<Mutex<Model>>, name: String) {
    let name = match normalized_device_name(&name) {
        Ok(name) => name,
        Err(error) => {
            set_error(model, error);
            return;
        }
    };
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.error = None;
    }
    let result = control(socket, &Command::SetDeviceName { name: name.clone() }).await;
    let had_status = matches!(&result, Ok(reply) if reply.ok && reply.status.is_some());
    match result {
        Ok(reply) if reply.ok => {
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                if !had_status {
                    model.server.status.local_name = Some(name);
                }
                model.draft.device_name_draft = None;
                model.draft.touch_device_name();
                model.notice = Some(t(Key::NoticeDeviceNameUpdated).to_owned());
            }
        }
        Ok(reply) => {
            let error = if reply.code == Some(ReplyCode::InvalidSettings) {
                t(Key::ErrorDeviceNameInvalid).to_owned()
            } else {
                reply_error_text(&reply)
            };
            set_error(model, error);
        }
        Err(err) => set_error(model, err),
    }
}

pub(super) async fn set_peer_pinned_address(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    peer_id: String,
    address: Option<String>,
) {
    let normalized = match address.as_deref() {
        None => None,
        Some(raw) => match validate_pinned_address(raw) {
            Ok(address) => address,
            Err(error) => {
                set_error(model, error);
                return;
            }
        },
    };
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.error = None;
    }
    let result = control(
        socket,
        &Command::SetPeerPinnedAddress {
            peer_id: peer_id.clone(),
            address: normalized.clone(),
        },
    )
    .await;
    match result {
        Ok(reply) if reply.ok => {
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                for peer in &mut model.server.status.peers {
                    if peer.peer_id.eq_ignore_ascii_case(&peer_id) {
                        peer.pinned_address = normalized.clone();
                    }
                }
                for network in &mut model.server.status.networks {
                    for peer in &mut network.members {
                        if peer.peer_id.eq_ignore_ascii_case(&peer_id) {
                            peer.pinned_address = normalized.clone();
                        }
                    }
                }
                model.draft.peer_pinned_address_drafts.remove(&peer_id);
                model.notice = Some(
                    if normalized.is_some() {
                        t(Key::NoticePinnedAddressUpdated)
                    } else {
                        t(Key::NoticePinnedAddressCleared)
                    }
                    .to_owned(),
                );
            }
        }
        Ok(reply) => {
            let error = if reply.code == Some(ReplyCode::InvalidSettings) {
                t(Key::ErrorPinnedAddressInvalid).to_owned()
            } else {
                reply_error_text(&reply)
            };
            set_error(model, error);
        }
        Err(err) => set_error(model, err),
    }
}

pub(super) async fn rename_network(socket: &Path, model: &Arc<Mutex<Model>>, name: String) {
    let name = match normalized_network_name(&name) {
        Ok(name) => name,
        Err(error) => {
            set_error(model, error);
            return;
        }
    };
    let (active_id, target_id, target_exists) = if let Ok(model) = model.lock() {
        let active = model.server.status.active_network.clone();
        let target = model.draft.network_name_target.clone();
        let exists = target.as_deref().is_some_and(|target| {
            active.as_deref() == Some(target)
                || model
                    .server
                    .status
                    .networks
                    .iter()
                    .any(|network| network.id == target && !network.closed)
        });
        (active, target, exists)
    } else {
        (None, None, false)
    };
    let id = match target_id {
        Some(target) if target_exists => target,
        Some(_) => {
            if let Ok(mut model) = model.lock() {
                model.draft.network_name_draft = None;
                model.draft.network_name_target = None;
                model.draft.touch_network_name();
            }
            set_error(model, t(Key::ErrorNetworkChanged).to_owned());
            return;
        }
        None => {
            let Some(active_id) = active_id else {
                if let Ok(mut model) = model.lock() {
                    model.draft.network_name_draft = None;
                    model.draft.network_name_target = None;
                    model.draft.touch_network_name();
                }
                set_error(model, t(Key::ErrorCodeNoActiveNetwork).to_owned());
                return;
            };
            active_id
        }
    };
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.error = None;
    }
    let result = control(
        socket,
        &Command::NetworkRename {
            id: id.clone(),
            name: name.clone(),
        },
    )
    .await;
    match result {
        Ok(reply) if reply.ok => {
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                if let Some(network) = model
                    .server
                    .status
                    .networks
                    .iter_mut()
                    .find(|network| network.id == id)
                {
                    network.name = name.clone();
                }
                if model
                    .draft
                    .network_name_target
                    .as_deref()
                    .is_none_or(|target| target == id)
                {
                    model.draft.network_name_draft = None;
                    model.draft.network_name_target = None;
                    model.draft.touch_network_name();
                }
                model.notice = Some(i18n::format(
                    Key::NoticeNetworkRenamed,
                    &[("network", &name)],
                ));
            }
        }
        Ok(reply) => {
            let error = if reply.code == Some(ReplyCode::InvalidSettings) {
                t(Key::ErrorNetworkNameInvalid).to_owned()
            } else {
                reply_error_text(&reply)
            };
            set_error(model, error);
        }
        Err(err) => set_error(model, err),
    }
}

pub(super) async fn remove_network_member(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    network_id: String,
    peer_id: String,
) {
    let device = model
        .lock()
        .map(|model| DeviceDirectory::from_status(&model.server.status).label(&peer_id))
        .unwrap_or_else(|_| peer_id.clone());
    let notice = i18n::format(Key::NoticeMemberRemoved, &[("device", &device)]);
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.error = None;
    }
    let result = control(
        socket,
        &Command::NetworkRemoveMember {
            network_id,
            peer_id,
        },
    )
    .await;
    match result {
        Ok(reply) if reply.ok => {
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                model.notice = Some(notice);
            }
        }
        Ok(reply) => set_error(model, reply_error_text(&reply)),
        Err(err) => set_error(model, err),
    }
}

#[cfg(windows)]
fn elevated_settings_commands(patch: &SettingsPatch) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    if patch.allow_admin_windows == Some(true) {
        commands.push(vec!["admin-windows".to_owned(), "on".to_owned()]);
    }
    if patch.remote_unlock == Some(true) {
        commands.push(vec!["remote-unlock".to_owned(), "on".to_owned()]);
    }
    commands
}

#[cfg(any(windows, test))]
pub(super) fn strip_handled_elevated_fields(patch: &mut SettingsPatch) {
    if patch.allow_admin_windows == Some(true) {
        patch.allow_admin_windows = None;
    }
    if patch.remote_unlock == Some(true) {
        patch.remote_unlock = None;
    }
}

#[cfg(any(windows, test))]
pub(super) fn settings_patch_has_fields(patch: &SettingsPatch) -> bool {
    serde_json::to_value(patch)
        .ok()
        .and_then(|value| value.as_object().map(|object| !object.is_empty()))
        .unwrap_or(true)
}

pub(super) async fn update_settings(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    patch: SettingsPatch,
) {
    let original_patch = patch.clone();
    #[cfg(windows)]
    let mut patch = patch;
    #[cfg(windows)]
    {
        let commands = elevated_settings_commands(&patch);
        if !commands.is_empty() {
            let mut failure = None;
            for command in commands {
                let outcome = tokio::task::spawn_blocking(move || {
                    let args: Vec<&str> = command.iter().map(String::as_str).collect();
                    crate::platform::run_elevated_cli(&args)
                })
                .await;
                let error = match outcome {
                    Ok(Ok(())) => None,
                    Ok(Err(err)) => Some(err.message()),
                    Err(_) => Some(crate::platform::ActionError::PermissionFinishFailed.message()),
                };
                if let Some(err) = error {
                    failure = Some(err);
                    break;
                }
            }
            refresh(socket, model).await;
            if let Some(err) = failure {
                set_error(model, err);
                if let Ok(mut model) = model.lock() {
                    let status = model.server.status.clone();
                    let before = model.draft.receiver.clone();
                    model.draft.receiver = ReceiverSettings::from_status(&status);
                    if model.draft.receiver != before {
                        model.draft.touch_receiver();
                    }
                }
                return;
            }
            // The elevated helper already applied these opt-in fields. Strip
            // only the handled fields and continue with the ordinary fields in
            // the same user patch instead of returning early.
            strip_handled_elevated_fields(&mut patch);
            let has_remaining_fields = settings_patch_has_fields(&patch);
            if !has_remaining_fields {
                if let Ok(mut model) = model.lock() {
                    model.error = None;
                    let status = model.server.status.clone();
                    let before = model.draft.receiver.clone();
                    model
                        .draft
                        .receiver
                        .sync_after_patch(&status, &original_patch);
                    if model.draft.receiver != before {
                        model.draft.touch_receiver();
                    }
                    model.notice = Some(t(Key::SettingsSaved).to_owned());
                }
                return;
            }
        }
    }
    let result = control(
        socket,
        &Command::UpdateSettings {
            patch: patch.clone(),
        },
    )
    .await;
    let ok = matches!(&result, Ok(reply) if reply.ok);
    match result {
        Ok(reply) if reply.ok => apply_reply(model, reply),
        Ok(reply) => set_error(model, reply_error_text(&reply)),
        Err(err) => set_error(model, err),
    }
    refresh(socket, model).await;
    if ok {
        if let Ok(mut model) = model.lock() {
            let status = model.server.status.clone();
            let before = model.draft.receiver.clone();
            model
                .draft
                .receiver
                .sync_after_patch(&status, &original_patch);
            if model.draft.receiver != before {
                model.draft.touch_receiver();
            }
            model.notice = Some(t(Key::SettingsSaved).to_owned());
        }
    } else if let Ok(mut model) = model.lock() {
        // The view edits optimistically; restore authoritative daemon values
        // when the daemon rejects a patch (for example an unauthorised Windows
        // privileged opt-in).
        let status = model.server.status.clone();
        let before = model.draft.receiver.clone();
        model.draft.receiver = ReceiverSettings::from_status(&status);
        if model.draft.receiver != before {
            model.draft.touch_receiver();
        }
    }
}

/// Background repaint access to the UI thread.
///
/// The egui request-repaint callback is intentionally suppressed when a
/// context already has an immediate repaint cached, which happens while the
/// main window is hidden behind calibration overlays. Event-loop wakeups must
/// therefore also send an unconditional user event.
#[derive(Clone)]
pub(crate) struct RepaintHandle {
    ctx: egui::Context,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl RepaintHandle {
    pub(crate) fn new(ctx: egui::Context, notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            ctx,
            notify: Arc::new(notify),
        }
    }

    fn request(&self) {
        self.ctx.request_repaint();
        (self.notify)();
    }
}

/// Wake the window. `activate` is true only for an explicit reveal (tray
/// click, second launch, navigation); background refreshes merely repaint so
/// they never steal the user's focus.
pub(super) fn wake(repaint: &Arc<Mutex<Option<RepaintHandle>>>, activate: bool) {
    if let Ok(repaint) = repaint.lock()
        && let Some(repaint) = repaint.as_ref()
    {
        if activate {
            // A window minimized with the title-bar button keeps
            // `model.visible == true`, so this is the only restore.
            repaint
                .ctx
                .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            repaint
                .ctx
                .send_viewport_cmd(egui::ViewportCommand::Visible(true));
            repaint.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        repaint.request();
    }
}

/// Unmap the toplevel for a tray hide. Linux previously relied on `wake`
/// sending `Visible(false)`; that path is now explicit so a Hide does not
/// degrade to a taskbar minimize with an unpainted restored window.
pub(super) fn hide(repaint: &Arc<Mutex<Option<RepaintHandle>>>) {
    if let Ok(repaint) = repaint.lock()
        && let Some(repaint) = repaint.as_ref()
    {
        repaint
            .ctx
            .send_viewport_cmd(egui::ViewportCommand::Visible(false));
        repaint.request();
    }
}

/// Real taskbar minimize; hiding to the tray stays with `Action::Hide`.
pub(super) fn minimize(repaint: &Arc<Mutex<Option<RepaintHandle>>>) {
    if let Ok(repaint) = repaint.lock()
        && let Some(repaint) = repaint.as_ref()
    {
        repaint
            .ctx
            .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        repaint.request();
    }
}
