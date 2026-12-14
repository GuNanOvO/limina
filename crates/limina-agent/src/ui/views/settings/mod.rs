mod capabilities;
mod receiver;
mod shortcuts;
mod startup;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, Model};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::theme::*;

impl AgentApp {
    pub(crate) fn settings_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(20.0);
        ui.label(display(t(Key::SettingsTitle), 29.0));
        ui.add_space(6.0);
        ui.label(muted(t(Key::SettingsDescription), 13.0));
        ui.add_space(18.0);

        if startup::section(ui, settings, actions) {
            settings.apply_language();
            let _ = settings.save();
        }
        ui.add_space(14.0);
        capabilities::section(ui);
        ui.add_space(14.0);
        let online = model.link_error.is_none() && !model.status.role.is_empty();
        receiver::conflict_and_watchdog_section(ui, model, actions, online);
        ui.add_space(14.0);
        receiver::section(ui, model, actions, online);
        if model.status.capture != "on" {
            ui.add_space(10.0);
            ui.label(muted(t(Key::SettingsSuspendedNote), 11.0));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(8.0);
            ui.label(muted(notice, 11.0));
        }
        ui.add_space(10.0);
        ui.label(muted(
            i18n::format(Key::SettingsVersion, &[("version", VERSION)]),
            10.0,
        ));
    }
}
