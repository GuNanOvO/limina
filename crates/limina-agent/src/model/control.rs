use super::*;

pub(super) fn command_timeout(command: &Command) -> Duration {
    match command {
        Command::Status | Command::Shutdown => Duration::from_secs(2),
        _ => Duration::from_secs(40),
    }
}

pub(super) async fn control(socket: &Path, command: &Command) -> Result<Reply, String> {
    tokio::time::timeout(command_timeout(command), control_inner(socket, command))
        .await
        .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())?
}

pub(super) async fn control_inner(socket: &Path, command: &Command) -> Result<Reply, String> {
    let mut client = crate::platform::control::connect(socket)
        .await
        .map_err(|err| {
            i18n::format(
                Key::ErrorDaemonUnavailable,
                &[("error", &format!("{}: {err}", socket.display()))],
            )
        })?;
    let line = serde_json::to_string(command).map_err(|err| err.to_string())?;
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

pub(super) fn reply_error_text(reply: &Reply) -> String {
    match reply.code {
        Some(code) => i18n::error_text(code, &reply.params),
        None => reply.message.clone(),
    }
}

pub(super) fn setup_error_text(error: SetupError) -> String {
    match error {
        SetupError::SudoFailed(error) => i18n::format(Key::SetupSudoFailed, &[("error", &error)]),
        SetupError::PkexecFailed(error) => {
            i18n::format(Key::SetupPkexecFailed, &[("error", &error)])
        }
        SetupError::HelperMissing => t(Key::SetupHelperMissing).to_owned(),
        SetupError::Unsupported => t(Key::SetupFailed).to_owned(),
        SetupError::Multiple(errors) => errors
            .into_iter()
            .map(setup_error_text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn apply_reply(model: &Arc<Mutex<Model>>, reply: Reply) {
    let error_text = (!reply.ok).then(|| reply_error_text(&reply));
    if let Ok(mut model) = model.lock() {
        if let Some(status) = reply.status {
            model.status = status;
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

pub(super) fn set_visible(model: &Arc<Mutex<Model>>, visible: bool) {
    if let Ok(mut model) = model.lock() {
        model.visible = visible;
    }
}

pub(super) async fn refresh(socket: &Path, model: &Arc<Mutex<Model>>) {
    match control(socket, &Command::Status).await {
        Ok(reply) => {
            if let Ok(mut model) = model.lock() {
                if let Some(status) = reply.status {
                    let was_offline = model.status.role.is_empty();
                    if model.view != View::Settings || was_offline {
                        model.receiver = ReceiverSettings::from_status(&status);
                    }
                    model.status = status;
                }
                model.link_error = None;
                let pairing = model.status.pairing.clone();
                if let Some(error) = model.status.pairing_error.clone() {
                    if pairing_error_is_expired(&error) {
                        // The daemon clears its pairing info and starts a
                        // cooldown when a code expires. Keep the explicit
                        // expired state so the regenerate action remains
                        // available instead of replacing it with a raw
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
                } else if let Some(result) = model.status.pairing_result.clone() {
                    if model.last_pairing_result.as_deref() != Some(result.as_str()) {
                        if model.view == View::Pairing {
                            let return_view = model.pairing_return;
                            set_view(&mut model, return_view);
                            reset_discovery(&mut model);
                        }
                        model.notice = Some(
                            match (
                                model.status.pairing_peer_name.as_deref(),
                                model.status.pairing_peer_fingerprint.as_deref(),
                                model.status.local_name.as_deref(),
                            ) {
                                (Some(peer), Some(fingerprint), Some(local)) => i18n::format(
                                    Key::NoticePairingCompletedDetail,
                                    &[
                                        ("peer", i18n::display_device_name(peer)),
                                        ("fingerprint", fingerprint),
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
                } else if model.status.pairing_active {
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
            }
        }
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                model.link_error = Some(err);
                model.busy = false;
                model.pairing = None;
                model.status.connected = false;
            }
        }
    }
}

/// Reveal the pairing window without waiting for a status round-trip; the
/// caller refreshes afterwards.
pub(super) fn show_pair(model: &Arc<Mutex<Model>>) {
    if let Ok(mut model) = model.lock() {
        model.visible = true;
        if model.view != View::Pairing {
            model.pairing_return = model.view;
        }
        set_view(&mut model, View::Pairing);
        model.error = None;
        reset_discovery(&mut model);
    }
}

pub(super) fn begin_pairing_start(model: &Arc<Mutex<Model>>) {
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.pairing_start_pending = true;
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
            next = control(socket, &Command::PairStart { listen: None }) => next,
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
                    model.status.local_name = Some(name);
                }
                model.device_name_draft = None;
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

pub(super) async fn update_settings(
    socket: &Path,
    model: &Arc<Mutex<Model>>,
    patch: SettingsPatch,
) {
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
            let status = model.status.clone();
            model.receiver.sync_after_patch(&status, &patch);
            model.notice = Some(t(Key::SettingsSaved).to_owned());
        }
    }
}

/// Wake the window. `activate` is true only for an explicit reveal (tray
/// click, second launch, navigation); background refreshes merely repaint so
/// they never steal the user's focus.
pub(super) fn wake(repaint: &Arc<Mutex<Option<eframe::egui::Context>>>, activate: bool) {
    if let Ok(ctx) = repaint.lock() {
        if let Some(ctx) = ctx.as_ref() {
            if activate {
                // A Windows window minimized with the title-bar button keeps
                // `model.visible == true`, so this is the only unminimize.
                #[cfg(windows)]
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
            }
            ctx.request_repaint();
        }
    }
}

/// Unmap the toplevel for a tray hide. Linux previously relied on `wake`
/// sending `Visible(false)`; that path is now explicit so a Hide does not
/// degrade to a taskbar minimize with an unpainted restored window.
pub(super) fn hide(repaint: &Arc<Mutex<Option<eframe::egui::Context>>>) {
    if let Ok(ctx) = repaint.lock() {
        if let Some(ctx) = ctx.as_ref() {
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(false));
            ctx.request_repaint();
        }
    }
}

/// Real minimize on Windows; hiding to the tray stays with `Action::Hide`.
#[cfg(windows)]
pub(super) fn minimize(repaint: &Arc<Mutex<Option<eframe::egui::Context>>>) {
    if let Ok(ctx) = repaint.lock() {
        if let Some(ctx) = ctx.as_ref() {
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(true));
            ctx.request_repaint();
        }
    }
}

pub(super) async fn attempt_resume(socket: &Path, model: &Arc<Mutex<Model>>) {
    let result = control(socket, &Command::Capture { enabled: true }).await;
    if let Ok(mut model) = model.lock() {
        match result {
            Ok(reply) if reply.ok => {
                model.error = None;
                model.auto_resume_pending = false;
            }
            Ok(reply) => model.error = Some(reply_error_text(&reply)),
            Err(err) => model.error = Some(err),
        }
    }
}
