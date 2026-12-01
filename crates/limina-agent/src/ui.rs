use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, Model, View, bind_address, grouped_code, peer_short};

const INK: egui::Color32 = egui::Color32::from_rgb(238, 233, 224);
const MUTED: egui::Color32 = egui::Color32::from_rgb(155, 149, 139);
const SURFACE: egui::Color32 = egui::Color32::from_rgb(25, 26, 28);
const CARD: egui::Color32 = egui::Color32::from_rgb(32, 33, 36);
const BORDER: egui::Color32 = egui::Color32::from_rgb(58, 58, 60);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(224, 168, 92);
const ERROR: egui::Color32 = egui::Color32::from_rgb(231, 121, 111);

pub struct AgentApp {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    was_visible: bool,
}

impl AgentApp {
    pub fn new(
        model: Arc<Mutex<Model>>,
        actions: UnboundedSender<Action>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        Self {
            model,
            actions,
            repaint,
            was_visible: false,
        }
    }

    fn visuals() -> egui::Visuals {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = SURFACE;
        visuals.window_fill = SURFACE;
        visuals.extreme_bg_color = egui::Color32::from_rgb(20, 21, 22);
        visuals.faint_bg_color = CARD;
        visuals.override_text_color = Some(INK);
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(39, 40, 43);
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(49, 50, 53);
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(57, 58, 60);
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
        visuals.window_corner_radius = egui::CornerRadius::same(14);
        visuals
    }

    fn card() -> egui::Frame {
        egui::Frame::new()
            .fill(CARD)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .corner_radius(14)
            .inner_margin(egui::Margin::same(24))
    }

    fn status_row(ui: &mut egui::Ui, label: &str, value: &str) {
        ui.horizontal(|ui| {
            ui.add_sized(
                [92.0, 20.0],
                egui::Label::new(egui::RichText::new(label).size(11.0).color(MUTED)),
            );
            ui.label(egui::RichText::new(value).size(14.0).color(INK));
        });
    }

    fn status_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("LIMINA")
                .size(11.0)
                .strong()
                .color(ACCENT),
        );
        ui.add_space(2.0);
        ui.label(egui::RichText::new("Threshold control").size(28.0).strong());
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(model.mode_line())
                .size(14.0)
                .color(MUTED),
        );
        ui.add_space(20.0);

        Self::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::status_row(ui, "Lock", &model.status.lock);
            Self::status_row(ui, "Peer", &peer_short(model.status.peer.as_deref()));
            Self::status_row(ui, "Epoch", &model.status.epoch.to_string());
            Self::status_row(
                ui,
                "Enable",
                if model.status.enabled {
                    "enabled this boot"
                } else {
                    "disabled"
                },
            );
            Self::status_row(
                ui,
                "Link",
                if model.status.connected {
                    "connected"
                } else {
                    "not connected"
                },
            );
            if model.status.arm_required {
                Self::status_row(
                    ui,
                    "Remote arm",
                    if model.status.armed {
                        "armed for this window"
                    } else {
                        "not armed"
                    },
                );
            }
        });
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            let pair = ui.add_sized(
                [150.0, 36.0],
                egui::Button::new(egui::RichText::new("Pair device…").strong()),
            );
            if pair.clicked() {
                let _ = actions.send(Action::Pair);
            }
            if ui
                .add_sized([100.0, 36.0], egui::Button::new("Layout"))
                .clicked()
            {
                let _ = actions.send(Action::ShowLayout);
            }
            let toggle = if model.status.enabled {
                "Disable input"
            } else {
                "Enable input"
            };
            let action = if model.status.enabled {
                Action::Disable
            } else {
                Action::Enable
            };
            if ui
                .add_sized([130.0, 36.0], egui::Button::new(toggle))
                .clicked()
            {
                let _ = actions.send(action);
            }
            if model.status.arm_required
                && ui
                    .add_sized([150.0, 36.0], egui::Button::new("Arm remote input"))
                    .clicked()
            {
                let _ = actions.send(Action::Arm);
            }
            if ui
                .add_sized([100.0, 36.0], egui::Button::new("Close"))
                .clicked()
            {
                let _ = actions.send(Action::Hide);
            }
        });
        if let Some(error) = model.error.as_ref() {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
        }
        if let Some(error) = model.link_error.as_ref() {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(error).size(11.0).color(MUTED));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(notice).size(12.0).color(MUTED));
        }
    }

    fn pairing_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("LIMINA / PAIR")
                .size(11.0)
                .strong()
                .color(ACCENT),
        );
        ui.add_space(2.0);
        ui.label(egui::RichText::new("Pair a device").size(28.0).strong());
        ui.add_space(4.0);

        if model.controlled() {
            ui.label(
                egui::RichText::new("Show this code on the controlling machine.")
                    .size(13.0)
                    .color(MUTED),
            );
            ui.add_space(18.0);
            Self::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    if let Some(pairing) = model.pairing.as_ref() {
                        ui.label(
                            egui::RichText::new(grouped_code(&pairing.code))
                                .monospace()
                                .size(44.0)
                                .strong()
                                .color(ACCENT),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "listening on {}",
                                bind_address(&pairing.address)
                            ))
                            .size(12.0)
                            .color(MUTED),
                        );
                    } else if model.busy {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new("creating a code…")
                                .size(12.0)
                                .color(MUTED),
                        );
                    } else {
                        ui.label(egui::RichText::new("No active code").size(16.0));
                    }
                });
            });
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if model.pairing.is_none()
                    && !model.busy
                    && ui
                        .add_sized([110.0, 36.0], egui::Button::new("New code"))
                        .clicked()
                {
                    let _ = actions.send(Action::Pair);
                }
                if ui
                    .add_sized([110.0, 36.0], egui::Button::new("Cancel"))
                    .clicked()
                {
                    let _ = actions.send(Action::Cancel);
                }
                if model.pairing.is_some() {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("waiting for the controller…")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
        } else {
            ui.label(
                egui::RichText::new("Enter the address and the code shown on the other machine.")
                    .size(13.0)
                    .color(MUTED),
            );
            ui.add_space(18.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!model.discovery_busy, egui::Button::new("Scan LAN"))
                    .clicked()
                {
                    let _ = actions.send(crate::model::Action::Discover);
                }
                if model.discovery_busy {
                    ui.spinner();
                    ui.label(egui::RichText::new("searching…").size(12.0).color(MUTED));
                }
            });
            if !model.discovered.is_empty() {
                ui.add_space(6.0);
                for peer in &model.discovered {
                    let address = format!("{}:{}", peer.address.ip(), peer.announcement.pair_port);
                    if ui
                        .button(format!(
                            "{}  {:?}  {}",
                            peer.announcement.name, peer.announcement.role, address
                        ))
                        .clicked()
                    {
                        model.address = address;
                    }
                }
            }
            ui.add_space(18.0);
            Self::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("Address").size(11.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut model.address)
                        .hint_text("host:7382")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(12.0);
                ui.label(egui::RichText::new("Code").size(11.0).color(MUTED));
                let response = ui.add(
                    egui::TextEdit::singleline(&mut model.code)
                        .hint_text("12345678")
                        .char_limit(8)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY),
                );
                if response.changed() {
                    model.code.retain(|ch| ch.is_ascii_digit());
                }
            });
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let ready = !model.address.trim().is_empty() && model.code.len() == 8;
                let pair = ui.add_enabled(
                    ready && !model.busy,
                    egui::Button::new(egui::RichText::new("Pair").strong())
                        .min_size([92.0, 36.0].into()),
                );
                if pair.clicked() {
                    let _ = actions.send(Action::Submit {
                        address: model.address.trim().to_owned(),
                        code: model.code.clone(),
                    });
                }
                if ui
                    .add_sized([110.0, 36.0], egui::Button::new("Cancel"))
                    .clicked()
                {
                    let _ = actions.send(Action::Cancel);
                }
                if model.busy {
                    ui.spinner();
                }
            });
        }

        if let Some(error) = model.error.as_ref() {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
        }
        if let Some(error) = model.link_error.as_ref() {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(error).size(11.0).color(MUTED));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(notice).size(12.0).color(MUTED));
        }
    }
}

fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new("LIMINA / LAYOUT")
            .size(11.0)
            .strong()
            .color(ACCENT),
    );
    ui.add_space(2.0);
    ui.label(egui::RichText::new("N-machine edges").size(28.0).strong());
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("One edge per line: FROM:SIDE:PEER_HEX:TO")
            .size(12.0)
            .color(MUTED),
    );
    ui.label(
        egui::RichText::new("Example: 0:right:<peer-id>:0")
            .size(11.0)
            .color(MUTED),
    );
    ui.add_space(10.0);
    egui::ScrollArea::vertical()
        .max_height(220.0)
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut model.layout_text)
                    .desired_rows(8)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY),
            );
        });
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if ui
            .add_sized([110.0, 36.0], egui::Button::new("Apply"))
            .clicked()
        {
            let specs = model
                .layout_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let _ = actions.send(Action::ApplyLayout(specs));
        }
        if ui
            .add_sized([110.0, 36.0], egui::Button::new("Back"))
            .clicked()
        {
            let _ = actions.send(Action::Show);
        }
    });
    if let Some(error) = model.error.as_ref() {
        ui.add_space(8.0);
        ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
    }
}

impl eframe::App for AgentApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Ok(mut slot) = self.repaint.lock() {
            *slot = Some(ctx.clone());
        }
        let Ok(mut model) = self.model.lock() else {
            return;
        };
        ctx.set_visuals(Self::visuals());
        if ctx.input(|input| input.viewport().close_requested()) {
            if !model.tray_available {
                std::process::exit(0);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            model.visible = false;
        }
        if model.visible != self.was_visible {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(model.visible));
            if model.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.was_visible = model.visible;
        }
        if !model.visible {
            return;
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::same(24)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.set_min_width(360.0);
                    match model.view {
                        View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                        View::Layout => layout_view(ui, &mut model, &self.actions),
                        View::Status => Self::status_view(ui, &mut model, &self.actions),
                    }
                });
            });
        drop(model);
        ctx.request_repaint_after(Duration::from_millis(900));
    }
}
