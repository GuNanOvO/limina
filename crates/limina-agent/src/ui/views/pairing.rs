use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, DeviceDirectory, Model, bind_address, grouped_code, peer_hex};

use super::super::AgentApp;
use super::super::theme::*;

impl AgentApp {
    pub(crate) fn pair_map(ui: &mut egui::Ui) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 86.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, CANVAS);
        painter.rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.5_f32, INK),
            egui::StrokeKind::Inside,
        );
        let node_w = ((width - 92.0) / 2.0).clamp(112.0, 160.0);
        let node_h = 42.0;
        let left = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 20.0, rect.center().y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let right = egui::Rect::from_min_size(
            egui::pos2(rect.right() - 20.0 - node_w, rect.center().y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        for (node, title) in [(left, Key::PairingThisNode), (right, Key::PairingOtherNode)] {
            painter.rect_stroke(
                node,
                0.0,
                egui::Stroke::new(1.5_f32, INK),
                egui::StrokeKind::Inside,
            );
            painter.text(
                node.center(),
                egui::Align2::CENTER_CENTER,
                t(title),
                egui::FontId::new(10.0, semibold_family()),
                INK,
            );
        }
        let start = left.right_center();
        let end = right.left_center();
        painter.add(egui::Shape::dashed_line(
            &[start, end],
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(190, 182, 182)),
            5.0,
            5.0,
        ));
        let time = ui.ctx().input(|i| i.time) as f32;
        let t = (time * 0.7).fract();
        let dot = start + (end - start) * t;
        painter.circle_filled(dot, 3.5, ACCENT);
        painter.circle_stroke(
            dot,
            7.0,
            egui::Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)),
        );
    }
    pub(crate) fn pairing_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        ui.horizontal(|ui| {
            if Self::ghost_button(ui, t(Key::CommonBack)).clicked() {
                let _ = actions.send(Action::PairingBack);
            }
        });
        ui.add_space(18.0);
        ui.label(display(t(Key::PairingTitle), 32.0));
        ui.add_space(6.0);
        ui.label(muted(t(Key::PairingDescription), 13.0));
        if model.pairing.is_none() {
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(16.0);
        } else {
            ui.add_space(14.0);
        }

        if let Some(pairing) = model.pairing.clone() {
            egui::Frame::new()
                .fill(ACCENT)
                .corner_radius(0)
                .inner_margin(egui::Margin::same(24))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if let Some(network) = pairing.network_name.as_deref() {
                        ui.label(
                            egui::RichText::new(i18n::format(
                                Key::PairingNetworkName,
                                &[("name", i18n::display_network_name(network))],
                            ))
                            .size(10.0)
                            .color(INK),
                        );
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new(t(Key::PairingShowCode))
                            .family(semibold_family())
                            .size(11.0)
                            .color(INK),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(grouped_code(&pairing.code))
                            .monospace()
                            .size(40.0)
                            .color(INK),
                    );
                    ui.add_space(6.0);
                    let address = bind_address(&pairing.address);
                    ui.label(
                        egui::RichText::new(i18n::format(
                            Key::PairingListeningOn,
                            &[("address", address.as_str())],
                        ))
                        .size(11.0)
                        .color(INK),
                    );
                    if let Some(source) = pairing.source.as_deref() {
                        ui.label(
                            egui::RichText::new(i18n::format(
                                Key::PairingSource,
                                &[("source", source)],
                            ))
                            .size(10.0)
                            .color(INK),
                        );
                    }
                    if let Some(expires_at) = pairing.expires_at_unix_ms {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|duration| duration.as_millis() as u64)
                            .unwrap_or(0);
                        let seconds = expires_at.saturating_sub(now) / 1000;
                        ui.label(
                            egui::RichText::new(i18n::format(
                                Key::PairingCountdown,
                                &[("seconds", &seconds.to_string())],
                            ))
                            .size(10.0)
                            .color(INK),
                        );
                    }
                    if pairing.single_use {
                        ui.label(
                            egui::RichText::new(t(Key::PairingSingleUse))
                                .size(10.0)
                                .color(INK),
                        );
                    }
                });
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if Self::secondary_button(ui, t(Key::CommonCancel), 100.0).clicked() {
                    let _ = actions.send(Action::Cancel);
                }
                ui.spinner();
                ui.label(muted(t(Key::PairingWaiting), 11.0));
            });
        } else {
            if Self::primary_button(ui, t(Key::PairingShowCodeHere), 205.0).clicked() {
                let _ = actions.send(Action::StartPairing);
            }
            if model.busy {
                ui.spinner();
            }
            ui.add_space(18.0);
            ui.label(semibold(t(Key::PairingConnectOther), 13.0));
            ui.add_space(8.0);
            if Self::secondary_button(ui, t(Key::PairingScanLan), 104.0).clicked() {
                let _ = actions.send(Action::Discover);
            }
            if model.discovery_busy {
                ui.spinner();
                ui.label(muted(t(Key::PairingSearching), 11.0));
            }
            let discovered_names = DeviceDirectory::from_discovered(&model.discovered);
            for peer in &model.discovered {
                let address = format!("{}:{}", peer.address.ip(), peer.announcement.pair_port);
                let selected = model.address == address;
                let name = discovered_names.label(&peer_hex(peer.announcement.peer_id));
                if AgentApp::list_button(
                    ui,
                    i18n::format(
                        Key::PairingDiscovered,
                        &[("name", name.as_str()), ("address", address.as_str())],
                    ),
                    selected,
                )
                .clicked()
                {
                    model.address = address.clone();
                }
            }
            ui.add_space(18.0);
            ui.label(label(t(Key::PairingAddress)));
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .corner_radius(0)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut model.address)
                            .hint_text(egui::RichText::new("host:7382").color(MUTED))
                            .frame(false)
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.add_space(12.0);
            ui.label(label(t(Key::PairingCode)));
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CANVAS)
                .stroke(egui::Stroke::new(1.5_f32, INK))
                .corner_radius(0)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut model.code)
                            .hint_text(egui::RichText::new("1234 5678").color(MUTED))
                            .char_limit(12)
                            .font(egui::FontId::new(15.0, egui::FontFamily::Monospace))
                            .frame(false)
                            .desired_width(f32::INFINITY),
                    );
                    if response.changed() {
                        model.code.retain(|ch| ch.is_ascii_digit());
                        model.code.truncate(8);
                    }
                });
            ui.add_space(14.0);
            ui.horizontal_wrapped(|ui| {
                let ready = !model.address.trim().is_empty() && model.code.len() == 8;
                if AgentApp::primary_button_enabled(
                    ui,
                    t(Key::PairingPair),
                    92.0,
                    ready && !model.busy,
                )
                .clicked()
                {
                    let _ = actions.send(Action::Submit {
                        address: model.address.trim().to_owned(),
                        code: model.code.clone(),
                    });
                }
                if Self::ghost_button(ui, t(Key::CommonCancel)).clicked() {
                    let _ = actions.send(Action::Cancel);
                }
                if model.busy {
                    ui.spinner();
                }
            });
        }

        if let Some(error) = model.error.as_ref() {
            ui.add_space(14.0);
            ui.label(egui::RichText::new(error).size(11.0).color(ERROR));
        }
        if let Some(notice) = model.notice.as_ref() {
            ui.add_space(10.0);
            ui.label(muted(notice, 11.0));
        }
    }
}
