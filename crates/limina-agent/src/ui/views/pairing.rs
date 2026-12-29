use std::time::{Duration, SystemTime, UNIX_EPOCH};

use limina_proto::pairing_input::normalize_pairing_code;
use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, DeviceDirectory, Model, PAIRING_CODE_TTL_MS, PairingMode, PairingStage, grouped_code,
    normalize_pairing_address, pairing_peer_address, peer_hex,
};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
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
    } else if normalize_pairing_code(code).is_none() {
        Some(PairingRequirement::Code)
    } else if busy {
        Some(PairingRequirement::Busy)
    } else {
        None
    }
}

fn clean_pairing_code_draft(raw: &str) -> String {
    let mut digits = String::with_capacity(8);
    for ch in raw.chars() {
        if digits.len() == 8 {
            break;
        }
        let digit = match ch {
            '\u{FF10}'..='\u{FF19}' => char::from_digit(ch as u32 - 0xFF10, 10),
            '0'..='9' => Some(ch),
            _ => None,
        };
        if let Some(digit) = digit {
            digits.push(digit);
        }
    }
    digits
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
    expires_at_unix_ms.map(|expires| expires.saturating_sub(now_ms).div_ceil(1000))
}

pub(crate) fn pairing_code_progress(expires_at_unix_ms: Option<u64>, now_ms: u64) -> Option<f32> {
    let expires = expires_at_unix_ms?;
    let remaining =
        expires.saturating_sub(now_ms).min(PAIRING_CODE_TTL_MS) as f32 / PAIRING_CODE_TTL_MS as f32;
    Some(remaining.clamp(0.0, 1.0))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn local_active_network(model: &Model) -> Option<(String, String)> {
    let status = &model.server.status;
    let id = status
        .active_network
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .or_else(|| {
            status
                .networks
                .iter()
                .find(|network| network.active && !network.closed)
                .map(|network| network.id.as_str())
        })?;
    let network = status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(id) && !network.closed)?;
    Some((
        id.to_owned(),
        i18n::display_network_name(&network.name).to_owned(),
    ))
}

fn network_name_for_id(model: &Model, id: &str, announced: Option<&str>) -> String {
    if let Some(name) = announced.filter(|name| !name.trim().is_empty()) {
        return i18n::display_network_name(name).to_owned();
    }
    model
        .server
        .status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(id))
        .map(|network| i18n::display_network_name(&network.name).to_owned())
        .unwrap_or_else(|| t(Key::PairingExistingNetwork).to_owned())
}

fn selected_discovered(model: &Model) -> Option<&limina_discovery::Discovered> {
    let Ok(address) = normalize_pairing_address(&model.address) else {
        return None;
    };
    model
        .discovered
        .iter()
        .find(|peer| pairing_peer_address(peer) == address)
}

fn remote_network_name(model: &Model, peer: &limina_discovery::Discovered) -> Option<String> {
    let id = peer
        .announcement
        .network_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())?;
    Some(network_name_for_id(
        model,
        id,
        peer.announcement.network_name.as_deref(),
    ))
}

fn device_network_label(model: &Model, peer: &limina_discovery::Discovered) -> String {
    remote_network_name(model, peer).unwrap_or_else(|| t(Key::PairingNewNetwork).to_owned())
}

enum TargetDisplay {
    Existing {
        name: String,
        current: Option<String>,
    },
    New,
}

fn selected_target_display(model: &Model) -> Option<TargetDisplay> {
    let selected = selected_discovered(model)?;
    if let Some(id) = selected
        .announcement
        .network_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    {
        let name = network_name_for_id(model, id, selected.announcement.network_name.as_deref());
        let current = local_active_network(model)
            .filter(|(local_id, _)| !local_id.eq_ignore_ascii_case(id))
            .map(|(_, name)| name);
        return Some(TargetDisplay::Existing { name, current });
    }
    if let Some((_, name)) = local_active_network(model) {
        return Some(TargetDisplay::Existing {
            name,
            current: None,
        });
    }
    Some(TargetDisplay::New)
}

fn invite_context(model: &Model) -> (String, bool) {
    if let Some(pairing) = &model.pairing {
        if let Some(id) = pairing
            .network_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            let name = network_name_for_id(model, id, pairing.network_name.as_deref());
            return (
                i18n::format(Key::PairingInviteTitle, &[("network", &name)]),
                false,
            );
        }
        return (t(Key::PairingWaitTitle).to_owned(), true);
    }
    if let Some((_, name)) = local_active_network(model) {
        return (
            i18n::format(Key::PairingInviteTitle, &[("network", &name)]),
            false,
        );
    }
    (t(Key::PairingWaitTitle).to_owned(), true)
}

fn draw_progress_bar(ui: &mut egui::Ui, progress: f32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 8.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, RECT_RADIUS, canvas());
    let filled = egui::Rect::from_min_size(
        rect.min,
        egui::vec2(rect.width() * progress.clamp(0.0, 1.0), rect.height()),
    );
    painter.rect_filled(filled, RECT_RADIUS, accent());
    painter.rect_stroke(
        rect,
        RECT_RADIUS,
        egui::Stroke::new(1.0_f32, border()),
        egui::StrokeKind::Inside,
    );
}

impl AgentApp {
    fn pairing_back(ui: &mut egui::Ui, actions: &UnboundedSender<Action>) {
        AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
            if Self::standard_button(ui, icons::with_text(Glyph::ArrowLeft, t(Key::CommonBack)))
                .clicked()
            {
                let _ = actions.send(Action::PairingBack);
            }
        });
    }

    pub(crate) fn pairing_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        let mode = if model.pairing.is_some() && model.pairing_mode == PairingMode::Choose {
            PairingMode::ShowCode
        } else {
            model.pairing_mode
        };
        match mode {
            PairingMode::Choose => Self::pairing_choose_view(ui, model, actions),
            PairingMode::ShowCode => Self::pairing_show_code_view(ui, model, actions),
            PairingMode::JoinDevice => Self::pairing_join_view(ui, model, actions),
        }
    }

    fn pairing_choose_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(SPACE_5);
        Self::pairing_back(ui, actions);
        ui.add_space(SPACE_4);
        ui.label(type_text(TypeRole::PageTitle, t(Key::PairingTitle)));
        ui.add_space(SPACE_2);
        prose(ui, TypeRole::Body, t(Key::PairingDescription));
        if model.public_network {
            ui.add_space(SPACE_3);
            AgentApp::public_network_warning(ui, model, actions);
        }
        ui.add_space(SPACE_5);
        if Self::primary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Monitor, t(Key::PairingShowCodeHere)),
            ControlWidth::Fill,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::StartPairing);
        }
        ui.add_space(SPACE_2);
        if Self::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Add, t(Key::PairingPairDevice)),
            ControlWidth::Fill,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::Discover);
        }
    }

    fn pairing_show_code_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        ui.add_space(SPACE_5);
        Self::pairing_back(ui, actions);
        ui.add_space(SPACE_4);
        let (title, new_network) = invite_context(model);
        ui.label(type_text(TypeRole::PageTitle, &title));
        if new_network {
            ui.add_space(SPACE_2);
            prose(ui, TypeRole::Body, t(Key::PairingNewNetworkHint));
        }
        if model.public_network {
            ui.add_space(SPACE_3);
            AgentApp::public_network_warning(ui, model, actions);
        }
        ui.add_space(SPACE_4);

        let mut expired_state = model.pairing_expired;
        if let Some(pairing) = model.pairing.clone() {
            let now_ms = now_unix_ms();
            let expired =
                model.pairing_expired || pairing_code_expired(pairing.expires_at_unix_ms, now_ms);
            expired_state = expired;
            if expired {
                card_frame()
                    .stroke(egui::Stroke::new(1.0_f32, error_tone()))
                    .inner_margin(egui::Margin::same(SPACE_6 as i8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            type_text(TypeRole::Body, t(Key::PairingCodeExpired))
                                .color(error_tone()),
                        );
                    });
            } else {
                egui::Frame::new()
                    .fill(accent())
                    .corner_radius(CORNER_RADIUS)
                    .inner_margin(egui::Margin::same(SPACE_6 as i8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            egui::RichText::new(t(Key::PairingShowCode))
                                .family(semibold_family())
                                .size(BODY_SIZE)
                                .color(on_accent()),
                        );
                        ui.add_space(SPACE_2);
                        ui.scope(|ui| {
                            ui.style_mut().interaction.selectable_labels = true;
                            ui.add(
                                egui::Label::new(
                                    type_text(TypeRole::HeroCode, grouped_code(&pairing.code))
                                        .color(on_accent()),
                                )
                                .selectable(true),
                            );
                        });
                        ui.add_space(SPACE_2);
                        if let Some(progress) =
                            pairing_code_progress(pairing.expires_at_unix_ms, now_ms)
                        {
                            draw_progress_bar(ui, progress);
                            ui.add_space(SPACE_1);
                        }
                        if let Some(seconds) =
                            pairing_code_remaining_seconds(pairing.expires_at_unix_ms, now_ms)
                        {
                            ui.label(
                                egui::RichText::new(i18n::format(
                                    Key::PairingCountdown,
                                    &[("seconds", &seconds.to_string())],
                                ))
                                .size(SECONDARY_SIZE)
                                .color(on_accent()),
                            );
                        }
                        ui.add_space(SPACE_2);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(t(Key::PairingWaiting))
                                    .size(BODY_SIZE)
                                    .color(on_accent()),
                            );
                        });
                    });
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        } else if model.busy || model.pairing_start_pending {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(body(t(Key::PairingWaiting)));
            });
        } else {
            expired_state = true;
        }

        ui.add_space(SPACE_4);
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            let width = ControlWidth::Wide;
            let clicked = if expired_state {
                Self::primary_button_width_enabled(
                    ui,
                    icons::with_text(Glyph::Refresh, t(Key::PairingRegenerate)),
                    width,
                    !model.busy,
                )
                .clicked()
            } else {
                Self::secondary_button_width_enabled(
                    ui,
                    icons::with_text(Glyph::Refresh, t(Key::PairingRegenerate)),
                    width,
                    !model.busy,
                )
                .clicked()
            };
            if clicked {
                let _ = actions.send(Action::StartPairing);
            }
            if model.busy {
                ui.spinner();
            }
        });
        if !model.busy {
            ui.add_space(SPACE_3);
            if Self::ghost_button(
                ui,
                icons::with_text(Glyph::ArrowRight, t(Key::PairingEnterCodeLink)),
            )
            .clicked()
            {
                let _ = actions.send(Action::Discover);
            }
        }
    }

    fn pairing_join_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
        ui.add_space(SPACE_5);
        Self::pairing_back(ui, actions);
        ui.add_space(SPACE_4);
        ui.label(type_text(TypeRole::PageTitle, t(Key::PairingPairDevice)));
        ui.add_space(SPACE_2);
        prose(ui, TypeRole::Body, t(Key::PairingDeviceDescription));
        if model.public_network {
            ui.add_space(SPACE_3);
            AgentApp::public_network_warning(ui, model, actions);
        }
        ui.add_space(SPACE_4);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(secondary(t(Key::PairingSearching)));
        });
        ui.add_space(SPACE_2);

        if model.discovered.is_empty() {
            if model.discovery_completed {
                ui.label(secondary(t(Key::PairingNoDevices)));
            }
        } else {
            let names = DeviceDirectory::from_discovered(&model.discovered);
            let selected_address = normalize_pairing_address(&model.address).unwrap_or_default();
            let mut chosen = None;
            for peer in &model.discovered {
                let device = names.label(&peer_hex(peer.announcement.peer_id));
                let network = device_network_label(model, peer);
                let label = i18n::format(
                    Key::PairingDeviceCard,
                    &[("device", &device), ("network", &network)],
                );
                let address = pairing_peer_address(peer);
                let selected = address == selected_address;
                let clicked = Self::list_button(ui, label, selected).clicked();
                if clicked && !model.busy {
                    chosen = Some(address);
                }
            }
            if let Some(address) = chosen {
                model.address = address;
                model.pairing_auto_address = None;
                model.error = None;
            }
        }

        if let Some(target) = selected_target_display(model) {
            ui.add_space(SPACE_3);
            match target {
                TargetDisplay::Existing { name, current } => {
                    ui.label(semibold(
                        i18n::format(Key::PairingTargetExisting, &[("network", &name)]),
                        BODY_SIZE,
                    ));
                    if let Some(current) = current {
                        ui.label(secondary(i18n::format(
                            Key::PairingTargetSwitch,
                            &[("network", &name), ("current", &current)],
                        )));
                    }
                }
                TargetDisplay::New => {
                    ui.label(semibold(t(Key::PairingTargetNew), BODY_SIZE));
                }
            }
        }

        ui.add_space(SPACE_4);
        ui.label(label(t(Key::PairingCode)));
        ui.add_space(SPACE_1);
        let code_width = ui.available_width();
        let mut code_draft = grouped_code(&model.code);
        let response = AgentApp::styled_input(
            ui,
            egui::Id::new("pairing-code-input"),
            &mut code_draft,
            code_width,
            Some("1234 5678"),
            Some(TypeRole::Mono.font_id()),
            32,
        );
        if response.changed() {
            model.code = clean_pairing_code_draft(&code_draft);
        }
        ui.add_space(SPACE_3);
        let address_result = normalize_pairing_address(&model.address);
        let normalized_address = address_result.as_deref().unwrap_or_default();
        let requirement = pairing_requirement(normalized_address, &model.code, model.busy);
        let ready = requirement.is_none();
        let stage_key = match model.pairing_stage {
            PairingStage::Verifying => Some(Key::PairingStageVerifying),
            PairingStage::Syncing => Some(Key::PairingStageSyncing),
            PairingStage::Connecting => Some(Key::PairingStageConnecting),
            PairingStage::None => model.busy.then_some(Key::PairingStageConnecting),
        };
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            if Self::primary_button_width_enabled(
                ui,
                icons::with_text(Glyph::ArrowRight, t(Key::PairingConnect)),
                ControlWidth::Wide,
                ready,
            )
            .clicked()
                && let Ok(address) = &address_result
                && let Some(code) = normalize_pairing_code(&model.code)
            {
                model.address = address.clone();
                model.pairing_auto_address = None;
                model.code = code.clone();
                let _ = actions.send(Action::Submit {
                    address: address.clone(),
                    code,
                });
            }
            if model.busy {
                if Self::secondary_button_width_enabled(
                    ui,
                    icons::with_text(Glyph::Close, t(Key::CommonCancel)),
                    ControlWidth::Wide,
                    true,
                )
                .clicked()
                {
                    let _ = actions.send(Action::PairingBack);
                }
                ui.spinner();
            }
        });
        if let Some(stage_key) = stage_key {
            ui.add_space(SPACE_1);
            ui.label(secondary(t(stage_key)));
        }
        if let Some(requirement) = requirement {
            ui.add_space(SPACE_1);
            let message = if requirement == PairingRequirement::Address
                && address_result.is_err()
                && !model.address.trim().is_empty()
            {
                i18n::format(
                    Key::ErrorCodePairingInvalidAddress,
                    &[("address", model.address.trim())],
                )
            } else {
                t(pairing_requirement_key(requirement)).to_owned()
            };
            ui.label(secondary(message));
        }

        ui.add_space(SPACE_4);
        egui::CollapsingHeader::new(semibold(t(Key::PairingManualConnect), BODY_SIZE))
            .icon(icons::collapsing_icon)
            .default_open(false)
            .show(ui, |ui| {
                ui.label(label(t(Key::PairingAddress)));
                ui.add_space(SPACE_1);
                let address_width = ui.available_width();
                let response = AgentApp::styled_input(
                    ui,
                    egui::Id::new("pairing-manual-address"),
                    &mut model.address,
                    address_width,
                    Some(t(Key::PairingAddressPlaceholder)),
                    None,
                    128,
                );
                if response.changed() {
                    model.pairing_auto_address = None;
                }
                ui.label(secondary(t(Key::PairingManualAddressHint)));
            });
        if !model.busy {
            ui.add_space(SPACE_3);
            if Self::ghost_button(
                ui,
                icons::with_text(Glyph::Monitor, t(Key::PairingShowCodeHere)),
            )
            .clicked()
            {
                let _ = actions.send(Action::StartPairing);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ServerState, update_pairing_discovered};
    use limina_discovery::{Announcement, Discovered};
    use limina_ipc::{NetworkView, PairingInfo};
    use limina_proto::PeerId;

    fn collect_texts(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => {
                texts.push(icons::strip_label(text.galley.text()).to_owned());
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_texts(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn pairing_frame_to(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        AgentApp::pairing_view(ui, model, actions);
                    });
                });
            },
        )
    }

    fn pairing_frame(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel();
        pairing_frame_to(ctx, screen, model, &actions, events)
    }

    fn collect_text_centers(shape: &egui::Shape, texts: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                icons::strip_label(text.galley.text()).to_owned(),
                text.pos + text.galley.size() / 2.0,
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_centers(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn collect_text_rects(shape: &egui::Shape, texts: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => {
                let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                texts.push((text.galley.text().to_owned(), rect));
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_text_rects(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn click_text(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        needle: &str,
    ) {
        let output = pairing_frame_to(ctx, screen, model, actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let pos = centers
            .iter()
            .filter(|(text, _)| text == needle)
            .map(|(_, pos)| *pos)
            .next()
            .unwrap_or_else(|| panic!("missing control {needle:?}"));
        let modifiers = egui::Modifiers::default();
        for event in [
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            },
        ] {
            let _ = pairing_frame_to(ctx, screen, model, actions, vec![event]);
        }
    }

    fn render_pairing(model: &mut Model) -> Vec<String> {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = pairing_frame(&ctx, screen, model, Vec::new());
            texts.clear();
            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
        }
        texts
    }

    fn pairing_peer(
        byte: u8,
        name: &str,
        network: Option<(&str, &str)>,
        pairing_active: bool,
    ) -> Discovered {
        let mut announcement = Announcement::node(PeerId([byte; 16]), name, 29381)
            .with_pair_port(29382)
            .with_network(
                network.map(|(id, _)| id.to_owned()),
                network.map(|(_, name)| name.to_owned()),
            );
        announcement.pairing_active = pairing_active;
        announcement.pairing_session_id = pairing_active.then(|| format!("{:032x}", byte as u64));
        announcement.pairing_expires_in_secs = Some(60);
        Discovered {
            announcement,
            address: std::net::SocketAddr::from(([192, 0, 2, 10], 29381)),
        }
    }

    fn office_model() -> Model {
        Model {
            server: ServerState {
                status: limina_ipc::Status {
                    active_network: Some("net-office".to_owned()),
                    networks: vec![NetworkView {
                        id: "net-office".to_owned(),
                        name: "Office".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn pairing_requirement_reports_the_missing_input() {
        assert_eq!(
            pairing_requirement("", "12345678", false),
            Some(PairingRequirement::Address)
        );
        assert_eq!(
            pairing_requirement("host:29382", "", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:29382", "1234", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:29382", "1234567a", false),
            Some(PairingRequirement::Code)
        );
        assert_eq!(
            pairing_requirement("host:29382", "12345678", true),
            Some(PairingRequirement::Busy)
        );
        assert_eq!(pairing_requirement("host:29382", "12345678", false), None);
        assert_eq!(pairing_requirement("host:29382", "1234 5678", false), None);
        assert_eq!(
            pairing_requirement("host:29382", "１２３４　５６７８", false),
            None
        );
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
        assert_eq!(pairing_code_remaining_seconds(Some(3_500), 1_000), Some(3));
        assert_eq!(pairing_code_remaining_seconds(Some(500), 1_000), Some(0));
        assert_eq!(pairing_code_progress(None, 1_000), None);
        assert_eq!(
            pairing_code_progress(Some(1_000 + PAIRING_CODE_TTL_MS), 1_000),
            Some(1.0)
        );
        assert_eq!(
            pairing_code_progress(Some(1_000 + PAIRING_CODE_TTL_MS / 2), 1_000),
            Some(0.5)
        );
        assert_eq!(pairing_code_progress(Some(500), 1_000), Some(0.0));
    }

    #[test]
    fn choose_page_offers_both_split_pairing_paths() {
        let mut model = Model {
            pairing_mode: PairingMode::Choose,
            ..Default::default()
        };
        let texts = render_pairing(&mut model);
        for key in [Key::PairingShowCodeHere, Key::PairingPairDevice] {
            let choices = [
                i18n::text(i18n::Lang::En, key),
                i18n::text(i18n::Lang::Zh, key),
            ];
            assert!(
                texts.iter().any(|text| choices.contains(&text.as_str())),
                "missing chooser action for {key:?}: {texts:?}"
            );
        }
    }

    #[test]
    fn show_code_page_names_target_network_and_shows_countdown() {
        let mut model = office_model();
        model.pairing_mode = PairingMode::ShowCode;
        model.pairing = Some(PairingInfo {
            code: "12345678".to_owned(),
            address: "0.0.0.0:29382".to_owned(),
            network_id: Some("net-office".to_owned()),
            network_name: Some("Office".to_owned()),
            expires_at_unix_ms: Some(now_unix_ms() + 90_000),
            source: None,
            single_use: true,
        });
        let texts = render_pairing(&mut model);
        assert!(texts.iter().any(|text| text.contains("Office")));
        assert!(texts.iter().any(|text| text == "1234 5678"));
        let regenerate = [
            i18n::text(i18n::Lang::En, Key::PairingRegenerate),
            i18n::text(i18n::Lang::Zh, Key::PairingRegenerate),
        ];
        assert!(texts.iter().any(|text| regenerate.contains(&text.as_str())));
        assert!(
            !texts.iter().any(|text| text.contains("0.0.0.0:29382")),
            "show-code page should not expose the listening address: {texts:?}"
        );
    }

    #[test]
    fn show_code_page_distinguishes_new_network_context() {
        let mut model = Model {
            pairing_mode: PairingMode::ShowCode,
            busy: true,
            pairing_start_pending: true,
            ..Default::default()
        };
        let texts = render_pairing(&mut model);
        let wait = [
            i18n::text(i18n::Lang::En, Key::PairingWaitTitle),
            i18n::text(i18n::Lang::Zh, Key::PairingWaitTitle),
        ];
        let hint = [
            i18n::text(i18n::Lang::En, Key::PairingNewNetworkHint),
            i18n::text(i18n::Lang::Zh, Key::PairingNewNetworkHint),
        ];
        assert!(texts.iter().any(|text| wait.contains(&text.as_str())));
        assert!(texts.iter().any(|text| hint.contains(&text.as_str())));
    }

    #[test]
    fn join_page_lists_device_and_network_without_address_and_warns_on_switch() {
        let mut model = office_model();
        model.server.status.active_network = Some("net-home".to_owned());
        model.server.status.networks.push(NetworkView {
            id: "net-home".to_owned(),
            name: "Home".to_owned(),
            active: false,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: None,
        });
        model.server.status.networks.iter_mut().for_each(|network| {
            network.active = network.id == "net-home";
        });
        model.server.status.active_network = Some("net-home".to_owned());
        model.pairing_mode = PairingMode::JoinDevice;
        model.discovered = vec![
            pairing_peer(3, "ThinkPad", Some(("net-office", "Office")), true),
            pairing_peer(4, "Hidden", Some(("net-office", "Office")), false),
        ];
        let discovered = model.discovered.clone();
        update_pairing_discovered(&mut model, discovered);
        let texts = render_pairing(&mut model);
        assert!(texts.iter().any(|text| text == "ThinkPad · Office"));
        assert!(
            !texts.iter().any(|text| text.contains("192.0.2.10")),
            "device cards should hide IP addresses by default: {texts:?}"
        );
        let target = [
            i18n::text(i18n::Lang::En, Key::PairingManualConnect),
            i18n::text(i18n::Lang::Zh, Key::PairingManualConnect),
        ];
        assert!(texts.iter().any(|text| target.contains(&text.as_str())));
        assert!(
            texts.iter().any(|text| text.contains("Office")),
            "target network should be visible for the selected device: {texts:?}"
        );
        assert!(texts.iter().any(|text| text.contains("Home")));
    }

    #[test]
    fn join_page_distinguishes_new_network_target() {
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            ..Default::default()
        };
        let discovered = vec![pairing_peer(3, "FreshB", None, true)];
        update_pairing_discovered(&mut model, discovered);
        let texts = render_pairing(&mut model);
        let new_network = [
            i18n::text(i18n::Lang::En, Key::PairingNewNetwork),
            i18n::text(i18n::Lang::Zh, Key::PairingNewNetwork),
        ];
        let target_new = [
            i18n::text(i18n::Lang::En, Key::PairingTargetNew),
            i18n::text(i18n::Lang::Zh, Key::PairingTargetNew),
        ];
        assert!(
            texts.iter().any(|text| text.starts_with("FreshB · ")
                && new_network.iter().any(|net| text.contains(net))),
            "device card should name the new network: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| target_new.contains(&text.as_str())),
            "join page should announce new network creation: {texts:?}"
        );
    }

    #[test]
    fn join_page_selected_device_checkmark_does_not_overlap_device_name() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            ..Default::default()
        };
        let discovered = vec![pairing_peer(
            3,
            "ThinkPad",
            Some(("net-office", "Office")),
            true,
        )];
        update_pairing_discovered(&mut model, discovered);
        assert!(
            !model.address.is_empty(),
            "unique device should be selected"
        );

        let mut output = None;
        for _ in 0..2 {
            output = Some(pairing_frame(&ctx, screen, &mut model, Vec::new()));
        }
        let output = output.expect("pairing frame");
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_rects(&clipped.shape, &mut texts);
        }
        let check = texts
            .iter()
            .find(|(text, _)| text == Glyph::Check.ch())
            .expect("selected device checkmark missing");
        let device = texts
            .iter()
            .find(|(text, _)| text.contains("ThinkPad"))
            .expect("selected device name missing");
        assert!(
            !check.1.intersects(device.1),
            "device checkmark {:?} overlaps device name {:?}",
            check,
            device
        );
    }

    #[test]
    fn join_page_auto_selects_unique_device_and_submits_without_address() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            ..Default::default()
        };
        let discovered = vec![pairing_peer(
            3,
            "ThinkPad",
            Some(("net-office", "Office")),
            true,
        )];
        update_pairing_discovered(&mut model, discovered);
        assert_eq!(model.address, "192.0.2.10:29382");

        let _ = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        let output = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let hint_pos = centers
            .iter()
            .filter(|(text, _)| text == "1234 5678")
            .map(|(_, pos)| *pos)
            .next()
            .expect("code input hint missing");
        let modifiers = egui::Modifiers::default();
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(hint_pos)],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: hint_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: hint_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::Text("02218588".to_owned())],
        );
        let output = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|text| text == "0221 8588"),
            "code input did not receive grouped text: {texts:?}"
        );

        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let connect = [
            i18n::text(i18n::Lang::En, Key::PairingConnect),
            i18n::text(i18n::Lang::Zh, Key::PairingConnect),
        ];
        let connect_pos = centers
            .iter()
            .filter(|(text, _)| connect.contains(&text.as_str()))
            .map(|(_, pos)| *pos)
            .next()
            .expect("Connect button missing");
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(connect_pos)],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: connect_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos: connect_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        let action = received
            .try_recv()
            .expect("Connect button should dispatch an action");
        assert!(matches!(
            action,
            Action::Submit { ref address, ref code }
                if address == "192.0.2.10:29382" && code == "02218588"
        ));
    }

    #[test]
    fn join_page_accepts_long_delimited_and_fullwidth_code_paste() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            address: "limina://192.0.2.10:29382/".to_owned(),
            ..Default::default()
        };
        let _ = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        click_text(&ctx, screen, &mut model, &actions, "1234 5678");
        let pasted = "１ ２ ３ ４ - ５ ６ ７ ８";
        assert!(pasted.chars().count() > 12);
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::Text(pasted.to_owned())],
        );
        assert_eq!(model.code, "12345678");
        let output = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|text| text == "1234 5678"),
            "code field should display grouped digits: {texts:?}"
        );
        click_text(&ctx, screen, &mut model, &actions, t(Key::PairingConnect));
        let action = received.try_recv().expect("Connect should dispatch Submit");
        assert!(matches!(
            action,
            Action::Submit { ref address, ref code }
                if address == "192.0.2.10:29382" && code == "12345678"
        ));
        assert_eq!(model.address, "192.0.2.10:29382");
    }

    #[test]
    fn join_page_rejects_invalid_address_before_submit() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            address: "192.0.2.10:70000".to_owned(),
            code: "1234-5678".to_owned(),
            ..Default::default()
        };
        let _ = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        click_text(&ctx, screen, &mut model, &actions, t(Key::PairingConnect));
        assert!(received.try_recv().is_err());
        assert_eq!(model.address, "192.0.2.10:70000");
        let expected = i18n::format(
            Key::ErrorCodePairingInvalidAddress,
            &[("address", "192.0.2.10:70000")],
        );
        let texts = render_pairing(&mut model);
        assert!(
            texts.iter().any(|text| text == &expected),
            "invalid address message missing: {texts:?}"
        );
    }

    #[test]
    fn join_page_shows_connect_stages_and_cancels_with_pairing_back() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1100.0));
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            pairing_mode: PairingMode::JoinDevice,
            busy: true,
            address: "192.0.2.20:29382".to_owned(),
            code: "12345678".to_owned(),
            ..Default::default()
        };
        for (stage, key) in [
            (PairingStage::Connecting, Key::PairingStageConnecting),
            (PairingStage::Verifying, Key::PairingStageVerifying),
            (PairingStage::Syncing, Key::PairingStageSyncing),
        ] {
            model.pairing_stage = stage;
            let mut output = None;
            for _ in 0..2 {
                output = Some(pairing_frame_to(
                    &ctx,
                    screen,
                    &mut model,
                    &actions,
                    Vec::new(),
                ));
            }
            let mut texts = Vec::new();
            for clipped in &output.expect("pairing frame").shapes {
                collect_texts(&clipped.shape, &mut texts);
            }
            assert!(
                texts.iter().any(|text| text == t(key)),
                "missing stage {}: {texts:?}",
                t(key)
            );
            assert!(
                texts.iter().any(|text| text == t(Key::CommonCancel)),
                "cancel control missing while busy: {texts:?}"
            );
        }
        let output = pairing_frame_to(&ctx, screen, &mut model, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let cancel = t(Key::CommonCancel);
        let pos = centers
            .iter()
            .filter(|(text, _)| text == cancel)
            .map(|(_, pos)| *pos)
            .next()
            .expect("Cancel control missing");
        let modifiers = egui::Modifiers::default();
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(pos)],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        let _ = pairing_frame_to(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        );
        assert!(
            received
                .try_recv()
                .is_ok_and(|action| matches!(action, Action::PairingBack)),
            "Cancel during connect should send PairingBack"
        );
    }
}
