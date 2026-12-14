use std::sync::{Arc, Mutex};

use ksni::Tray;
use ksni::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model, peer_label, tray_title_label};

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
            .map(|model| tray_title_label(&model.status))
            .unwrap_or_else(|_| "Limina".to_owned())
    }

    fn icon_name(&self) -> String {
        "input-keyboard".to_owned()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(Action::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let (mode, peer, capture_enabled) = self
            .model
            .lock()
            .map(|model| {
                (
                    model.mode_line(),
                    peer_label(&model.status, model.status.peer.as_deref()),
                    model.status.capture == "on",
                )
            })
            .unwrap_or_else(|_| {
                (
                    t(Key::TrayUnavailable).to_owned(),
                    t(Key::CommonNone).to_owned(),
                    false,
                )
            });
        let pair = self.actions.clone();
        let capture = self.actions.clone();
        let layout = self.actions.clone();
        let reconnect = self.actions.clone();
        let discover = self.actions.clone();
        let quit = self.actions.clone();
        vec![
            StandardItem {
                label: i18n::format(Key::TrayMode, &[("mode", &mode)]),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: i18n::format(Key::TrayPeer, &[("peer", &peer)]),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: t(if capture_enabled {
                    Key::TrayStopCapture
                } else {
                    Key::TrayResumeCapture
                })
                .to_owned(),
                icon_name: if capture_enabled {
                    "media-playback-pause".to_owned()
                } else {
                    "media-playback-start".to_owned()
                },
                activate: Box::new(move |_| {
                    let _ = capture.send(if capture_enabled {
                        Action::Suspend
                    } else {
                        Action::Resume
                    });
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: t(Key::TrayPairDevice).to_owned(),
                icon_name: "network-connect".to_owned(),
                activate: Box::new(move |_| {
                    let _ = pair.send(Action::Pair);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: t(Key::TrayReconnectMesh).to_owned(),
                icon_name: "view-refresh".to_owned(),
                activate: Box::new(move |_| {
                    let _ = reconnect.send(Action::Reconnect);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: t(Key::TrayScreenLayout).to_owned(),
                icon_name: "preferences-desktop-display".to_owned(),
                activate: Box::new(move |_| {
                    let _ = layout.send(Action::ShowLayout);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: t(Key::TrayDiscoverPeers).to_owned(),
                icon_name: "network-wired".to_owned(),
                activate: Box::new(move |_| {
                    let _ = discover.send(Action::Discover);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: t(Key::TrayQuitAgent).to_owned(),
                icon_name: "application-exit".to_owned(),
                activate: Box::new(move |_| {
                    let _ = quit.send(Action::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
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
