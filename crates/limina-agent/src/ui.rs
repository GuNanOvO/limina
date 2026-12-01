use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, Model, View, bind_address, grouped_code, peer_short, seed_layout};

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
        initially_visible: bool,
    ) -> Self {
        Self {
            model,
            actions,
            repaint,
            was_visible: initially_visible,
        }
    }

    /// Install the palette once at context creation, so showing or resizing the
    /// window does not rebuild the full style while the surface is still black.
    pub fn install_style(ctx: &egui::Context) {
        ctx.set_visuals(Self::visuals());
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 7.0);
        });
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

    fn nav_bar(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
        ui.horizontal(|ui| {
            if ui
                .selectable_label(model.view == View::Status, "Status")
                .clicked()
            {
                let _ = actions.send(Action::Show);
            }
            if ui
                .selectable_label(model.view == View::Setup, "Setup")
                .clicked()
            {
                let _ = actions.send(Action::ShowSetup);
            }
            if ui
                .selectable_label(model.view == View::Layout, "Layout")
                .clicked()
            {
                let _ = actions.send(Action::ShowLayout);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(if model.status.connected {
                        "daemon connected"
                    } else {
                        "daemon offline"
                    })
                    .size(10.0)
                    .color(if model.status.connected {
                        ACCENT
                    } else {
                        MUTED
                    }),
                );
            });
        });
        ui.separator();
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

        if model.link_error.is_some() && model.status.role.is_empty() {
            egui::Frame::new()
                .fill(CARD)
                .stroke(egui::Stroke::new(1.0_f32, ERROR))
                .corner_radius(14)
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new("Limina daemon is not running").size(16.0).strong());
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Set up this machine to create the daemon configuration, or retry after it starts.")
                            .size(12.0)
                            .color(MUTED),
                    );
                    if let Some(error) = model.link_error.as_ref() {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(error).size(10.0).color(MUTED));
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_sized([120.0, 34.0], egui::Button::new("Open setup"))
                            .clicked()
                        {
                            let _ = actions.send(Action::ShowSetup);
                        }
                        if ui
                            .add_sized([90.0, 34.0], egui::Button::new("Retry"))
                            .clicked()
                        {
                            let _ = actions.send(Action::Refresh);
                        }
                    });
                });
            return;
        }

        Self::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::status_row(ui, "Lock", &model.status.lock);
            Self::status_row(ui, "Peer", &peer_short(model.status.peer.as_deref()));
            Self::status_row(
                ui,
                "Machines",
                &format!("{} paired", model.status.peers.len()),
            );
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
        ui.horizontal_wrapped(|ui| {
            let pair = ui.add_sized(
                [140.0, 36.0],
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
            if ui
                .add_sized([100.0, 36.0], egui::Button::new("Setup"))
                .clicked()
            {
                let _ = actions.send(Action::ShowSetup);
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
                .add_sized([122.0, 36.0], egui::Button::new(toggle))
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

fn side_label(side: &str) -> &str {
    match side {
        "left" => "Left edge",
        "right" => "Right edge",
        "top" => "Top edge",
        "bottom" => "Bottom edge",
        _ => "Unplaced",
    }
}

fn peer_by_id<'a>(model: &'a Model, peer_id: &str) -> Option<&'a limina_ipc::PeerView> {
    model
        .status
        .peers
        .iter()
        .find(|peer| peer.peer_id == peer_id)
}

fn peer_label(peer: &limina_ipc::PeerView) -> String {
    if peer.name.is_empty() || peer.name == "paired" {
        peer_short(Some(&peer.peer_id))
    } else {
        format!("{}  {}", peer.name, peer_short(Some(&peer.peer_id)))
    }
}

fn peer_chip_label(peer: &limina_ipc::PeerView) -> String {
    if peer.name.is_empty() || peer.name == "paired" {
        peer_short(Some(&peer.peer_id))
    } else {
        peer.name.clone()
    }
}

fn assigned_peer(model: &Model, side: &str) -> Option<String> {
    model
        .layout_sides
        .iter()
        .find(|(_, assigned)| assigned == side)
        .map(|(peer, _)| peer.clone())
}

fn assign_peer(model: &mut Model, side: &str, peer_id: String) {
    for (id, assigned) in &mut model.layout_sides {
        if *assigned == side {
            *assigned = String::new();
        }
        if *id == peer_id {
            *assigned = side.to_owned();
        }
    }
}

fn edge_slot(ui: &mut egui::Ui, model: &mut Model, side: &'static str, width: f32) {
    let current = assigned_peer(model, side);
    let current_label = current
        .as_deref()
        .and_then(|id| peer_by_id(model, id))
        .map(peer_chip_label)
        .unwrap_or_else(|| "Empty".to_owned());
    let connected = current
        .as_deref()
        .and_then(|id| peer_by_id(model, id))
        .is_some_and(|peer| peer.connected);
    let mut chosen: Option<String> = None;

    ui.allocate_ui_with_layout(
        egui::vec2(width + 22.0, 104.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_clip_rect(ui.max_rect());
            egui::Frame::new()
                .fill(if current.is_some() { CARD } else { SURFACE })
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    if current.is_some() { ACCENT } else { BORDER },
                ))
                .corner_radius(12)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.label(
                        egui::RichText::new(side_label(side))
                            .size(10.0)
                            .color(MUTED),
                    );
                    ui.add_space(3.0);
                    egui::ComboBox::from_id_salt(format!("layout-side-{side}"))
                        .selected_text(egui::RichText::new(current_label).size(12.0))
                        .width(width - 18.0)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(current.is_none(), "Empty").clicked() {
                                chosen = Some(String::new());
                            }
                            for peer in &model.status.peers {
                                let selected = current.as_deref() == Some(peer.peer_id.as_str());
                                if ui.selectable_label(selected, peer_label(peer)).clicked() {
                                    chosen = Some(peer.peer_id.clone());
                                }
                            }
                        });
                    if current.is_some() {
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(if connected { "connected" } else { "offline" })
                                .size(9.0)
                                .color(if connected { ACCENT } else { MUTED }),
                        );
                    }
                });
        },
    );
    if let Some(peer_id) = chosen {
        assign_peer(model, side, peer_id);
    }
}

fn layout_center(ui: &mut egui::Ui, model: &Model) {
    let paired = model.status.peers.len();
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(12)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(120.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("THIS SCREEN").size(10.0).color(MUTED));
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Desktop").size(16.0).strong());
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{paired} paired machine{}",
                        if paired == 1 { "" } else { "s" }
                    ))
                    .size(10.0)
                    .color(MUTED),
                );
            });
        });
}

fn setup_role_card(ui: &mut egui::Ui, selected: bool, title: &str, detail: &str) -> egui::Response {
    let fill = if selected { CARD } else { SURFACE };
    let stroke = if selected { ACCENT } else { BORDER };
    let response = egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(
            if selected { 2.0_f32 } else { 1.0_f32 },
            stroke,
        ))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_height(72.0);
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(title).size(15.0).strong());
            ui.add_space(3.0);
            ui.label(egui::RichText::new(detail).size(11.0).color(MUTED));
        })
        .response;
    response.interact(egui::Sense::click())
}

fn setup_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(4.0);
    ui.label(egui::RichText::new("This machine").size(28.0).strong());
    ui.add_space(3.0);
    ui.label(
        egui::RichText::new(
            "Choose what this computer does, then apply. The daemon restarts once.",
        )
        .size(12.0)
        .color(MUTED),
    );
    ui.add_space(16.0);

    ui.label(egui::RichText::new("Role").size(11.0).strong().color(MUTED));
    ui.add_space(6.0);
    ui.columns(2, |columns| {
        if setup_role_card(
            &mut columns[0],
            model.setup_role == "controlling",
            "Controls this desk",
            "Its keyboard and pointer drive the other machine.",
        )
        .clicked()
        {
            model.setup_role = "controlling".to_owned();
        }
        if setup_role_card(
            &mut columns[1],
            model.setup_role == "controlled",
            "Is controlled",
            "Accepts keyboard and pointer from the controller.",
        )
        .clicked()
        {
            model.setup_role = "controlled".to_owned();
        }
    });
    ui.add_space(16.0);

    if model.setup_role == "controlling" {
        ui.label(
            egui::RichText::new("Other machine")
                .size(11.0)
                .strong()
                .color(MUTED),
        );
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut model.setup_peer)
                .hint_text("192.0.2.20:7381")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!model.discovery_busy, egui::Button::new("Scan LAN"))
                .clicked()
            {
                let _ = actions.send(Action::Discover);
            }
            if model.discovery_busy {
                ui.spinner();
                ui.label(egui::RichText::new("searching…").size(11.0).color(MUTED));
            }
        });
        if !model.discovered.is_empty() {
            ui.add_space(4.0);
            for peer in &model.discovered {
                if peer.announcement.role != limina_proto::Role::Controlled {
                    continue;
                }
                let address = format!("{}:{}", peer.address.ip(), peer.announcement.port);
                if ui
                    .button(format!("{}  {}", peer.announcement.name, address))
                    .clicked()
                {
                    model.setup_peer = address;
                }
            }
        }
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Use the controlled machine's session port (usually 7381).")
                .size(10.0)
                .color(MUTED),
        );
    } else {
        egui::Frame::new()
            .fill(CARD)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("Listening for a controller")
                        .size(13.0)
                        .strong(),
                );
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new("Session 0.0.0.0:7381 · pairing 0.0.0.0:7382")
                        .size(11.0)
                        .color(MUTED),
                );
            });
    }
    ui.add_space(16.0);

    ui.checkbox(
        &mut model.setup_auto_enable,
        "Forward input automatically after reboot",
    );
    ui.label(
        egui::RichText::new("Off by default. Enabling skips the per-boot local Enable step; only do this on a trusted LAN.")
            .size(10.0)
            .color(MUTED),
    );
    ui.add_space(8.0);
    ui.checkbox(
        &mut model.setup_remote_unlock,
        "Allow remote unlock on the lock screen",
    );
    if model.setup_role == "controlled" {
        ui.add_space(8.0);
        ui.checkbox(
            &mut model.setup_require_arm,
            "Require local Arm before remote focus",
        );
    }

    ui.add_space(12.0);
    ui.collapsing("Advanced", |ui| {
        ui.label(egui::RichText::new("logind seat").size(10.0).color(MUTED));
        ui.add(egui::TextEdit::singleline(&mut model.setup_seat).hint_text("seat0"));
    });
    ui.add_space(14.0);

    if let Some(error) = model.error.as_ref() {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
    }
    if let Some(notice) = model.notice.as_ref() {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(notice).size(12.0).color(MUTED));
    }
}

fn setup_actions(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    let ready = !model.setup_busy
        && (model.setup_role == "controlled" || !model.setup_peer.trim().is_empty());
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !model.setup_busy && ready,
                egui::Button::new(egui::RichText::new("Apply & restart").strong())
                    .min_size([160.0, 36.0].into()),
            )
            .clicked()
        {
            let _ = actions.send(Action::ApplySetup {
                role: model.setup_role.clone(),
                peer: model.setup_peer.trim().to_owned(),
                seat: if model.setup_seat.trim().is_empty() {
                    "seat0".to_owned()
                } else {
                    model.setup_seat.trim().to_owned()
                },
                auto_enable: model.setup_auto_enable,
                remote_unlock: model.setup_remote_unlock,
                require_arm: model.setup_require_arm,
            });
        }
        if model.setup_busy {
            ui.spinner();
            ui.label(
                egui::RichText::new("waiting for authentication…")
                    .size(11.0)
                    .color(MUTED),
            );
        }
    });
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(
            "Applying asks for administrator authentication and restarts the Limina daemon.",
        )
        .size(10.0)
        .color(MUTED),
    );
}

fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new("Screen arrangement")
            .size(28.0)
            .strong(),
    );
    ui.add_space(4.0);

    if model.controlled() {
        ui.label(
            egui::RichText::new("Screen position is set on the controlling machine. This machine only shows its current connection.")
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(14.0);
        if let Some(error) = model.error.as_ref() {
            ui.add_space(10.0);
            ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
        }
        return;
    }

    if !model.layout_seeded || model.layout_sides.len() != model.status.peers.len() {
        seed_layout(model);
    }
    if model.status.peers.is_empty() {
        egui::Frame::new()
            .fill(CARD)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .corner_radius(12)
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("No paired machines yet")
                        .size(15.0)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Pair a machine first, then place it on an edge of this screen.",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
                ui.add_space(10.0);
                if ui.button("Pair a machine…").clicked() {
                    let _ = actions.send(Action::Pair);
                }
            });
        return;
    }

    ui.label(
        egui::RichText::new(
            "Moving the pointer across an assigned edge switches keyboard and pointer control.",
        )
        .size(12.0)
        .color(MUTED),
    );
    ui.add_space(12.0);
    ui.vertical_centered(|ui| {
        edge_slot(ui, model, "top", 200.0);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            edge_slot(ui, model, "left", 96.0);
            ui.add_space(4.0);
            layout_center(ui, model);
            ui.add_space(4.0);
            edge_slot(ui, model, "right", 96.0);
        });
        ui.add_space(6.0);
        edge_slot(ui, model, "bottom", 200.0);
    });
    ui.add_space(12.0);
    ui.horizontal_wrapped(|ui| {
        let specs: Vec<String> = model
            .layout_sides
            .iter()
            .filter(|(_, side)| !side.is_empty())
            .map(|(peer, side)| format!("0:{side}:{peer}:0"))
            .collect();
        let has_duplicate = {
            let mut sides: Vec<&str> = model
                .layout_sides
                .iter()
                .map(|(_, side)| side.as_str())
                .filter(|side| !side.is_empty())
                .collect();
            sides.sort_unstable();
            sides.windows(2).any(|pair| pair[0] == pair[1])
        };
        if ui
            .add_enabled(
                !has_duplicate && !specs.is_empty(),
                egui::Button::new(egui::RichText::new("Apply arrangement").strong())
                    .min_size([160.0, 36.0].into()),
            )
            .clicked()
        {
            let _ = actions.send(Action::ApplyLayout(specs));
        }
        if has_duplicate {
            ui.label(
                egui::RichText::new("Each edge needs a different machine")
                    .size(11.0)
                    .color(ERROR),
            );
        }
    });
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(
            "A machine can sit on only one edge. Unassigned edges do not trigger focus.",
        )
        .size(10.0)
        .color(MUTED),
    );
    ui.add_space(10.0);
    ui.collapsing("Advanced edge syntax", |ui| {
        ui.label(
            egui::RichText::new("FROM:SIDE:PEER_HEX:TO, one edge per line")
                .size(10.0)
                .color(MUTED),
        );
        egui::ScrollArea::vertical()
            .max_height(120.0)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut model.layout_text)
                        .desired_rows(4)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY),
                );
            });
        if ui.button("Apply advanced text").clicked() {
            let specs = model
                .layout_text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            let _ = actions.send(Action::ApplyLayout(specs));
        }
    });
    if let Some(error) = model.error.as_ref() {
        ui.add_space(8.0);
        ui.label(egui::RichText::new(error).size(12.0).color(ERROR));
    }
    if let Some(notice) = model.notice.as_ref() {
        ui.add_space(8.0);
        ui.label(egui::RichText::new(notice).size(11.0).color(MUTED));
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
        if ctx.input(|input| input.viewport().close_requested()) {
            if !model.tray_available {
                std::process::exit(0);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // Keep the mapped surface alive. Hiding a Wayland surface while
            // cancelling close can leave the compositor showing a black window
            // until the next frame; minimize instead.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            model.visible = false;
        }
        if model.visible != self.was_visible {
            if model.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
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
                if matches!(model.view, View::Status | View::Setup | View::Layout) {
                    Self::nav_bar(ui, &model, &self.actions);
                }
                if model.view == View::Setup {
                    egui::TopBottomPanel::bottom("setup-footer")
                        .resizable(false)
                        .frame(
                            egui::Frame::NONE
                                .fill(SURFACE)
                                .inner_margin(egui::Margin::symmetric(0, 8)),
                        )
                        .show_inside(ui, |ui| {
                            setup_actions(ui, &mut model, &self.actions);
                        });
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.set_min_width(360.0);
                    match model.view {
                        View::Pairing => Self::pairing_view(ui, &mut model, &self.actions),
                        View::Layout => layout_view(ui, &mut model, &self.actions),
                        View::Setup => setup_view(ui, &mut model, &self.actions),
                        View::Status => Self::status_view(ui, &mut model, &self.actions),
                    }
                });
            });
        drop(model);
        ctx.request_repaint_after(Duration::from_millis(900));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: &str, name: &str) -> limina_ipc::PeerView {
        limina_ipc::PeerView {
            peer_id: id.to_owned(),
            name: name.to_owned(),
            address: None,
            connected: false,
        }
    }

    #[test]
    fn assigning_a_peer_moves_it_without_duplicating_a_side() {
        let mut model = Model::default();
        model.status.peers = vec![
            peer("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "alpha"),
            peer("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "beta"),
        ];
        model.layout_sides = vec![
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                "left".to_owned(),
            ),
            (
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                "right".to_owned(),
            ),
        ];
        assign_peer(
            &mut model,
            "left",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        );
        assert_eq!(model.layout_sides[0].1, "");
        assert_eq!(model.layout_sides[1].1, "left");
        assign_peer(&mut model, "left", String::new());
        assert_eq!(model.layout_sides[0].1, "");
        assert_eq!(model.layout_sides[1].1, "");
    }
}
