mod receiver;
pub(crate) mod shortcuts;
mod startup;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, ReceiverSettings};
use crate::settings::Settings;

use super::super::AgentApp;
use super::super::theme::*;

impl AgentApp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settings_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        settings: &mut Settings,
        actions: &UnboundedSender<Action>,
        ctx: &egui::Context,
        system_dark: bool,
        shortcuts_modal_open: &mut bool,
        shortcut_snapshot: &mut Option<ReceiverSettings>,
    ) {
        ui.add_space(20.0);
        ui.label(display(t(Key::SettingsTitle), 29.0));
        ui.add_space(6.0);
        ui.label(body(t(Key::SettingsDescription)));
        ui.add_space(18.0);

        if startup::section(ui, settings, actions) {
            settings.apply_language();
            AgentApp::apply_theme(ctx, settings.theme, system_dark);
            let _ = settings.save();
        }
        ui.add_space(14.0);
        let online = model.link_error.is_none() && !model.server.status.role.is_empty();
        receiver::sharing_shortcuts_section(
            ui,
            model,
            actions,
            online,
            shortcuts_modal_open,
            shortcut_snapshot,
        );
        ui.add_space(14.0);
        receiver::security_section(ui, model, actions, online);
        ui.add_space(14.0);
        egui::CollapsingHeader::new(semibold(t(Key::SettingsGroupAdvanced), LABEL_SIZE))
            .default_open(false)
            .show(ui, |ui| {
                receiver::conflict_and_watchdog_section(ui, model, actions, online);
                ui.add_space(14.0);
                receiver::advanced_boundary_section(ui, model, actions, online);
            });
        if model.server.status.capture != "on" {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(secondary(t(Key::SettingsSuspendedNote)));
                if AgentApp::secondary_button_enabled(ui, t(Key::TrayResumeCapture), 120.0, online)
                    .clicked()
                {
                    let _ = actions.send(Action::Resume);
                }
            });
        }
    }
}
