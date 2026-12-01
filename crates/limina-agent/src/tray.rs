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
        let (mode, peer, enabled) = self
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
        let setup = self.actions.clone();
        let layout = self.actions.clone();
        let discover = self.actions.clone();
        let enable = self.actions.clone();
        let disable = self.actions.clone();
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
                label: "Pair device…".to_owned(),
                icon_name: "network-connect".to_owned(),
                activate: Box::new(move |_| {
                    let _ = pair.send(Action::Pair);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "This machine setup…".to_owned(),
                icon_name: "preferences-system".to_owned(),
                activate: Box::new(move |_| {
                    let _ = setup.send(Action::ShowSetup);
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
            StandardItem {
                label: "Enable input".to_owned(),
                icon_name: "input-keyboard".to_owned(),
                enabled: !enabled,
                activate: Box::new(move |_| {
                    let _ = enable.send(Action::Enable);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Disable input".to_owned(),
                icon_name: "process-stop".to_owned(),
                enabled,
                activate: Box::new(move |_| {
                    let _ = disable.send(Action::Disable);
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
