use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{Action, DeviceDirectory, Model, bind_address, grouped_code, peer_hex};

use super::super::AgentApp;
use super::super::theme::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairingRequirement {
    Address,
    Code,
    Busy,
}

pub(crate) fn pairing_requirement(
    address: &str,
    code: &str,
    busy: bool,
) -> Option<PairingRequirement> {
    if address.trim().is_empty() {
        Some(PairingRequirement::Address)
    } else {
        let code = code.trim();
        if code.len() != 8 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            Some(PairingRequirement::Code)
        } else if busy {
            Some(PairingRequirement::Busy)
        } else {
            None
        }
    }
}

fn pairing_requirement_key(requirement: PairingRequirement) -> Key {
    match requirement {
        PairingRequirement::Address => Key::PairingNeedAddress,
        PairingRequirement::Code => Key::PairingNeedCode,
        PairingRequirement::Busy => Key::PairingBusy,
    }
}

pub(crate) fn pairing_code_expired(expires_at_unix_ms: Option<u64>, now_ms: u64) -> bool {
    expires_at_unix_ms.is_some_and(|expires| expires <= now_ms)
}

pub(crate) fn pairing_code_remaining_seconds(
    expires_at_unix_ms: Option<u64>,
    now_ms: u64,
) -> Option<u64> {
    expires_at_unix_ms.map(|expires| expires.saturating_sub(now_ms) / 1000)
}

pub(crate) fn pairing_discovery_empty(
    discovery_busy: bool,
    discovery_completed: bool,
    discovered_count: usize,
) -> bool {
    !discovery_busy && discovery_completed && discovered_count == 0
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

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
                egui::FontId::new(LABEL_SIZE, semibold_family()),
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
    fn pairing_expired_controls(
        ui: &mut egui::Ui,
        model: &Model,
        actions: &UnboundedSender<Action>,
    ) {
        ui.label(
            egui::RichText::new(t(Key::PairingCodeExpired))
                .size(BODY_SIZE)
                .color(ERROR),
        );
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if Self::primary_button_enabled(ui, t(Key::PairingRegenerate), 180.0, !model.busy)
                .clicked()
            {
                let _ = actions.send(Action::StartPairing);
            }
            if Self::secondary_button(ui, t(Key::CommonCancel), 100.0).clicked() {
                let _ = actions.send(Action::Cancel);
            }
            if model.busy {
                ui.spinner();
            }
        });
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
        ui.label(body(t(Key::PairingDescription)));
        if model.pairing.is_none() {
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(16.0);
        } else {
            ui.add_space(14.0);
        }

        if let Some(pairing) = model.pairing.clone() {
            let now_ms = now_unix_ms();
            let expired =
                model.pairing_expired || pairing_code_expired(pairing.expires_at_unix_ms, now_ms);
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
                            .size(SECONDARY_SIZE)
                            .color(INK),
                        );
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new(t(Key::PairingShowCode))
                            .family(semibold_family())
                            .size(BODY_SIZE)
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
                        .size(SECONDARY_SIZE)
                        .color(INK),
                    );
                    if let Some(source) = pairing.source.as_deref() {
                        ui.label(
                            egui::RichText::new(i18n::format(
                                Key::PairingSource,
                                &[("source", source)],
                            ))
                            .size(SECONDARY_SIZE)
                            .color(INK),
                        );
                    }
                    if let Some(seconds) =
                        pairing_code_remaining_seconds(pairing.expires_at_unix_ms, now_ms)
                    {
                        if !expired {
                            ui.label(
                                egui::RichText::new(i18n::format(
                                    Key::PairingCountdown,
                                    &[("seconds", &seconds.to_string())],
                                ))
                                .size(SECONDARY_SIZE)
                                .color(INK),
                            );
                        }
                    }
                    if pairing.single_use {
                        ui.label(
                            egui::RichText::new(t(Key::PairingSingleUse))
                                .size(SECONDARY_SIZE)
                                .color(INK),
                        );
                    }
                });
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(14.0);
            if expired {
                Self::pairing_expired_controls(ui, model, actions);
            } else {
                ui.horizontal_wrapped(|ui| {
                    if Self::secondary_button(ui, t(Key::CommonCancel), 100.0).clicked() {
                        let _ = actions.send(Action::Cancel);
                    }
                    ui.spinner();
                    ui.label(secondary(t(Key::PairingWaiting)));
                });
            }
        } else if model.pairing_expired {
            ui.add_space(14.0);
            Self::pair_map(ui);
            ui.add_space(14.0);
            Self::pairing_expired_controls(ui, model, actions);
        } else {
            if Self::primary_button(ui, t(Key::PairingShowCodeHere), 205.0).clicked() {
                let _ = actions.send(Action::StartPairing);
            }
            if model.busy {
                ui.spinner();
            }
            ui.add_space(18.0);
            ui.label(semibold(t(Key::PairingConnectOther), 15.0));
            ui.add_space(8.0);
            let mut scan_requested = false;
            if Self::secondary_button(ui, t(Key::PairingScanLan), 104.0).clicked() {
                scan_requested = true;
                let _ = actions.send(Action::Discover);
            }
            if model.discovery_busy {
                ui.spinner();
                ui.label(secondary(t(Key::PairingSearching)));
            } else if !scan_requested
                && pairing_discovery_empty(
                    model.discovery_busy,
                    model.discovery_completed,
                    model.discovered.len(),
                )
            {
                ui.label(secondary(t(Key::PairingDiscoveryEmpty)));
                ui.add_space(6.0);
                let address_focus_id = egui::Id::new("pairing-manual-address-focus");
                if Self::secondary_button(ui, t(Key::PairingEnterManually), 180.0).clicked() {
                    ui.memory_mut(|memory| {
                        memory.data.insert_temp(address_focus_id, true);
                    });
                }
                ui.add_space(8.0);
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
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut model.address)
                            .id(egui::Id::new("pairing-manual-address"))
                            .hint_text(egui::RichText::new("host:7382").color(MUTED))
                            .frame(false)
                            .desired_width(f32::INFINITY),
                    );
                    let focus_id = egui::Id::new("pairing-manual-address-focus");
                    if ui.memory(|memory| memory.data.get_temp::<bool>(focus_id).unwrap_or(false)) {
                        ui.memory_mut(|memory| {
                            memory.data.remove::<bool>(focus_id);
                        });
                        response.request_focus();
                        response.scroll_to_me(Some(egui::Align::Center));
                    }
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
                let requirement = pairing_requirement(&model.address, &model.code, model.busy);
                let ready = requirement.is_none();
                if AgentApp::primary_button_enabled(ui, t(Key::PairingPair), 92.0, ready).clicked()
                {
                    let _ = actions.send(Action::Submit {
                        address: model.address.trim().to_owned(),
                        code: model.code.clone(),
                    });
                }
                if let Some(requirement) = requirement {
                    ui.label(secondary(t(pairing_requirement_key(requirement))));
                }
                if Self::ghost_button(ui, t(Key::CommonCancel)).clicked() {
                    let _ = actions.send(Action::Cancel);
                }
                if model.busy {
                    ui.spinner();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_requirement_reports_the_missing_input() {
        assert_eq!(
            pairing_requirement("", "12345678", false),
            Some(PairingRequirement::Address)
        );
        assert_eq!(
            pairing_requirement("host:7382", "", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:7382", "1234", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:7382", "1234567a", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:7382", "12345678", true),
            Some(PairingRequirement::Busy)
        );
        assert_eq!(pairing_requirement("host:7382", "12345678", false), None);
        assert_eq!(
            pairing_requirement_key(PairingRequirement::Address),
            Key::PairingNeedAddress
        );
        assert_eq!(
            pairing_requirement_key(PairingRequirement::Code),
            Key::PairingNeedCode
        );
        assert_eq!(
            pairing_requirement_key(PairingRequirement::Busy),
            Key::PairingBusy
        );
    }

    #[test]
    fn pairing_expiry_helpers_cover_countdown_and_expired_code() {
        assert!(!pairing_code_expired(None, 1_000));
        assert!(!pairing_code_expired(Some(1_001), 1_000));
        assert!(pairing_code_expired(Some(1_000), 1_000));
        assert!(pairing_code_expired(Some(999), 1_000));
        assert_eq!(pairing_code_remaining_seconds(None, 1_000), None);
        assert_eq!(pairing_code_remaining_seconds(Some(3_500), 1_000), Some(2));
        assert_eq!(pairing_code_remaining_seconds(Some(500), 1_000), Some(0));
    }

    #[test]
    fn pairing_discovery_empty_only_after_finished_zero_result() {
        assert!(!pairing_discovery_empty(false, false, 0));
        assert!(!pairing_discovery_empty(true, true, 0));
        assert!(!pairing_discovery_empty(false, true, 1));
        assert!(pairing_discovery_empty(false, true, 0));
    }
}
