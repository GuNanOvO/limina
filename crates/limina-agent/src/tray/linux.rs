use std::sync::{Arc, Mutex};

use ksni::Tray;
use ksni::TrayMethods;
use ksni::menu::{MenuItem, StandardItem, SubMenu};
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, Model, TrayAction, service_online, tray_can_toggle_presence, tray_icon_state,
    tray_inactive_networks, tray_presence_away, tray_status_text,
};
use crate::tray::icons;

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
            .map(|model| tray_status_text(&model))
            .unwrap_or_else(|_| "Limina".to_owned())
    }

    fn icon_name(&self) -> String {
        self.model
            .lock()
            .map(|model| tray_icon_state(&model).icon_name().to_owned())
            .unwrap_or_else(|_| crate::model::TrayIconState::Offline.icon_name().to_owned())
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let state = self
            .model
            .lock()
            .map(|model| tray_icon_state(&model))
            .unwrap_or(crate::model::TrayIconState::Offline);
        vec![icons::ksni_pixmap(state)]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(Action::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let (
            summary,
            capture_enabled,
            online,
            control_backend,
            presence_away,
            can_toggle_presence,
            networks,
        ) = self
            .model
            .lock()
            .map(|model| {
                (
                    tray_status_text(&model),
                    model.server.status.capture == "on",
                    service_online(&model),
                    model.control_backend,
                    tray_presence_away(&model),
                    tray_can_toggle_presence(&model),
                    tray_inactive_networks(&model),
                )
            })
            .unwrap_or_else(|_| {
                (
                    t(Key::TrayUnavailable).to_owned(),
                    false,
                    false,
                    None,
                    false,
                    false,
                    Vec::new(),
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
        items.push(MenuItem::Separator);
        for action in [TrayAction::Show, TrayAction::ToggleCapture] {
            let sender = self.actions.clone();
            let target = action.action(capture_enabled);
            items.push(
                StandardItem {
                    label: action
                        .label_for(capture_enabled, control_backend)
                        .to_owned(),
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
                    label: action
                        .label_for(capture_enabled, control_backend)
                        .to_owned(),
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
                label: TrayAction::Quit
                    .label_for(capture_enabled, control_backend)
                    .to_owned(),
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

        activate(&mut tray, &mut items, TrayAction::Quit.label(false));
        assert!(matches!(receiver.try_recv(), Ok(Action::RequestQuit)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn service_backed_menu_labels_quit_as_exiting_the_tray_app() {
        let mut model = online_model("off");
        model.control_backend = Some(crate::model::ControlBackend::Service);
        let (mut tray, mut receiver) = tray(model);
        let mut items = Tray::menu(&tray);
        let label = TrayAction::Quit.label_for(false, Some(crate::model::ControlBackend::Service));
        assert_ne!(label, TrayAction::Quit.label(false));
        activate(&mut tray, &mut items, label);
        assert!(matches!(receiver.try_recv(), Ok(Action::RequestQuit)));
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
