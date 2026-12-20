use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, ConfirmKind, Model};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::modals::danger_button;
use super::super::theme::*;
use super::layout::network_name_control;

pub(crate) fn networks_view(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    ui.add_space(SPACE_5);
    ui.label(type_text(TypeRole::PageTitle, t(Key::NetworksTitle)));
    ui.add_space(SPACE_2);
    if AgentApp::primary_button_enabled(
        ui,
        icons::with_text(Glyph::Add, t(Key::CommonNewNetwork)),
        150.0,
        !model.busy,
    )
    .clicked()
    {
        let _ = actions.send(Action::NetworkCreate);
    }
    ui.add_space(14.0);
    let networks: Vec<_> = model
        .server
        .status
        .networks
        .iter()
        .filter(|network| !network.closed)
        .cloned()
        .collect();
    if networks.is_empty() {
        AgentApp::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(type_text(
                TypeRole::SectionTitle,
                t(Key::NetworksEmptyTitle),
            ));
            ui.add_space(4.0);
            ui.label(body(t(Key::NetworksEmptyDetail)));
        });
        return;
    }
    let active_id = model.server.status.active_network.clone();
    for network in networks {
        let is_active = network.active || active_id.as_deref() == Some(network.id.as_str());
        let state = if is_active && model.server.status.presence != "away" {
            t(Key::NetworksInUse)
        } else {
            t(Key::NetworksAway)
        };
        AgentApp::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            network_name_control(ui, model, &network, actions, Key::StatusNetwork);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(semibold(state, SECONDARY_SIZE));
                let count = network.member_count().to_string();
                ui.label(secondary(i18n::format(
                    Key::CommonMembers,
                    &[("count", count.as_str())],
                )));
            });
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if !is_active {
                    let enabled = !model.busy;
                    if AgentApp::secondary_button_enabled(
                        ui,
                        t(Key::NetworksSwitch),
                        138.0,
                        enabled,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::NetworkActivate(network.id.clone()));
                    }
                }
                if danger_button(
                    ui,
                    icons::with_text(Glyph::SignOut, t(Key::CommonLeaveNetwork)),
                    130.0,
                )
                .clicked()
                {
                    let name = i18n::display_network_name(&network.name).to_owned();
                    model.confirm = Some(
                        if is_active && crate::model::local_input_missing(&model.server.status) {
                            ConfirmKind::HeadlessLeave {
                                id: network.id.clone(),
                                name,
                            }
                        } else {
                            ConfirmKind::LeaveNetwork {
                                id: network.id.clone(),
                                name,
                            }
                        },
                    );
                }
                if crate::ui::modals::danger_button_width(
                    ui,
                    t(Key::CommonCloseNetwork),
                    ControlWidth::Regular,
                )
                .clicked()
                {
                    model.confirm = Some(ConfirmKind::CloseNetwork {
                        id: network.id.clone(),
                        name: i18n::display_network_name(&network.name).to_owned(),
                    });
                }
            });
        });
        ui.add_space(10.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

    fn sample_model() -> Model {
        Model {
            server: ServerState {
                status: limina_ipc::Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![
                        limina_ipc::NetworkView {
                            id: "net-1".to_owned(),
                            name: "Home".to_owned(),
                            active: true,
                            closed: false,
                            membership_epoch: 1,
                            members: Vec::new(),
                            topology: None,
                        },
                        limina_ipc::NetworkView {
                            id: "net-2".to_owned(),
                            name: "Office".to_owned(),
                            active: false,
                            closed: false,
                            membership_epoch: 1,
                            members: Vec::new(),
                            topology: None,
                        },
                    ],
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn networks_view_lists_all_saved_networks() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = sample_model();
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(760.0, 900.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    networks_view(ui, &mut model, &actions);
                });
            },
        );
        let text = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Home"));
        assert!(text.contains("Office"));
        assert!(text.contains(t(Key::CommonNewNetwork)));
    }
}
