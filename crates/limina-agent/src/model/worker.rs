use super::*;

fn pairing_is_active(model: &Model) -> bool {
    model.busy || model.pairing.is_some() || model.pairing_expired || model.pairing_start_pending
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

pub async fn worker(
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
    mut actions: UnboundedReceiver<Action>,
    repaint: Arc<Mutex<Option<eframe::egui::Context>>>,
    mut tray: Option<crate::tray::TrayHandle>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(900));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pairing_token = 0u64;
    let mut discovery_token = 0u64;
    let mut pairing_start_cancel: Option<tokio::sync::oneshot::Sender<()>> = None;
    loop {
        tokio::select! {
            action = actions.recv() => {
                let Some(action) = action else { break; };
                if action_clears_notice(&action) {
                    if let Ok(mut model) = model.lock() {
                        begin_action(&mut model);
                    }
                }
                match action {
                    Action::Show => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if let Ok(mut model) = model.lock() {
                            if canceled_start {
                                model.busy = false;
                                model.pairing_start_pending = false;
                            }
                            model.visible = true;
                            set_view(&mut model, View::Status);
                            model.error = None;
                            reset_discovery(&mut model);
                        }
                        wake(&repaint, true);
                        refresh(&socket, &model).await;
                    }
                    Action::RequestQuit => {
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.close_request = true;
                            model.error = None;
                        }
                        wake(&repaint, true);
                    }
                    Action::Minimize => {
                        // Windows minimizes to the taskbar; hiding to the tray
                        // is the close button's job. Other platforms keep the
                        // existing hide/minimize transition.
                        #[cfg(windows)]
                        minimize(&repaint);
                        #[cfg(not(windows))]
                        set_visible(&model, false);
                    }
                    Action::Hide => {
                        if !model.lock().map(|model| model.tray_available).unwrap_or(false) {
                            if let Ok(mut model) = model.lock() {
                                model.visible = true;
                                model.close_request = true;
                            }
                        } else {
                            set_visible(&model, false);
                            hide(&repaint);
                        }
                    }
                    Action::Refresh => refresh(&socket, &model).await,
                    Action::Away => {
                        let result = control(&socket, &Command::Away).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::ResumeNetwork => {
                        let result = control(&socket, &Command::ResumeNetwork).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Reconnect => {
                        let result = control(&socket, &Command::Reconnect).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Operate(target) => {
                        let result = control(&socket, &Command::Operate { target }).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::ReleaseTarget => {
                        let result = control(&socket, &Command::ReleaseTarget).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Suspend => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = false;
                        }
                        let result = control(&socket, &Command::Capture { enabled: false }).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::AutoResume => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = true;
                        }
                        attempt_resume(&socket, &model).await;
                        refresh(&socket, &model).await;
                    }
                    Action::Resume => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = false;
                        }
                        attempt_resume(&socket, &model).await;
                        refresh(&socket, &model).await;
                    }
                    Action::Initialize => {
                        if let Ok(mut model) = model.lock() {
                            model.busy = true;
                            model.error = None;
                        }
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = match crate::platform::setup::run().await {
                                Ok(message) => Ok(message),
                                Err(error) => Err(setup_error_text(error)),
                            };
                            let _ = actions_tx.send(Action::Initialized(result));
                        });
                    }
                    Action::Initialized(result) => {
                        cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        if let Ok(mut model) = model.lock() {
                            discovery_token = discovery_token.wrapping_add(1);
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
                        refresh(&socket, &model).await;
                    }
                    Action::Pair => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if canceled_start {
                            if let Ok(mut model) = model.lock() {
                                model.busy = false;
                                model.pairing_start_pending = false;
                            }
                        }
                        show_pair(&model);
                        wake(&repaint, true);
                        refresh(&socket, &model).await;
                    }
                    Action::PairingBack => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        let pairing_active = model
                            .lock()
                            .map(|model| pairing_is_active(&model))
                            .unwrap_or(false);
                        if pairing_active {
                            pairing_token = pairing_token.wrapping_add(1);
                            cancel(&socket, &model).await;
                        }
                        if let Ok(mut model) = model.lock() {
                            if canceled_start {
                                model.busy = false;
                            }
                            let return_view = model.pairing_return;
                            set_view(&mut model, return_view);
                            model.visible = true;
                            model.error = None;
                            model.pairing_expired = false;
                            model.pairing_start_pending = false;
                            reset_discovery(&mut model);
                        }
                        wake(&repaint, true);
                        refresh(&socket, &model).await;
                    }
                    Action::LanguageChanged => {
                        if let Some(tray) = tray.as_ref() {
                            tray.update().await;
                        }
                    }
                    Action::StartPairing => {
                        cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        pairing_token = pairing_token.wrapping_add(1);
                        let token = pairing_token;
                        begin_pairing_start(&model);
                        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                        pairing_start_cancel = Some(cancel_tx);
                        let socket = socket.clone();
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            if let Some(result) = pair_start(&socket, cancel_rx).await {
                                let _ = actions_tx.send(Action::PairStartResult {
                                    token,
                                    result: Box::new(result),
                                });
                            }
                        });
                    }
                    Action::PairStartResult { token, result } => {
                        if token == pairing_token {
                            pairing_start_cancel = None;
                            apply_pair_start_result(&model, *result);
                        }
                    }
                    Action::ShowSettings => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if let Ok(mut model) = model.lock() {
                            if canceled_start {
                                model.busy = false;
                                model.pairing_start_pending = false;
                            }
                            model.visible = true;
                            set_view(&mut model, View::Settings);
                            model.error = None;
                            reset_discovery(&mut model);
                            model.shortcut_capture = None;
                            model.emergency_capture = None;
                        }
                        wake(&repaint, true);
                        refresh(&socket, &model).await;
                        if let Ok(mut model) = model.lock() {
                            if !model.status.role.is_empty() {
                                model.receiver = ReceiverSettings::from_status(&model.status);
                            }
                        }
                    }
                    Action::SetDeviceName(name) => {
                        set_device_name(&socket, &model, name).await;
                    }
                    Action::UpdateSettings(patch) => {
                        update_settings(&socket, &model, patch).await;
                    }
                    Action::ShowLayout => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if let Ok(mut model) = model.lock() {
                            if canceled_start {
                                model.busy = false;
                                model.pairing_start_pending = false;
                            }
                            model.visible = true;
                            set_view(&mut model, View::Layout);
                            model.error = None;
                            reset_discovery(&mut model);
                        }
                        wake(&repaint, true);
                        refresh(&socket, &model).await;
                    }
                    Action::SetTopology(topology) => {
                        let result = control(&socket, &Command::SetTopology { topology }).await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(t(Key::NoticeTopologyUpdated).to_owned());
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::NetworkCreate => {
                        let result = control(
                            &socket,
                            &Command::NetworkCreate { name: None },
                        )
                        .await;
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
                    Action::NetworkActivate(id) => {
                        let notice =
                            i18n::format(Key::NoticeNetworkActivated, &[("network", &id)]);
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
                    Action::NetworkLeave(network) => {
                        let notice = i18n::format(Key::NoticeNetworkLeft, &[("network", &network)]);
                        let result =
                            control(&socket, &Command::NetworkLeave { network }).await;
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
                    Action::NetworkClose(network) => {
                        let notice =
                            i18n::format(Key::NoticeNetworkClosed, &[("network", &network)]);
                        let result =
                            control(&socket, &Command::NetworkClose { network }).await;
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
                    Action::Discover => {
                        discovery_token = discovery_token.wrapping_add(1);
                        let token = discovery_token;
                        show_pair(&model);
                        wake(&repaint, true);
                        if let Ok(mut model) = model.lock() {
                            reset_discovery(&mut model);
                            model.discovery_busy = true;
                            model.error = None;
                        }
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = limina_discovery::discover(
                                Duration::from_secs(2),
                                None,
                            )
                            .await
                            .map_err(|err| {
                                i18n::format(
                                    Key::ErrorDiscoveryFailed,
                                    &[("error", &err.to_string())],
                                )
                            });
                            let _ = actions_tx.send(Action::Discovered { token, result });
                        });
                    }
                    Action::Discovered { token, result } => {
                        if token == discovery_token
                            && let Ok(mut model) = model.lock()
                            && model.view == View::Pairing
                        {
                            model.discovery_busy = false;
                            match result {
                                Ok(peers) => {
                                    let local = model.status.local_peer_id.clone();
                                    model.discovered = peers
                                        .into_iter()
                                        .filter(|peer| {
                                            local.is_empty()
                                                || hex(&peer.announcement.peer_id.0) != local
                                        })
                                        .collect();
                                    model.discovery_completed = true;
                                }
                                Err(err) => {
                                    model.discovery_completed = false;
                                    model.error = Some(err);
                                }
                            }
                        }
                    }
                    Action::Cancel => {
                        let canceled_start =
                            cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if model
                            .lock()
                            .map(|model| pairing_is_active(&model))
                            .unwrap_or(false)
                        {
                            pairing_token = pairing_token.wrapping_add(1);
                            cancel(&socket, &model).await;
                        } else if let Ok(mut model) = model.lock() {
                            if canceled_start {
                                model.busy = false;
                                model.pairing_start_pending = false;
                            }
                            reset_discovery(&mut model);
                        }
                    }
                    Action::Submit { address, code } => {
                        cancel_pair_start(&mut pairing_token, &mut pairing_start_cancel);
                        discovery_token = discovery_token.wrapping_add(1);
                        if let Ok(mut model) = model.lock() {
                            model.busy = true;
                            model.pairing_start_pending = false;
                            model.error = None;
                            reset_discovery(&mut model);
                        }
                        pairing_token = pairing_token.wrapping_add(1);
                        let token = pairing_token;
                        let socket = socket.clone();
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = control(
                                &socket,
                                &Command::PairConnect {
                                    connect: address,
                                    code,
                                    name: None,
                                },
                            )
                            .await;
                            let _ = actions_tx.send(Action::PairConnectResult {
                                token,
                                result: Box::new(result),
                            });
                        });
                    }
                    Action::PairConnectResult { token, result } => {
                        if token == pairing_token {
                            match *result {
                                Ok(reply) => {
                                    if reply.code == Some(ReplyCode::PairingCancelled) {
                                        if let Ok(mut model) = model.lock() {
                                            model.busy = false;
                                            model.notice =
                                                Some(t(Key::NoticePairingCancelled).to_owned());
                                        }
                                    } else {
                                        let ok = reply.ok;
                                        apply_reply(&model, reply);
                                        if ok {
                                            if let Ok(mut model) = model.lock() {
                                                let return_view = model.pairing_return;
                                                set_view(&mut model, return_view);
                                                model.code.clear();
                                                model.pairing_expired = false;
                                                model.notice =
                                                    Some(t(Key::NoticePairingJoined).to_owned());
                                                reset_discovery(&mut model);
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    if let Ok(mut model) = model.lock() {
                                        model.busy = false;
                                        model.error = Some(err);
                                    }
                                }
                            }
                        }
                    }
                    Action::Quit => {
                        // A tray Quit stops capture and tears down the daemon
                        // and helper, so no privileged process is left behind.
                        let _ = control(&socket, &Command::Shutdown).await;
                        let _ = crate::platform::service::stop_bridge();
                        // Drop the tray before process::exit skips destructors;
                        // the handle's drop removes the icon and joins its
                        // thread with a bounded wait.
                        drop(tray.take());
                        std::process::exit(0);
                    }
                }
                if let Some(tray) = tray.as_ref() {
                    tray.update().await;
                }
                // Background work only repaints; explicit reveal actions
                // already sent their focus request above.
                wake(&repaint, false);
            }
            _ = tick.tick() => {
                refresh(&socket, &model).await;
                let retry_resume = model
                    .lock()
                    .map(|model| {
                        model.auto_resume_pending
                            && !model.status.enabled
                            && model.link_error.is_none()
                            && !model.status.role.is_empty()
                    })
                    .unwrap_or(false);
                if retry_resume {
                    attempt_resume(&socket, &model).await;
                    refresh(&socket, &model).await;
                }
                if let Some(tray) = tray.as_ref() {
                    tray.update().await;
                }
                if let Ok(ctx) = repaint.lock() {
                    if let Some(ctx) = ctx.as_ref() {
                        ctx.request_repaint_after(Duration::from_millis(900));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::PairingInfo;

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
                7381,
            ),
            address: "192.0.2.30:7381".parse().expect("address"),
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

    #[test]
    fn pairing_is_active_covers_displayed_pairing_after_start_reply() {
        let mut model = Model::default();
        assert!(!pairing_is_active(&model));
        model.pairing = Some(PairingInfo {
            code: "12345678".to_owned(),
            address: "127.0.0.1:7382".to_owned(),
            network_id: None,
            network_name: None,
            expires_at_unix_ms: None,
            source: None,
            single_use: true,
        });
        assert!(pairing_is_active(&model));
        model.pairing = None;
        model.busy = true;
        assert!(pairing_is_active(&model));
    }
}
