use std::sync::{Arc, Mutex};

use ksni::Tray;
use ksni::menu::{MenuItem, StandardItem};
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, Model, peer_short};

pub struct AgentTray {
    pub model: Arc<Mutex<Model>>,
    pub actions: UnboundedSender<Action>,
}

impl Tray for AgentTray {
    fn id(&self) -> String {
        "limina".to_owned()
    }

    fn title(&self) -> String {
        "Limina".to_owned()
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
                    peer_short(model.status.peer.as_deref()),
                    model.status.enabled,
                )
            })
            .unwrap_or_else(|_| ("Limina unavailable".to_owned(), "none".to_owned(), false));
        let pair = self.actions.clone();
        let capture = self.actions.clone();
        let layout = self.actions.clone();
        let reconnect = self.actions.clone();
        let discover = self.actions.clone();
        let quit = self.actions.clone();
        vec![
            StandardItem {
                label: format!("Limina · {mode}"),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: format!("Peer  {peer}"),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: if capture_enabled {
                    "Stop capture".to_owned()
                } else {
                    "Resume capture".to_owned()
                },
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
                label: "Pair device…".to_owned(),
                icon_name: "network-connect".to_owned(),
                activate: Box::new(move |_| {
                    let _ = pair.send(Action::Pair);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Reconnect mesh".to_owned(),
                icon_name: "view-refresh".to_owned(),
                activate: Box::new(move |_| {
                    let _ = reconnect.send(Action::Reconnect);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Screen layout…".to_owned(),
                icon_name: "preferences-desktop-display".to_owned(),
                activate: Box::new(move |_| {
                    let _ = layout.send(Action::ShowLayout);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Discover peers".to_owned(),
                icon_name: "network-wired".to_owned(),
                activate: Box::new(move |_| {
                    let _ = discover.send(Action::Discover);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit agent".to_owned(),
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
