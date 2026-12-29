use std::sync::{Arc, Mutex};

use ksni::Tray;
use ksni::TrayMethods;
use ksni::menu::{MenuItem, StandardItem, SubMenu};
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, Model, TrayAction, can_toggle_game_mode as game_mode_toggle_available,
    clipboard_transfer_label, service_online, tray_attention, tray_can_toggle_presence,
    tray_icon_state, tray_inactive_networks, tray_presence_away, tray_status_text,
    tray_tooltip_text,
};
use crate::tray::icons;

fn clipboard_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub struct AgentTray {
    pub model: Arc<Mutex<Model>>,
    pub actions: UnboundedSender<Action>,
}

impl Tray for AgentTray {
    fn id(&self) -> String {
        "limina".to_owned()
    }

    fn title(&self) -> String {
        self.model
            .lock()
            .map(|model| tray_tooltip_text(&model))
            .unwrap_or_else(|_| "Limina".to_owned())
    }

    fn icon_name(&self) -> String {
        self.model
            .lock()
            .map(|model| {
                if tray_attention(&model) {
                    String::new()
                } else {
                    tray_icon_state(&model).icon_name().to_owned()
                }
            })
            .unwrap_or_else(|_| crate::model::TrayIconState::Offline.icon_name().to_owned())
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let (state, attention) = self
            .model
            .lock()
            .map(|model| (tray_icon_state(&model), tray_attention(&model)))
            .unwrap_or((crate::model::TrayIconState::Offline, false));
        vec![icons::ksni_pixmap(state, attention)]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(Action::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let (
            summary,
            capture_enabled,
            online,
            presence_away,
            can_toggle_presence,
            networks,
            pending_offer,
            transfer,
            game_mode_active,
            can_toggle_game_mode,
        ) = self
            .model
            .lock()
            .map(|model| {
                (
                    tray_status_text(&model),
                    model.server.status.capture == "on",
                    service_online(&model),
                    tray_presence_away(&model),
                    tray_can_toggle_presence(&model),
                    tray_inactive_networks(&model),
                    model.server.status.clipboard_pending_offer.clone(),
                    model
                        .server
                        .status
                        .clipboard_transfer
                        .clone()
                        .filter(|transfer| transfer.error.is_none() && !transfer.completed),
                    model.server.status.game_mode_active,
                    game_mode_toggle_available(&model),
                )
            })
            .unwrap_or_else(|_| {
                (
                    t(Key::TrayUnavailable).to_owned(),
                    false,
                    false,
                    false,
                    false,
                    Vec::new(),
                    None,
                    None,
                    false,
                    false,
                )
            });
        let mut items = Vec::with_capacity(16);
        items.push(
            StandardItem {
                label: summary,
                enabled: false,
                ..Default::default()
            }
            .into(),
        );
        if let Some(offer) = pending_offer {
            let size = clipboard_size(offer.total_bytes);
            let entries = offer.entries.to_string();
            items.push(
                StandardItem {
                    label: crate::i18n::format(
                        Key::TrayClipboardOffer,
                        &[
                            ("peer", &offer.peer_name),
                            ("size", &size),
                            ("entries", &entries),
                        ],
                    ),
                    enabled: true,
                    icon_name: "document-save".to_owned(),
                    activate: Box::new({
                        let sender = self.actions.clone();
                        let offer_id = offer.offer_id;
                        move |_| {
                            let _ = sender.send(Action::ClipboardAcceptOffer(offer_id));
                        }
                    }),
                    ..Default::default()
                }
                .into(),
            );
            items.push(
                StandardItem {
                    label: t(Key::TrayClipboardDecline).to_owned(),
                    enabled: true,
                    icon_name: "window-close".to_owned(),
                    activate: Box::new({
                        let sender = self.actions.clone();
                        let offer_id = offer.offer_id;
                        move |_| {
                            let _ = sender.send(Action::ClipboardDeclineOffer(offer_id));
                        }
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        if let Some(transfer) = transfer {
            items.push(
                StandardItem {
                    label: clipboard_transfer_label(&transfer),
                    enabled: false,
                    icon_name: "document-save".to_owned(),
                    ..Default::default()
                }
                .into(),
            );
            if transfer.cancellable {
                items.push(
                    StandardItem {
                        label: t(Key::TrayClipboardCancel).to_owned(),
                        enabled: true,
                        icon_name: "process-stop".to_owned(),
                        activate: Box::new({
                            let sender = self.actions.clone();
                            let transfer_id = transfer.transfer_id;
                            move |_| {
                                let _ = sender.send(Action::ClipboardCancelTransfer(transfer_id));
                            }
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }
        items.push(MenuItem::Separator);
        for action in [
            TrayAction::Show,
            TrayAction::ToggleCapture,
            TrayAction::TakeFocus,
        ] {
            let sender = self.actions.clone();
            let target = action.action(capture_enabled);
            items.push(
                StandardItem {
                    label: action.label(capture_enabled).to_owned(),
                    enabled: action.enabled(online),
                    icon_name: action.icon_name(capture_enabled).to_owned(),
                    activate: Box::new(move |_| {
                        let _ = sender.send(target.clone());
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        let game_mode_sender = self.actions.clone();
        items.push(
            StandardItem {
                label: t(if game_mode_active {
                    Key::TrayGameModeDisable
                } else {
                    Key::TrayGameModeEnable
                })
                .to_owned(),
                enabled: online && can_toggle_game_mode,
                icon_name: if game_mode_active {
                    "media-playback-pause".to_owned()
                } else {
                    "media-playback-start".to_owned()
                },
                activate: Box::new(move |_| {
                    let _ = game_mode_sender.send(Action::SetGameMode(!game_mode_active));
                }),
                ..Default::default()
            }
            .into(),
        );
        let presence_action = if presence_away {
            Action::ResumeNetwork
        } else {
            Action::Away
        };
        let presence_sender = self.actions.clone();
        items.push(
            StandardItem {
                label: t(if presence_away {
                    Key::TrayResumeNetwork
                } else {
                    Key::TrayPauseNetwork
                })
                .to_owned(),
                enabled: can_toggle_presence,
                icon_name: if presence_away {
                    "media-playback-start".to_owned()
                } else {
                    "media-playback-pause".to_owned()
                },
                activate: Box::new(move |_| {
                    let _ = presence_sender.send(presence_action.clone());
                }),
                ..Default::default()
            }
            .into(),
        );
        let mut switch = SubMenu {
            label: t(Key::TraySwitchNetwork).to_owned(),
            enabled: online && !networks.is_empty(),
            icon_name: "network-wired".to_owned(),
            ..Default::default()
        };
        if networks.is_empty() {
            switch.submenu.push(
                StandardItem {
                    label: t(Key::TrayNoOtherNetworks).to_owned(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        } else {
            for network in networks {
                let sender = self.actions.clone();
                let id = network.id;
                switch.submenu.push(
                    StandardItem {
                        label: network.name,
                        enabled: online,
                        icon_name: "network-wired".to_owned(),
                        activate: Box::new(move |_| {
                            let _ = sender.send(Action::NetworkActivate(id.clone()));
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }
        items.push(switch.into());
        for action in [
            TrayAction::AddDevice,
            TrayAction::Discover,
            TrayAction::Reconnect,
            TrayAction::Layout,
        ] {
            let sender = self.actions.clone();
            let target = action.action(capture_enabled);
            items.push(
                StandardItem {
                    label: action.label(capture_enabled).to_owned(),
                    enabled: action.enabled(online),
                    icon_name: action.icon_name(capture_enabled).to_owned(),
                    activate: Box::new(move |_| {
                        let _ = sender.send(target.clone());
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        let quit = self.actions.clone();
        items.push(
            StandardItem {
                label: TrayAction::Quit.label(capture_enabled).to_owned(),
                enabled: true,
                icon_name: TrayAction::Quit.icon_name(capture_enabled).to_owned(),
                activate: Box::new(move |_| {
                    let _ = quit.send(TrayAction::Quit.action(capture_enabled));
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// Platform-neutral handle used by the model worker to refresh the menu.
pub(crate) struct TrayHandle(ksni::Handle<AgentTray>);

impl TrayHandle {
    pub(crate) async fn update(&self) {
        let _ = self.0.update(|_| {}).await;
    }
}

pub(crate) async fn spawn(
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
) -> Option<TrayHandle> {
    let tray = AgentTray { model, actions };
    tray.spawn().await.ok().map(TrayHandle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

    fn tray(model: Model) -> (AgentTray, tokio::sync::mpsc::UnboundedReceiver<Action>) {
        let (actions, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            AgentTray {
                model: Arc::new(Mutex::new(model)),
                actions,
            },
            receiver,
        )
    }

    fn item_enabled(items: &[MenuItem<AgentTray>], label: &str) -> Option<bool> {
        items.iter().find_map(|item| match item {
            MenuItem::Standard(standard) if standard.label == label => Some(standard.enabled),
            _ => None,
        })
    }

    fn activate(tray: &mut AgentTray, items: &mut [MenuItem<AgentTray>], label: &str) {
        let item = items
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(standard) if standard.label == label => Some(standard),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tray item {label}"));
        assert!(item.enabled, "tray item {label} is disabled");
        (item.activate)(tray);
    }

    fn online_model(capture: &str) -> Model {
        Model {
            server: ServerState {
                status: limina_ipc::Status {
                    local_peer_id: "01".repeat(16),
                    capture: capture.to_owned(),
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn menu_exposes_pending_offer_and_transfer_cancel() {
        let mut model = online_model("on");
        model.server.status.clipboard_pending_offer = Some(limina_ipc::ClipboardPendingOfferView {
            offer_id: [7; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            peer_name: "Studio".to_owned(),
            entries: 1,
            total_bytes: 443 * 1024 * 1024,
            skipped_symlinks: 0,
            names: vec!["archive.tar".to_owned()],
        });
        model.server.status.clipboard_transfer = Some(limina_ipc::ClipboardTransferView {
            transfer_id: [8; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            offer_id: [7; 16],
            receiving: true,
            percent: 42,
            cancellable: true,
            error: None,
            completed: false,
            bytes_per_second: None,
            names: vec!["archive.tar".to_owned()],
        });
        let (mut tray, mut receiver) = tray(model);
        let mut items = Tray::menu(&tray);
        let size = "443.0 MB";
        let offer_label = crate::i18n::format(
            Key::TrayClipboardOffer,
            &[("peer", "Studio"), ("size", size), ("entries", "1")],
        );
        activate(&mut tray, &mut items, &offer_label);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Action::ClipboardAcceptOffer(id)) if id == [7u8; 16]
        ));
        activate(&mut tray, &mut items, t(Key::TrayClipboardDecline));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Action::ClipboardDeclineOffer(id)) if id == [7u8; 16]
        ));
        activate(&mut tray, &mut items, t(Key::TrayClipboardCancel));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Action::ClipboardCancelTransfer(id)) if id == [8u8; 16]
        ));
    }

    #[test]
    fn menu_maps_actions_and_quit_requests_confirmation() {
        let (mut tray, mut receiver) = tray(online_model("off"));
        let mut items = Tray::menu(&tray);

        activate(&mut tray, &mut items, TrayAction::Show.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::Show)));

        activate(&mut tray, &mut items, TrayAction::Discover.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::Discover)));

        activate(&mut tray, &mut items, TrayAction::Layout.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::ShowLayout)));

        activate(&mut tray, &mut items, TrayAction::AddDevice.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::Pair)));

        activate(&mut tray, &mut items, TrayAction::Reconnect.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::Reconnect)));

        activate(
            &mut tray,
            &mut items,
            TrayAction::ToggleCapture.label(false),
        );
        assert!(matches!(receiver.try_recv(), Ok(Action::Resume)));

        activate(&mut tray, &mut items, TrayAction::TakeFocus.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::TakeFocus)));

        activate(&mut tray, &mut items, TrayAction::Quit.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::RequestExit)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn menu_uses_pause_action_when_capture_is_on() {
        let (mut tray, mut receiver) = tray(online_model("on"));
        let mut items = Tray::menu(&tray);
        activate(&mut tray, &mut items, TrayAction::ToggleCapture.label(true));
        assert!(matches!(receiver.try_recv(), Ok(Action::Suspend)));
    }

    #[test]
    fn offline_menu_disables_service_dependent_actions() {
        let (tray, _receiver) = tray(Model::default());
        let items = Tray::menu(&tray);
        for action in [
            TrayAction::Show,
            TrayAction::Discover,
            TrayAction::Layout,
            TrayAction::Quit,
        ] {
            assert_eq!(
                item_enabled(&items, action.label(false)),
                Some(true),
                "{action:?} should stay enabled offline"
            );
        }
        for action in [
            TrayAction::ToggleCapture,
            TrayAction::TakeFocus,
            TrayAction::AddDevice,
            TrayAction::Reconnect,
        ] {
            assert_eq!(
                item_enabled(&items, action.label(false)),
                Some(false),
                "{action:?} should be disabled offline"
            );
        }
    }

    #[test]
    fn menu_summary_matches_localized_status() {
        let model = online_model("on");
        let expected = tray_status_text(&model);
        let (tray, _receiver) = tray(model);
        let items = Tray::menu(&tray);
        let summary = items.iter().find_map(|item| match item {
            MenuItem::Standard(standard) if !standard.enabled => Some(standard.label.as_str()),
            _ => None,
        });
        assert_eq!(summary, Some(expected.as_str()));
    }

    #[test]
    fn tray_icon_name_and_pixmap_follow_work_state() {
        let model = online_model("on");
        let (tray, _receiver) = tray(model);
        assert_eq!(Tray::icon_name(&tray), "limina");
        let sharing = Tray::icon_pixmap(&tray);
        assert_eq!(sharing.len(), 1);
        assert_eq!((sharing[0].width, sharing[0].height), (32, 32));
        assert_eq!(sharing[0].data.len(), 32 * 32 * 4);

        {
            let mut model = tray.model.lock().expect("model");
            model.server.status.presence = "active".to_owned();
            model.server.status.capture = "off".to_owned();
        }
        assert_eq!(Tray::icon_name(&tray), "");
        let paused = Tray::icon_pixmap(&tray);
        assert_eq!(paused[0].data.len(), 32 * 32 * 4);
        assert!(paused[0].data.iter().any(|byte| *byte != 0));
        assert_ne!(sharing[0].data, paused[0].data);

        {
            let mut model = tray.model.lock().expect("model");
            model.server.status.session = "blocked".to_owned();
        }
        assert_eq!(Tray::icon_name(&tray), "");
        let offline = Tray::icon_pixmap(&tray);
        assert_eq!(offline[0].data.len(), 32 * 32 * 4);
        assert!(offline[0].data.iter().any(|byte| *byte != 0));
        assert_ne!(sharing[0].data, offline[0].data);
    }

    #[test]
    fn pending_offer_badges_icon_and_tooltip() {
        let mut model = online_model("on");
        model.server.status.clipboard_pending_offer = Some(limina_ipc::ClipboardPendingOfferView {
            offer_id: [7; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            peer_name: "peer-a".to_owned(),
            entries: 1,
            total_bytes: 443 * 1024 * 1024,
            skipped_symlinks: 0,
            names: vec!["archive.tar".to_owned()],
        });
        let (tray, _receiver) = tray(model);
        assert_eq!(Tray::icon_name(&tray), "");
        assert!(Tray::title(&tray).contains("peer-a"));
        let badged = Tray::icon_pixmap(&tray);
        let base = icons::ksni_pixmap(crate::model::TrayIconState::Sharing, false);
        assert_ne!(badged[0].data, base.data);
    }

    #[test]
    fn menu_presence_toggle_and_network_switch_send_expected_actions() {
        let mut model = online_model("on");
        model.server.status.presence = "active".to_owned();
        model.server.status.networks = vec![
            limina_ipc::NetworkView {
                id: "n1".to_owned(),
                name: "Current".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
            limina_ipc::NetworkView {
                id: "n2".to_owned(),
                name: "Studio".to_owned(),
                active: false,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
        ];
        let (mut tray, mut receiver) = tray(model);
        let mut items = Tray::menu(&tray);
        activate(&mut tray, &mut items, t(Key::TrayPauseNetwork));
        assert!(matches!(receiver.try_recv(), Ok(Action::Away)));

        {
            let mut model = tray.model.lock().expect("model");
            model.server.status.presence = "away".to_owned();
        }
        let mut items = Tray::menu(&tray);
        activate(&mut tray, &mut items, t(Key::TrayResumeNetwork));
        assert!(matches!(receiver.try_recv(), Ok(Action::ResumeNetwork)));

        let mut items = Tray::menu(&tray);
        let switch = items
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::SubMenu(submenu) if submenu.label == t(Key::TraySwitchNetwork) => {
                    Some(submenu)
                }
                _ => None,
            })
            .expect("switch network submenu");
        let network = switch
            .submenu
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(standard) if standard.label == "Studio" => Some(standard),
                _ => None,
            })
            .expect("inactive network item");
        assert!(network.enabled);
        (network.activate)(&mut tray);
        match receiver.try_recv() {
            Ok(Action::NetworkActivate(id)) => assert_eq!(id, "n2"),
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
