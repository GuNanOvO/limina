use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, CalibrationDrag, CalibrationSeamDraft, CalibrationUi, ConfirmKind, DeviceDirectory,
    Model, OverlayRestore, RemoteCalibration, action_enabled, editable_network_name,
    local_input_missing, normalized_network_name, topology_edit_action,
};

pub(crate) use crate::model::peer_hex;

use super::super::AgentApp;
use super::super::canvas::{
    CanvasEpoch, CanvasResetTarget, canvas_shapes, side_aligned_position,
    topology_canvas_with_reset,
};
use super::super::icons::{self, Glyph};
use super::super::modals::danger_button;
use super::super::theme::*;
use super::status::{device_name_control, peer_error_label, pending_indicator};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutErrorCode {
    Outdated,
    ScreenMissing,
    EdgeConflict,
    TooManyDevices,
    NameInvalid,
    DeviceDuplicate,
    DeviceMissing,
    SelfEdge,
    SideDuplicate,
    ConnectionInvalid,
}

impl LayoutErrorCode {
    fn from_error(error: &limina_layout::LayoutError) -> Self {
        use limina_layout::LayoutError as Error;
        match error {
            Error::StaleRevision | Error::RevisionOverflow | Error::TopologyRevisionOverflow => {
                Self::Outdated
            }
            Error::DuplicateOutput(_) | Error::UnknownOutput(_) => Self::ScreenMissing,
            Error::DuplicateEdge { .. } => Self::EdgeConflict,
            Error::TooManyNodes => Self::TooManyDevices,
            Error::EmptyNodeName | Error::NodeNameTooLong => Self::NameInvalid,
            Error::DuplicateNode(_) => Self::DeviceDuplicate,
            Error::UnknownNode(_) => Self::DeviceMissing,
            Error::SelfEdge(_) => Self::SelfEdge,
            Error::DuplicateSide(_, _) => Self::SideDuplicate,
            Error::MissingReciprocal(_, _)
            | Error::DuplicateNeighbour(_, _)
            | Error::InvalidCalibration => Self::ConnectionInvalid,
        }
    }

    const fn as_code(self) -> &'static str {
        match self {
            Self::Outdated => "layout_outdated",
            Self::ScreenMissing => "layout_screen_missing",
            Self::EdgeConflict => "layout_edge_conflict",
            Self::TooManyDevices => "layout_too_many_devices",
            Self::NameInvalid => "layout_name_invalid",
            Self::DeviceDuplicate => "layout_device_duplicate",
            Self::DeviceMissing => "layout_device_missing",
            Self::SelfEdge => "layout_self_edge",
            Self::SideDuplicate => "layout_side_duplicate",
            Self::ConnectionInvalid => "layout_connection_invalid",
        }
    }
}

fn layout_error_code(error: &limina_layout::LayoutError) -> &'static str {
    LayoutErrorCode::from_error(error).as_code()
}

pub(crate) fn layout_error_message(error: &limina_layout::LayoutError) -> &'static str {
    match layout_error_code(error) {
        "layout_outdated" => t(Key::ErrorLayoutErrorOutdated),
        "layout_screen_missing" => t(Key::ErrorLayoutErrorScreenMissing),
        "layout_edge_conflict" => t(Key::ErrorLayoutErrorEdgeConflict),
        "layout_too_many_devices" => t(Key::ErrorLayoutErrorTooManyDevices),
        "layout_name_invalid" => t(Key::ErrorLayoutErrorNameInvalid),
        "layout_device_duplicate" => t(Key::ErrorLayoutErrorDeviceDuplicate),
        "layout_device_missing" => t(Key::ErrorLayoutErrorDeviceMissing),
        "layout_self_edge" => t(Key::ErrorLayoutErrorSelfEdge),
        "layout_side_duplicate" => t(Key::ErrorLayoutErrorSideDuplicate),
        _ => t(Key::ErrorLayoutErrorConnectionInvalid),
    }
}

pub(crate) fn is_single_device_network(
    nodes: &[limina_proto::TopologyNode],
    local: Option<limina_proto::PeerId>,
) -> bool {
    nodes.len() == 1 && local == Some(nodes[0].peer)
}

fn legend_entries() -> [(Key, bool); 2] {
    [
        (Key::LayoutLegendConnected, true),
        (Key::LayoutLegendUnplaced, false),
    ]
}

fn draw_legend_swatch(ui: &mut egui::Ui, solid: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(26.0, 14.0), egui::Sense::hover());
    let painter = ui.painter();
    if solid {
        let y = rect.center().y;
        painter.line_segment(
            [
                egui::pos2(rect.left() + 2.0, y),
                egui::pos2(rect.right() - 2.0, y),
            ],
            egui::Stroke::new(2.0_f32, accent()),
        );
    } else {
        let card = rect.shrink(2.0);
        let points = [
            (card.left_top(), card.right_top()),
            (card.right_top(), card.right_bottom()),
            (card.right_bottom(), card.left_bottom()),
            (card.left_bottom(), card.left_top()),
        ];
        for (start, end) in points {
            painter.add(egui::Shape::dashed_line(
                &[start, end],
                egui::Stroke::new(1.0_f32, muted_tone()),
                4.0,
                3.0,
            ));
        }
    }
}

fn layout_legend(ui: &mut egui::Ui) {
    ui.horizontal_wrapped(|ui| {
        for (key, solid) in legend_entries() {
            draw_legend_swatch(ui, solid);
            ui.add_space(5.0);
            ui.label(secondary(t(key)));
            ui.add_space(12.0);
        }
    });
}

fn copy_id_button(ui: &mut egui::Ui, id: &str) -> bool {
    let (_, rect) = ui.allocate_space(egui::vec2(24.0, 24.0));
    let response = ui.interact(
        rect,
        egui::Id::new(("copy-id-button", id)),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, t(Key::CommonCopyId))
    });
    let hovered = response.hovered() || response.has_focus();
    let border = if hovered { accent() } else { border() };
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        RECT_RADIUS,
        if hovered { accent_soft() } else { card_bg() },
    );
    painter.rect_stroke(
        rect,
        RECT_RADIUS,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(2.0),
            RECT_RADIUS,
            egui::Stroke::new(2.0_f32, focus_ring()),
            egui::StrokeKind::Inside,
        );
    }
    icons::paint(
        painter,
        rect.center(),
        Glyph::Copy,
        icons::SMALL,
        if hovered { accent_dark() } else { muted_tone() },
    );
    response.on_hover_text(t(Key::CommonCopyId)).clicked()
}

fn apply_copy_id(ctx: &egui::Context, model: &mut Model, id: &str) {
    ctx.copy_text(id.to_owned());
    model.notice = Some(t(Key::CommonCopied).to_owned());
}

fn single_device_card(
    ui: &mut egui::Ui,
    local: limina_proto::PeerId,
    connected: bool,
    copied_id: &mut Option<String>,
) {
    let full_id = peer_hex(local);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(semibold(t(Key::LayoutOnlyThisDevice), 16.0));
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(label(t(Key::CommonThisNode)));
            if copy_id_button(ui, &full_id) {
                *copied_id = Some(full_id.clone());
            }
            let status = if connected {
                t(Key::CommonOnline)
            } else {
                t(Key::CommonOffline)
            };
            ui.label(secondary(status));
        });
    });
}

fn parse_peer_id(text: &str) -> Option<limina_proto::PeerId> {
    limina_proto::parse_peer_id_hex(text)
}

/// The control shown on a device card. Only a connected remote device is a
/// valid manual target; the active outbound target offers the return action
/// instead. Another active outbound still shows the control button so the
/// daemon can explain the refusal.
fn manual_control_action(
    is_local: bool,
    connected: bool,
    outbound: Option<&str>,
    peer: &str,
) -> Option<Action> {
    if is_local || !connected {
        return None;
    }
    if outbound == Some(peer) {
        Some(Action::ReleaseTarget)
    } else {
        Some(Action::Operate(peer.to_owned()))
    }
}

fn topology_neighbour(
    topology: &limina_layout::Topology,
    from: limina_proto::PeerId,
    side: limina_proto::Side,
) -> Option<limina_proto::PeerId> {
    topology
        .edges()
        .iter()
        .find(|edge| edge.from == from && edge.side == side)
        .map(|edge| edge.to)
}

#[cfg(test)]
pub(crate) fn topology_name(
    topology: &limina_layout::Topology,
    peer: limina_proto::PeerId,
) -> String {
    let label = DeviceDirectory::from_topology(topology).label(&peer_hex(peer));
    let mut short: String = label.chars().take(24).collect();
    if label.chars().count() > 24 {
        short.push('…');
    }
    short
}

fn side_display(side: limina_proto::Side) -> Key {
    match side {
        limina_proto::Side::Left => Key::CommonSideLeft,
        limina_proto::Side::Right => Key::CommonSideRight,
        limina_proto::Side::Top => Key::CommonSideTop,
        limina_proto::Side::Bottom => Key::CommonSideBottom,
    }
}

const RENAME_REQUEST_GUARD_SECS: f64 = 0.75;

fn rename_guard_id(scope: &str, target: &str) -> egui::Id {
    egui::Id::new(("rename-request-guard", scope, target))
}

fn clear_rename_guard(ui: &egui::Ui, scope: &str, target: &str) {
    ui.ctx()
        .data_mut(|data| data.remove_temp::<(String, f64)>(rename_guard_id(scope, target)));
}

fn rename_request_allowed(
    ui: &egui::Ui,
    scope: &str,
    target: &str,
    name: &str,
    busy: bool,
    has_error: bool,
) -> bool {
    if busy {
        return false;
    }
    let id = rename_guard_id(scope, target);
    let now = ui.input(|input| input.time);
    if let Some((last_name, last_time)) = ui.ctx().data(|data| data.get_temp::<(String, f64)>(id))
        && last_name == name
        && !has_error
        && now - last_time < RENAME_REQUEST_GUARD_SECS
    {
        return false;
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(id, (name.to_owned(), now)));
    true
}
pub(crate) fn network_name_control(
    ui: &mut egui::Ui,
    model: &mut Model,
    network: &limina_ipc::NetworkView,
    actions: &UnboundedSender<Action>,
    label_key: Key,
) {
    let editing = model.draft.network_name_target.as_deref() == Some(network.id.as_str())
        && model.draft.network_name_draft.is_some();
    if editing {
        let Some(mut draft) = model.draft.network_name_draft.clone() else {
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(label(t(label_key)));
            let response = AgentApp::rename_input(
                ui,
                egui::Id::new(("network-rename-input", network.id.as_str())),
                &mut draft,
                200.0,
            );
            changed = response.changed();
            if !model.busy
                && response.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
            {
                submit = true;
            }
            if !model.busy
                && AgentApp::primary_button(
                    ui,
                    icons::with_text(Glyph::Check, t(Key::CommonSave)),
                    72.0,
                )
                .clicked()
            {
                submit = true;
            }
            if AgentApp::ghost_button(ui, icons::with_text(Glyph::Close, t(Key::CommonCancel)))
                .clicked()
            {
                cancel = true;
            }
        });
        if changed {
            model.draft.network_name_draft = Some(draft.clone());
        }
        if submit {
            match normalized_network_name(&draft) {
                Ok(name) => {
                    if rename_request_allowed(
                        ui,
                        "network",
                        &network.id,
                        &name,
                        model.busy,
                        model.error.is_some(),
                    ) {
                        model.draft.network_name_draft = Some(draft);
                        model.busy = true;
                        let _ = actions.send(Action::NetworkRename(name));
                    }
                }
                Err(error) => {
                    model.draft.network_name_draft = Some(draft);
                    model.error = Some(error);
                }
            }
        } else if cancel {
            clear_rename_guard(ui, "network", &network.id);
            model.draft.network_name_draft = None;
            model.draft.network_name_target = None;
            model.error = None;
        }
    } else {
        clear_rename_guard(ui, "network", &network.id);
        ui.horizontal_wrapped(|ui| {
            ui.label(label(t(label_key)));
            ui.label(display(i18n::display_network_name(&network.name), 18.0));
            if !model.busy && AgentApp::secondary_button(ui, t(Key::CommonRename), 86.0).clicked() {
                model.draft.network_name_draft =
                    Some(editable_network_name(&model.server.status, &network.id));
                model.draft.network_name_target = Some(network.id.clone());
                model.error = None;
            }
        });
    }
}

struct EdgeEditContext<'a> {
    topology: &'a limina_layout::Topology,
    nodes: &'a [limina_proto::TopologyNode],
    peer_outputs: &'a [limina_ipc::PeerOutputs],
    network_id: &'a str,
}

fn edge_edit_action(
    context: &EdgeEditContext<'_>,
    author: limina_proto::PeerId,
    from: limina_proto::PeerId,
    side: limina_proto::Side,
    target: Option<limina_proto::PeerId>,
) -> Result<Option<Action>, limina_layout::LayoutError> {
    let base_revision = context.topology.revision();
    let mut edited = context.topology.clone();
    if let Some(to) = target {
        let shapes = canvas_shapes(context.nodes, context.peer_outputs);
        let from_pos = edited
            .nodes()
            .iter()
            .find(|node| node.peer == from)
            .map(|node| (node.x, node.y));
        if let (Some(from_pos), Some(from_shape), Some(to_shape)) =
            (from_pos, shapes.get(&from.0), shapes.get(&to.0))
        {
            let (x, y) = side_aligned_position(
                from_pos,
                (from_shape.width, from_shape.height),
                (to_shape.width, to_shape.height),
                side,
            );
            let _ = edited.set_position(author, to, x, y);
        }
    }
    let result = match target {
        Some(to) => edited.set_edge(author, from, side, to).map(Some),
        None => edited.clear_edge(author, from, side),
    };
    match result {
        Ok(Some(announce)) => Ok(Some(topology_edit_action(
            announce,
            context.network_id,
            base_revision,
        ))),
        Ok(None) => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(16.0);
    ui.label(display(t(Key::LayoutTitle), 29.0));
    ui.add_space(12.0);
    let Some(active) = model.server.status.active_network.clone() else {
        card_frame()
            .inner_margin(egui::Margin::same(20))
            .show(ui, |ui| {
                ui.label(semibold(t(Key::LayoutNoActiveNetwork), 16.0));
                ui.add_space(4.0);
                ui.label(body(t(Key::LayoutNoActiveNetworkDetail)));
                ui.add_space(12.0);
                if AgentApp::primary_button(
                    ui,
                    icons::with_text(Glyph::ArrowRight, t(Key::NetworksTitle)),
                    160.0,
                )
                .clicked()
                {
                    let _ = actions.send(Action::ShowNetworks);
                }
            });
        return;
    };
    let Some(network) = model
        .server
        .status
        .networks
        .iter()
        .find(|network| network.id == active)
        .cloned()
    else {
        return;
    };
    let network_label = i18n::display_network_name(&network.name).to_owned();
    let headless = local_input_missing(&model.server.status);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        network_name_control(ui, model, &network, actions, Key::LayoutActiveNetwork);
        ui.add_space(8.0);
        device_name_control(ui, model, actions);
        ui.add_space(6.0);
        let count = network.member_count().to_string();
        ui.label(secondary(i18n::format(
            Key::CommonMembers,
            &[("count", count.as_str())],
        )));
        let reconnect_enabled = action_enabled(model, &Action::Reconnect);
        ui.horizontal_wrapped(|ui| {
            if AgentApp::secondary_button_enabled(
                ui,
                icons::with_text(Glyph::Refresh, t(Key::CommonReconnect)),
                100.0,
                reconnect_enabled,
            )
            .clicked()
            {
                let _ = actions.send(Action::Reconnect);
            }
            if !reconnect_enabled {
                pending_indicator(ui);
            }
        });
    });
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        if AgentApp::secondary_button(
            ui,
            icons::with_text(Glyph::Add, t(Key::CommonAddDevice)),
            130.0,
        )
        .clicked()
        {
            let _ = actions.send(Action::Pair);
        }
        if model.server.status.presence == "away" {
            let enabled = action_enabled(model, &Action::ResumeNetwork);
            if AgentApp::secondary_button_enabled(
                ui,
                icons::with_text(Glyph::Play, t(Key::StatusResumeNetwork)),
                124.0,
                enabled,
            )
            .clicked()
            {
                let _ = actions.send(Action::ResumeNetwork);
            }
            if !enabled {
                pending_indicator(ui);
            }
        } else {
            let enabled = action_enabled(model, &Action::Away);
            if AgentApp::secondary_button_enabled(
                ui,
                icons::with_text(Glyph::Pause, t(Key::StatusAway)),
                118.0,
                enabled,
            )
            .clicked()
            {
                if headless {
                    model.confirm = Some(ConfirmKind::HeadlessAway {
                        id: network.id.clone(),
                        name: network_label.clone(),
                    });
                } else {
                    let _ = actions.send(Action::Away);
                }
            }
            if !enabled {
                pending_indicator(ui);
            }
        }
        if danger_button(
            ui,
            icons::with_text(Glyph::SignOut, t(Key::CommonLeaveNetwork)),
            130.0,
        )
        .clicked()
        {
            model.confirm = Some(if headless {
                ConfirmKind::HeadlessLeave {
                    id: network.id.clone(),
                    name: network_label.clone(),
                }
            } else {
                ConfirmKind::LeaveNetwork {
                    id: network.id.clone(),
                    name: network_label.clone(),
                }
            });
        }
        if danger_button(ui, t(Key::CommonCloseNetwork), 120.0).clicked() {
            model.confirm = Some(ConfirmKind::CloseNetwork {
                id: network.id.clone(),
                name: network_label.clone(),
            });
        }
    });
    ui.add_space(14.0);
    ui.label(label(t(Key::LayoutDevices)));
    ui.add_space(6.0);
    let Some(announce) = model.server.status.topology.clone() else {
        ui.label(body(t(Key::LayoutTopologyUnavailable)));
        return;
    };
    let topology = match limina_layout::Topology::from_announcement(announce) {
        Ok(topology) => topology,
        Err(error) => {
            ui.label(egui::RichText::new(layout_error_message(&error)).color(error_tone()));
            return;
        }
    };

    let local = parse_peer_id(&model.server.status.local_peer_id);
    let names = DeviceDirectory::from_status(&model.server.status);
    let single_device = is_single_device_network(topology.nodes(), local);
    let mut nodes = topology.nodes().to_vec();
    nodes.sort_by_key(|node| {
        (
            local != Some(node.peer),
            names.label(&peer_hex(node.peer)).to_ascii_lowercase(),
            peer_hex(node.peer),
        )
    });
    let mut copied_id: Option<String> = None;
    let mut remove_member: Option<(String, String, String, String)> = None;
    let mut edit: Option<(
        limina_proto::PeerId,
        limina_proto::Side,
        Option<limina_proto::PeerId>,
    )> = None;
    if single_device {
        if let (Some(node), Some(local)) = (nodes.first(), local) {
            single_device_card(
                ui,
                local,
                node.presence == limina_proto::NodePresence::Active,
                &mut copied_id,
            );
        }
    } else {
        if nodes.len() >= 2 {
            layout_legend(ui);
            ui.add_space(6.0);
        }
        let reset_network = model.topology_reset_network.clone();
        let reset_target = reset_network
            .as_deref()
            .zip(model.topology_reset_revision)
            .map(|(network, revision)| CanvasResetTarget { network, revision });
        topology_canvas_with_reset(
            ui,
            &topology,
            CanvasEpoch {
                network: &network.id,
                reset_generation: model.topology_reset_generation,
                reset_target,
            },
            &model.server.status.peer_outputs,
            local,
            actions,
            &mut model.error,
        );
        calibration_panel(
            ui,
            &topology,
            local,
            CalibrationContext {
                peer_outputs: &model.server.status.peer_outputs,
                peers: &model.server.status.peers,
                local_layout: model.server.status.layout.as_ref(),
            },
            &mut model.calibration,
        );
        ui.add_space(10.0);
        for node in &nodes {
            let is_local = local == Some(node.peer);
            let connected = (is_local
                || model
                    .server
                    .status
                    .peers
                    .iter()
                    .any(|peer| peer.peer_id == peer_hex(node.peer) && peer.connected))
                && node.presence == limina_proto::NodePresence::Active;
            let available = node.presence == limina_proto::NodePresence::Active;
            let full_id = peer_hex(node.peer);
            let frame = card_frame()
                .fill(if !available {
                    disabled_bg()
                } else if is_local {
                    accent_soft()
                } else {
                    card_bg()
                })
                .stroke(egui::Stroke::new(
                    if is_local { 1.5_f32 } else { 1.0_f32 },
                    if is_local { accent() } else { border() },
                ))
                .inner_margin(egui::Margin::same(14));
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let name = names.label(&full_id);
                    ui.label(semibold(name, DEVICE_NAME_SIZE));
                    if copy_id_button(ui, &full_id) {
                        copied_id = Some(full_id.clone());
                    }
                    if is_local {
                        ui.label(label(t(Key::CommonThisNode)));
                    }
                    let status = if connected {
                        t(Key::CommonOnline)
                    } else {
                        t(Key::CommonOffline)
                    };
                    ui.label(secondary(status));
                });
                if !is_local {
                    if let Some(error) = model
                        .server
                        .status
                        .last_peer_error
                        .as_ref()
                        .filter(|error| error.peer_id.as_deref() == Some(full_id.as_str()))
                    {
                        ui.add_space(4.0);
                        ui.label(secondary(peer_error_label(error)).color(error_tone()));
                    }
                }
                ui.add_space(6.0);
                let available = ui.available_width();
                let compact = available < 560.0;
                let mut side_combo = |ui: &mut egui::Ui, side: limina_proto::Side, width: f32| {
                    let current = topology_neighbour(&topology, node.peer, side);
                    let current_label = current
                        .map(|peer| names.label(&peer_hex(peer)))
                        .unwrap_or_else(|| t(Key::CommonUnassigned).to_owned());
                    ui.scope(|ui| {
                        AgentApp::style_combo(ui);
                        egui::ComboBox::from_id_salt(("device-side", node.peer.0, side as u8))
                            .selected_text(current_label.clone())
                            .width(width)
                            .icon(icons::combo_icon)
                            .show_ui(ui, |ui| {
                                AgentApp::style_combo(ui);
                                if ui
                                    .selectable_label(current.is_none(), t(Key::CommonUnassigned))
                                    .clicked()
                                {
                                    edit = Some((node.peer, side, None));
                                }
                                for other in &nodes {
                                    if other.peer == node.peer {
                                        continue;
                                    }
                                    if ui
                                        .selectable_label(
                                            current == Some(other.peer),
                                            names.label(&peer_hex(other.peer)),
                                        )
                                        .clicked()
                                    {
                                        edit = Some((node.peer, side, Some(other.peer)));
                                    }
                                }
                            });
                    });
                };
                if compact {
                    for side in [
                        limina_proto::Side::Left,
                        limina_proto::Side::Right,
                        limina_proto::Side::Top,
                        limina_proto::Side::Bottom,
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(label(t(side_display(side))));
                            let width = (ui.available_width() - 8.0).max(120.0);
                            side_combo(ui, side, width);
                        });
                    }
                } else {
                    egui::Grid::new(("device-sides", node.peer.0))
                        .num_columns(4)
                        .spacing(egui::vec2(8.0, 8.0))
                        .show(ui, |ui| {
                            for pair in [
                                [limina_proto::Side::Left, limina_proto::Side::Right],
                                [limina_proto::Side::Top, limina_proto::Side::Bottom],
                            ] {
                                for side in pair {
                                    ui.label(label(t(side_display(side))));
                                    side_combo(ui, side, 175.0);
                                }
                                ui.end_row();
                            }
                        });
                }
                if connected || is_local {
                    ui.add_space(8.0);
                    if AgentApp::secondary_button_enabled(
                        ui,
                        t(Key::LayoutIdentifyScreen),
                        150.0,
                        connected || is_local,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::IdentifyScreen {
                            peer: full_id.clone(),
                            output: 0,
                        });
                    }
                }
                if let Some(action) = manual_control_action(
                    is_local,
                    connected,
                    model
                        .server
                        .status
                        .outbound
                        .as_ref()
                        .map(|lease| lease.target.as_str()),
                    &full_id,
                ) {
                    ui.add_space(8.0);
                    let label = if matches!(action, Action::ReleaseTarget) {
                        t(Key::CommonReturnLocal)
                    } else {
                        t(Key::CommonControlDevice)
                    };
                    let enabled = action_enabled(model, &action);
                    if AgentApp::secondary_button_enabled(ui, label, 168.0, enabled).clicked() {
                        let _ = actions.send(action);
                    }
                    if !enabled {
                        pending_indicator(ui);
                    }
                }
                if !is_local {
                    ui.add_space(6.0);
                    if danger_button(
                        ui,
                        icons::with_text(Glyph::Trash, t(Key::CommonRemoveFromNetwork)),
                        150.0,
                    )
                    .clicked()
                    {
                        remove_member = Some((
                            network.id.clone(),
                            network_label.clone(),
                            full_id.clone(),
                            names.label(&full_id),
                        ));
                    }
                }
            });
            ui.add_space(8.0);
        }
    }

    if let Some(id) = copied_id {
        apply_copy_id(ui.ctx(), model, &id);
    }
    if let Some((network_id, network_name, peer_id, device_name)) = remove_member {
        model.confirm = Some(ConfirmKind::RemoveMember {
            network_id,
            network_name,
            peer_id,
            device_name,
        });
    }

    if let Some((from, side, target)) = edit {
        let author = local.unwrap_or(from);
        let context = EdgeEditContext {
            topology: &topology,
            nodes: &nodes,
            peer_outputs: &model.server.status.peer_outputs,
            network_id: &network.id,
        };
        match edge_edit_action(&context, author, from, side, target) {
            Ok(Some(action)) => {
                let _ = actions.send(action);
            }
            Ok(None) => {}
            Err(error) => {
                model.error = Some(layout_error_message(&error).to_owned());
            }
        }
    }
}

fn side_extent(output: &limina_proto::OutputAnnounce, side: limina_proto::Side) -> f32 {
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => f32::from(output.height),
        limina_proto::Side::Top | limina_proto::Side::Bottom => f32::from(output.width),
    }
}

struct CalibrationContext<'a> {
    peer_outputs: &'a [limina_ipc::PeerOutputs],
    peers: &'a [limina_ipc::PeerView],
    local_layout: Option<&'a limina_proto::LayoutAnnounce>,
}

#[derive(Debug, Clone, Copy)]
struct WorldOutputRect {
    peer: limina_proto::PeerId,
    output: u16,
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

impl WorldOutputRect {
    fn from_output(
        peer: limina_proto::PeerId,
        origin_x: i32,
        origin_y: i32,
        output: &limina_proto::OutputAnnounce,
    ) -> Self {
        let x0 = i64::from(origin_x) + i64::from(output.x);
        let y0 = i64::from(origin_y) + i64::from(output.y);
        let w = i64::from(output.width.max(1));
        let h = i64::from(output.height.max(1));
        Self {
            peer,
            output: output.id,
            x0,
            y0,
            x1: x0 + w,
            y1: y0 + h,
        }
    }

    fn perpendicular_overlaps(self, side: limina_proto::Side, other: Self) -> bool {
        match side {
            limina_proto::Side::Left | limina_proto::Side::Right => {
                self.y0.max(other.y0) < self.y1.min(other.y1)
            }
            limina_proto::Side::Top | limina_proto::Side::Bottom => {
                self.x0.max(other.x0) < self.x1.min(other.x1)
            }
        }
    }

    fn strictly_between(self, side: limina_proto::Side, blocker: Self, to: Self) -> bool {
        match side {
            limina_proto::Side::Right => blocker.x0 >= self.x1 && blocker.x1 <= to.x0,
            limina_proto::Side::Left => blocker.x1 <= self.x0 && blocker.x0 >= to.x1,
            limina_proto::Side::Bottom => blocker.y0 >= self.y1 && blocker.y1 <= to.y0,
            limina_proto::Side::Top => blocker.y1 <= self.y0 && blocker.y0 >= to.y1,
        }
    }
}

fn peer_is_online(
    topology: &limina_layout::Topology,
    local: limina_proto::PeerId,
    peers: &[limina_ipc::PeerView],
    peer: limina_proto::PeerId,
) -> bool {
    if peer == local {
        return true;
    }
    let active = topology
        .nodes()
        .iter()
        .find(|node| node.peer == peer)
        .is_some_and(|node| node.presence == limina_proto::NodePresence::Active);
    if !active {
        return false;
    }
    if peers.is_empty() {
        return true;
    }
    let hex = peer_hex(peer);
    peers
        .iter()
        .any(|candidate| candidate.peer_id == hex && candidate.connected)
}

fn calibratable_seams(
    topology: &limina_layout::Topology,
    local: limina_proto::PeerId,
    local_layout: Option<&limina_proto::LayoutAnnounce>,
    peer_outputs: &[limina_ipc::PeerOutputs],
    peers: &[limina_ipc::PeerView],
) -> Vec<limina_proto::TopologyEdge> {
    let mut rects = Vec::new();
    for node in topology.nodes() {
        if !peer_is_online(topology, local, peers, node.peer) {
            continue;
        }
        let outputs: Option<&[limina_proto::OutputAnnounce]> = if node.peer == local {
            local_layout.map(|layout| layout.outputs.as_slice())
        } else {
            let hex = peer_hex(node.peer);
            peer_outputs
                .iter()
                .find(|report| report.peer_id == hex)
                .map(|report| report.outputs.as_slice())
        };
        if let Some(outputs) = outputs.filter(|slice| !slice.is_empty()) {
            for output in outputs {
                rects.push(WorldOutputRect::from_output(
                    node.peer, node.x, node.y, output,
                ));
            }
        } else {
            let fallback = limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: String::new(),
            };
            rects.push(WorldOutputRect::from_output(
                node.peer, node.x, node.y, &fallback,
            ));
        }
    }

    let find_rect = |peer: limina_proto::PeerId, output: u16| {
        rects
            .iter()
            .copied()
            .find(|rect| rect.peer == peer && rect.output == output)
    };

    let mut edges: Vec<limina_proto::TopologyEdge> = topology
        .edges()
        .iter()
        .filter(|edge| edge.from == local && peer_is_online(topology, local, peers, edge.to))
        .filter(|edge| {
            let (Some(from_rect), Some(to_rect)) = (
                find_rect(edge.from, edge.from_output),
                find_rect(edge.to, edge.to_output),
            ) else {
                return true;
            };
            let occluded = rects.iter().copied().any(|blocker| {
                (blocker.peer, blocker.output) != (from_rect.peer, from_rect.output)
                    && (blocker.peer, blocker.output) != (to_rect.peer, to_rect.output)
                    && from_rect.strictly_between(edge.side, blocker, to_rect)
                    && from_rect.perpendicular_overlaps(edge.side, blocker)
                    && to_rect.perpendicular_overlaps(edge.side, blocker)
            });
            !occluded
        })
        .copied()
        .collect();
    edges.sort_by_key(|edge| (edge.from_output, edge.side as u8, edge.to.0, edge.to_output));
    edges.dedup();
    edges
}

/// Start the shared calibration session from the Layout view. The session
/// itself is edited on the per-output overlays, never inline here.
fn calibration_panel(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    local: Option<limina_proto::PeerId>,
    context: CalibrationContext<'_>,
    calibration: &mut CalibrationUi,
) {
    let Some(local) = local else {
        return;
    };
    let edges = calibratable_seams(
        topology,
        local,
        context.local_layout,
        context.peer_outputs,
        context.peers,
    );
    if !calibration.open
        && AgentApp::secondary_button_enabled(
            ui,
            icons::with_text(Glyph::Crosshair, t(Key::LayoutCalibrate)),
            170.0,
            !edges.is_empty(),
        )
        .clicked()
    {
        calibration.begin();
    }
}

pub(crate) fn restore_fallback_overlay(ctx: &egui::Context, model: &mut Model) {
    fallback_restore(ctx, &mut model.calibration);
}

fn clear_remote_calibrations(
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    notify_source: bool,
) {
    if model.calibration.remotes.is_empty() {
        return;
    }
    let remotes: Vec<RemoteCalibration> = model
        .calibration
        .remotes
        .drain()
        .map(|(_, remote)| remote)
        .collect();
    let mut ended = std::collections::HashSet::new();
    let mut cancelled = std::collections::HashSet::new();
    for remote in remotes {
        if remote.gesture_sent {
            let _ = actions.send(Action::CalibrationGesture {
                session: remote.session,
                dragging: false,
            });
        }
        if notify_source && cancelled.insert(remote.session) {
            // The target side cannot end the source's local draft through its
            // own node. Ask the source editor to cancel before clearing our
            // own daemon state so the relay still resolves the peer.
            let _ = actions.send(Action::RelayCalibration {
                session: remote.session,
                action: "cancel".to_owned(),
            });
        }
        if ended.insert(remote.session) {
            let _ = actions.send(Action::CalibrationEnd {
                session: remote.session,
            });
        }
    }
    if notify_source {
        model.calibration.remote_ignore_until = Some(Instant::now() + Duration::from_secs(2));
    }
}

fn finish_source_session(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.calibration.session != 0 {
        let _ = actions.send(Action::RelayCalibration {
            session: model.calibration.session,
            action: "cancel".to_owned(),
        });
    }
    model.calibration.finish(actions);
}

/// Cancel whichever side of the shared session this agent owns. Used when an
/// overlay window closes or the shell loses its overlay surfaces.
pub(crate) fn cancel_calibration(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.calibration.open {
        finish_source_session(model, actions);
    } else {
        clear_remote_calibrations(model, actions, true);
    }
}

fn prune_remote_calibrations(state: &mut CalibrationUi, now: Instant) {
    state.remotes.retain(|_, remote| {
        remote.drag.is_some()
            || remote.grabbed.is_some()
            || now.duration_since(remote.last_seen) < Duration::from_secs(3)
    });
}

/// A session can carry several seams. The daemon publishes a cue for whichever
/// seam refreshes last, so the target accumulates one passive draft per seam
/// and keeps it while its cue keeps arriving.
pub(crate) fn sync_remote_calibration(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model
        .server
        .status
        .visual_cue
        .as_ref()
        .is_some_and(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration)
    {
        model.calibration.last_cue_seen = Instant::now();
    }
    if model.calibration.open
        || model
            .calibration
            .remote_ignore_until
            .is_some_and(|until| Instant::now() < until)
    {
        clear_remote_calibrations(model, actions, false);
        return;
    }
    let Some(cue) = model
        .server
        .status
        .visual_cue
        .as_ref()
        .filter(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration)
        .cloned()
    else {
        clear_remote_calibrations(model, actions, false);
        return;
    };
    let now = Instant::now();
    prune_remote_calibrations(&mut model.calibration, now);
    if cue.sequence != 0
        && cue.sequence == model.calibration.last_cue_sequence
        && model.calibration.remotes_active()
    {
        return;
    }
    model.calibration.last_cue_sequence = cue.sequence;
    let (Some(calibration), Some(side)) = (cue.calibration, cue.side) else {
        return;
    };
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        clear_remote_calibrations(model, actions, false);
        return;
    };
    let Some(topology) = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
    else {
        return;
    };
    let Some(edge) = topology
        .edges()
        .iter()
        .find(|edge| edge.from == local && edge.from_output == cue.output && edge.side == side)
        .copied()
    else {
        return;
    };
    let Some(local_output) = model.server.status.layout.as_ref().and_then(|layout| {
        layout
            .outputs
            .iter()
            .find(|output| output.id == edge.from_output)
    }) else {
        return;
    };
    let key = limina_layout::SeamKey::new(
        limina_layout::SeamEnd {
            peer: local,
            output: edge.from_output,
            side: edge.side,
        },
        limina_layout::SeamEnd {
            peer: edge.to,
            output: edge.to_output,
            side: edge.side.opposite(),
        },
    );
    let session = if calibration.session != 0 {
        calibration.session
    } else {
        cue.sequence.max(1)
    };
    if model
        .calibration
        .remotes
        .get(&key)
        .is_some_and(|remote| remote.sequence == cue.sequence && remote.session == session)
    {
        return;
    }
    let remote_output = model
        .server
        .status
        .peer_outputs
        .iter()
        .find(|report| report.peer_id == peer_hex(edge.to))
        .and_then(|report| {
            report
                .outputs
                .iter()
                .find(|output| output.id == edge.to_output)
                .cloned()
        })
        .unwrap_or_else(|| fixed_output(edge.to_output));
    let network_id = model
        .server
        .status
        .active_network
        .clone()
        .unwrap_or_default();
    let geometry = geometry_for_key(&network_id, &key, local, local_output, &remote_output);
    let peer_start = calibration.peer_start.unwrap_or(calibration.start);
    let peer_end = calibration.peer_end.unwrap_or(calibration.end);
    let incoming_cursor = calibration.cursor;
    let previous = model.calibration.remotes.get(&key).cloned();
    let mut remote = RemoteCalibration {
        output: cue.output,
        side,
        start: calibration.start,
        end: calibration.end,
        peer_start,
        peer_end,
        cursor: incoming_cursor,
        sequence: cue.sequence,
        key: key.clone(),
        geometry,
        session,
        local,
        local_extent: side_extent(local_output, side),
        remote_extent: side_extent(&remote_output, side.opposite()),
        drag: None,
        drag_last: None,
        grabbed: None,
        grab_origin: None,
        gesture_sent: false,
        last_send: Instant::now() - Duration::from_secs(1),
        local_cursor: None,
        local_owns_cursor: incoming_cursor.is_none(),
        last_sent_cursor: None,
        pending_preview: false,
        last_pointer: None,
        last_seen: now,
    };
    if let Some(previous) = previous {
        if previous.drag.is_some() || previous.grabbed.is_some() {
            // A cue cannot move the handle the user is holding. Keep local
            // values and interaction state, but record the cue sequence.
            remote.start = previous.start;
            remote.end = previous.end;
            remote.drag = previous.drag;
            remote.drag_last = previous.drag_last;
            remote.grabbed = previous.grabbed;
            remote.grab_origin = previous.grab_origin;
            remote.gesture_sent = previous.gesture_sent;
            remote.local_cursor = previous.local_cursor;
            remote.local_owns_cursor = previous.local_owns_cursor;
            remote.last_sent_cursor = previous.last_sent_cursor;
            remote.last_send = previous.last_send;
            remote.pending_preview = previous.pending_preview;
        } else {
            remote.local_cursor = previous.local_cursor;
            remote.local_owns_cursor = incoming_cursor.is_none() && previous.local_owns_cursor;
            remote.last_sent_cursor = previous.last_sent_cursor;
            remote.last_send = previous.last_send;
            remote.gesture_sent = previous.gesture_sent;
            remote.pending_preview = previous.pending_preview;
        }
    }
    model.calibration.remotes.insert(key, remote);
}

/// Undo the Wayland single-window fallback. Multi-output platforms never
/// enter this path because each output has its own native window.
fn fallback_restore(ctx: &egui::Context, state: &mut CalibrationUi) {
    if !state.fallback_applied {
        return;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::Normal,
    ));
    if let Some(restore) = state.fallback_restore.as_ref() {
        if let Some([width, height]) = restore.size {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
        }
        if let Some([x, y]) = restore.position {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
        }
    }
    // winit may apply the fullscreen/decorations transition after the size
    // command in the same frame. Keep the overlay marked applied for a few
    // frames so the normal window size is resent after that transition.
    state.fallback_restore_attempts = state.fallback_restore_attempts.saturating_add(1);
    if state.fallback_restore_attempts < 3 {
        ctx.request_repaint_after(Duration::from_millis(16));
        return;
    }
    state.fallback_applied = false;
    state.fallback_target = None;
    state.fallback_restore = None;
    state.fallback_restore_attempts = 0;
}

/// Wayland does not let a toplevel choose its output or exact geometry, so the
/// existing single-window overlay is retained: one fullscreen surface on
/// whichever output the compositor assigns. This is deliberately not reported
/// as multi-output support.
fn apply_fallback_viewport(
    ctx: &egui::Context,
    state: &mut CalibrationUi,
    output: &limina_proto::OutputAnnounce,
    window_size: [f32; 2],
) {
    let target = (output.id, output.x, output.y, output.width, output.height);
    if state.fallback_applied {
        state.fallback_target = Some(target);
        return;
    }
    let viewport = ctx.input(|input| input.viewport().clone());
    let fallback = ctx.screen_rect();
    let size = viewport
        .inner_rect
        .map(|rect| [rect.width(), rect.height()])
        .unwrap_or(window_size);
    let position = viewport
        .outer_rect
        .map(|rect| [rect.min.x, rect.min.y])
        .or(Some([fallback.min.x, fallback.min.y]));
    state.fallback_restore = Some(OverlayRestore {
        size: Some(size),
        position,
    });
    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::AlwaysOnTop,
    ));
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
    state.fallback_applied = true;
    state.fallback_target = Some(target);
}

/// One physical output that owns a calibration overlay window.
#[derive(Debug, Clone)]
pub(crate) struct CalibrationOutputOverlay {
    pub(crate) output: limina_proto::OutputAnnounce,
    pub(crate) role: CalibrationOverlayRole,
    /// Only the seams adjacent to this output. A seam appears on exactly one
    /// source output; the peer side never duplicates it onto other outputs.
    pub(crate) seams: Vec<CalibrationSeamOverlay>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CalibrationOverlayRole {
    Source,
    Target,
}

#[derive(Debug, Clone)]
pub(crate) struct CalibrationSeamOverlay {
    pub(crate) key: limina_layout::SeamKey,
    pub(crate) side: limina_proto::Side,
    pub(crate) local_extent: f32,
    pub(crate) remote_extent: f32,
    pub(crate) local_first: bool,
    pub(crate) geometry: limina_proto::GeometryFingerprint,
}

fn geometry_for_key(
    network_id: &str,
    key: &limina_layout::SeamKey,
    local: limina_proto::PeerId,
    local_output: &limina_proto::OutputAnnounce,
    remote_output: &limina_proto::OutputAnnounce,
) -> limina_proto::GeometryFingerprint {
    if key.first.peer == local {
        limina_layout::GeometryFingerprint::new(network_id, local_output, remote_output)
    } else {
        limina_layout::GeometryFingerprint::new(network_id, remote_output, local_output)
    }
}

fn fixed_output(id: u16) -> limina_proto::OutputAnnounce {
    limina_proto::OutputAnnounce {
        id,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_milli: 1000,
        seat: "seat0".to_owned(),
    }
}

fn remote_output_announce(
    model: &Model,
    peer: limina_proto::PeerId,
    output: u16,
) -> Option<limina_proto::OutputAnnounce> {
    model
        .server
        .status
        .peer_outputs
        .iter()
        .find(|report| report.peer_id == peer_hex(peer))
        .and_then(|report| {
            report
                .outputs
                .iter()
                .find(|candidate| candidate.id == output)
                .cloned()
        })
}

/// Every local physical output in the active session, each with exactly the
/// seams that touch it. Empty means no overlay window may exist.
pub(crate) fn calibration_outputs(model: &Model) -> Vec<CalibrationOutputOverlay> {
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        return Vec::new();
    };
    if model.calibration.open {
        source_calibration_outputs(model, local)
    } else if model.calibration.remotes_active() {
        target_calibration_outputs(model, local)
    } else {
        Vec::new()
    }
}

fn source_calibration_outputs(
    model: &Model,
    local: limina_proto::PeerId,
) -> Vec<CalibrationOutputOverlay> {
    let Some(layout) = model.server.status.layout.as_ref() else {
        return Vec::new();
    };
    let Some(topology) = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
    else {
        return Vec::new();
    };
    let edges = calibratable_seams(
        &topology,
        local,
        Some(layout),
        &model.server.status.peer_outputs,
        &model.server.status.peers,
    );
    if edges.is_empty() {
        return Vec::new();
    }
    let network_id = model
        .server
        .status
        .active_network
        .clone()
        .unwrap_or_default();
    let mut grouped: std::collections::BTreeMap<u16, Vec<CalibrationSeamOverlay>> =
        std::collections::BTreeMap::new();
    for edge in edges {
        let Some(local_output) = layout
            .outputs
            .iter()
            .find(|candidate| candidate.id == edge.from_output)
        else {
            // An edge for an output the compositor has not announced cannot
            // be positioned honestly, so it gets no overlay.
            continue;
        };
        let remote_output = remote_output_announce(model, edge.to, edge.to_output)
            .unwrap_or_else(|| fixed_output(edge.to_output));
        let key = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: edge.from_output,
                side: edge.side,
            },
            limina_layout::SeamEnd {
                peer: edge.to,
                output: edge.to_output,
                side: edge.side.opposite(),
            },
        );
        let geometry = geometry_for_key(&network_id, &key, local, local_output, &remote_output);
        let local_first = key.first.peer == local;
        grouped
            .entry(edge.from_output)
            .or_default()
            .push(CalibrationSeamOverlay {
                key,
                side: edge.side,
                local_extent: side_extent(local_output, edge.side),
                remote_extent: side_extent(&remote_output, edge.side.opposite()),
                local_first,
                geometry,
            });
    }
    grouped
        .into_iter()
        .filter_map(|(id, mut seams)| {
            let output = layout
                .outputs
                .iter()
                .find(|candidate| candidate.id == id)?
                .clone();
            seams.sort_by_key(|seam| seam.side as u8);
            Some(CalibrationOutputOverlay {
                output,
                role: CalibrationOverlayRole::Source,
                seams,
            })
        })
        .collect()
}

fn target_calibration_outputs(
    model: &Model,
    local: limina_proto::PeerId,
) -> Vec<CalibrationOutputOverlay> {
    let Some(layout) = model.server.status.layout.as_ref() else {
        return Vec::new();
    };
    let mut grouped: std::collections::BTreeMap<u16, Vec<CalibrationSeamOverlay>> =
        std::collections::BTreeMap::new();
    for remote in model.calibration.remotes.values() {
        if !layout
            .outputs
            .iter()
            .any(|candidate| candidate.id == remote.output)
        {
            // Without the OutputAnnounce rectangle the window cannot be
            // positioned honestly.
            continue;
        }
        grouped
            .entry(remote.output)
            .or_default()
            .push(CalibrationSeamOverlay {
                key: remote.key.clone(),
                side: remote.side,
                local_extent: remote.local_extent.max(1.0),
                remote_extent: remote.remote_extent.max(1.0),
                local_first: remote.key.first.peer == local,
                geometry: remote.geometry.clone(),
            });
    }
    grouped
        .into_iter()
        .filter_map(|(id, mut seams)| {
            let output = layout
                .outputs
                .iter()
                .find(|candidate| candidate.id == id)?
                .clone();
            seams.sort_by_key(|seam| seam.side as u8);
            seams.dedup_by(|left, right| left.key == right.key);
            Some(CalibrationOutputOverlay {
                output,
                role: CalibrationOverlayRole::Target,
                seams,
            })
        })
        .collect()
}

const OVERLAY_ANCHOR_START: f32 = 0.25;
const OVERLAY_ANCHOR_END: f32 = 0.75;
const OVERLAY_LINE_INSET: f32 = 12.0;
const OVERLAY_LINE_HIT_THICKNESS: f32 = 32.0;
const OVERLAY_LASER_CLEARANCE: f32 = 8.0;
const OVERLAY_DEAD_ZONE_GAP: f32 = 14.0;

fn default_overlay_anchors(local_extent: f32, remote_extent: f32) -> [f32; 4] {
    let local = local_extent.max(1.0);
    let remote = remote_extent.max(1.0);
    [
        local * OVERLAY_ANCHOR_START,
        local * OVERLAY_ANCHOR_END,
        remote * OVERLAY_ANCHOR_START,
        remote * OVERLAY_ANCHOR_END,
    ]
}

fn anchors_from_saved_span(u0: f64, u1: f64, v0: f64, v1: f64) -> [f32; 4] {
    let du = (u1 - u0).max(0.0);
    let dv = (v1 - v0).max(0.0);
    [
        (u0 + du * f64::from(OVERLAY_ANCHOR_START)) as f32,
        (u0 + du * f64::from(OVERLAY_ANCHOR_END)) as f32,
        (v0 + dv * f64::from(OVERLAY_ANCHOR_START)) as f32,
        (v0 + dv * f64::from(OVERLAY_ANCHOR_END)) as f32,
    ]
}

#[cfg(test)]
fn extrapolate_crossable_span(
    a0: f64,
    a1: f64,
    b0: f64,
    b1: f64,
    local_extent: f64,
    remote_extent: f64,
) -> Option<(f64, f64, f64, f64)> {
    let du = a1 - a0;
    let dv = b1 - b0;
    if !(du > 0.0 && dv > 0.0 && local_extent > 0.0 && remote_extent > 0.0) {
        return None;
    }
    let u_at_v0 = a0 + (0.0 - b0) * (du / dv);
    let u_at_vmax = a0 + (remote_extent - b0) * (du / dv);
    let u0 = u_at_v0.clamp(0.0, local_extent);
    let u1 = u_at_vmax.clamp(0.0, local_extent);
    let v0 = (b0 + (u0 - a0) * (dv / du)).clamp(0.0, remote_extent);
    let v1 = (b0 + (u1 - a0) * (dv / du)).clamp(0.0, remote_extent);
    (u0 < u1 && v0 < v1).then_some((u0, u1, v0, v1))
}

fn extrapolate_normalized_span(a0: f32, a1: f32, b0: f32, b1: f32) -> (f32, f32) {
    let du = a1 - a0;
    let dv = b1 - b0;
    if !(du > 1e-4 && dv > 1e-4) {
        return (a0.clamp(0.0, 1.0), a1.clamp(0.0, 1.0));
    }
    let u0 = (a0 - b0 * (du / dv)).clamp(0.0, 1.0);
    let u1 = (a0 + (1.0 - b0) * (du / dv)).clamp(0.0, 1.0);
    (u0.min(u1), u0.max(u1))
}

/// Load each seam's anchors once per geometry, preferring the saved
/// calibration and falling back to the whole physical edge.
fn initialize_source_output(model: &mut Model, output: &CalibrationOutputOverlay) {
    let Some(topology) = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
    else {
        return;
    };
    for seam in &output.seams {
        let already_initialized = model
            .calibration
            .draft(&seam.key)
            .and_then(|draft| draft.initialized_key.as_ref())
            == Some(&seam.geometry);
        if already_initialized {
            continue;
        }
        let calibration = topology
            .calibration(&seam.key)
            .filter(|calibration| !calibration.is_stale(&seam.geometry));
        let values = if let Some(calibration) = calibration {
            let (u0, u1) = calibration.range(seam.key.first());
            let (v0, v1) = calibration.range(seam.key.second());
            if seam.local_first {
                anchors_from_saved_span(u0, u1, v0, v1)
            } else {
                anchors_from_saved_span(v0, v1, u0, u1)
            }
        } else {
            default_overlay_anchors(seam.local_extent, seam.remote_extent)
        };
        let draft = model.calibration.draft_mut(&seam.key);
        draft.values = values;
        draft.initialized_key = Some(seam.geometry.clone());
        draft.reset_interaction();
    }
}

fn seek_value(rect: egui::Rect, side: limina_proto::Side, pos: egui::Pos2) -> f32 {
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => {
            ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0)
        }
        limina_proto::Side::Top | limina_proto::Side::Bottom => {
            ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0)
        }
    }
}

fn side_range_rect(
    rect: egui::Rect,
    side: limina_proto::Side,
    start: f32,
    end: f32,
    thickness: f32,
) -> egui::Rect {
    let start = start.clamp(0.0, 1.0);
    let end = end.clamp(0.0, 1.0).max(start);
    match side {
        limina_proto::Side::Left => egui::Rect::from_min_max(
            rect.left_top(),
            egui::pos2(rect.left() + thickness, rect.top() + rect.height() * end),
        )
        .with_min_y(rect.top() + rect.height() * start),
        limina_proto::Side::Right => egui::Rect::from_min_max(
            egui::pos2(rect.right() - thickness, rect.top() + rect.height() * start),
            egui::pos2(rect.right(), rect.top() + rect.height() * end),
        ),
        limina_proto::Side::Top => egui::Rect::from_min_max(
            egui::pos2(rect.left() + rect.width() * start, rect.top()),
            egui::pos2(rect.left() + rect.width() * end, rect.top() + thickness),
        ),
        limina_proto::Side::Bottom => egui::Rect::from_min_max(
            egui::pos2(
                rect.left() + rect.width() * start,
                rect.bottom() - thickness,
            ),
            egui::pos2(rect.left() + rect.width() * end, rect.bottom()),
        ),
    }
}

fn line_endpoints(
    rect: egui::Rect,
    side: limina_proto::Side,
    value: f32,
) -> (egui::Pos2, egui::Pos2) {
    let value = value.clamp(0.0, 1.0);
    match side {
        limina_proto::Side::Left => {
            let y = rect.top() + rect.height() * value;
            (
                egui::pos2((rect.left() + OVERLAY_LINE_INSET).min(rect.right()), y),
                egui::pos2(rect.right(), y),
            )
        }
        limina_proto::Side::Right => {
            let y = rect.top() + rect.height() * value;
            (
                egui::pos2(rect.left(), y),
                egui::pos2((rect.right() - OVERLAY_LINE_INSET).max(rect.left()), y),
            )
        }
        limina_proto::Side::Top => {
            let x = rect.left() + rect.width() * value;
            (
                egui::pos2(x, (rect.top() + OVERLAY_LINE_INSET).min(rect.bottom())),
                egui::pos2(x, rect.bottom()),
            )
        }
        limina_proto::Side::Bottom => {
            let x = rect.left() + rect.width() * value;
            (
                egui::pos2(x, rect.top()),
                egui::pos2(x, (rect.bottom() - OVERLAY_LINE_INSET).max(rect.top())),
            )
        }
    }
}

fn line_hit_rect(
    rect: egui::Rect,
    side: limina_proto::Side,
    value: f32,
    thickness: f32,
) -> egui::Rect {
    let (a, b) = line_endpoints(rect, side, value);
    let half = thickness * 0.5;
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => egui::Rect::from_min_max(
            egui::pos2(a.x, (a.y - half).max(rect.top())),
            egui::pos2(b.x, (b.y + half).min(rect.bottom())),
        ),
        limina_proto::Side::Top | limina_proto::Side::Bottom => egui::Rect::from_min_max(
            egui::pos2((a.x - half).max(rect.left()), a.y),
            egui::pos2((b.x + half).min(rect.right()), b.y),
        ),
    }
}

fn anchor_badge_center(rect: egui::Rect, side: limina_proto::Side, value: f32) -> egui::Pos2 {
    let value = value.clamp(0.0, 1.0);
    let margin = 24.0;
    let inset = 44.0;
    match side {
        limina_proto::Side::Left => egui::pos2(
            (rect.left() + inset).min(rect.right() - margin),
            (rect.top() + rect.height() * value).clamp(rect.top() + margin, rect.bottom() - margin),
        ),
        limina_proto::Side::Right => egui::pos2(
            (rect.right() - inset).max(rect.left() + margin),
            (rect.top() + rect.height() * value).clamp(rect.top() + margin, rect.bottom() - margin),
        ),
        limina_proto::Side::Top => egui::pos2(
            (rect.left() + rect.width() * value).clamp(rect.left() + margin, rect.right() - margin),
            (rect.top() + inset).min(rect.bottom() - margin),
        ),
        limina_proto::Side::Bottom => egui::pos2(
            (rect.left() + rect.width() * value).clamp(rect.left() + margin, rect.right() - margin),
            (rect.bottom() - inset).max(rect.top() + margin),
        ),
    }
}

struct OverlayDraw {
    anchor_start: f32,
    anchor_end: f32,
    cross_start: f32,
    cross_end: f32,
    cursor: Option<f32>,
    active: Option<CalibrationDrag>,
    hovered: Option<CalibrationDrag>,
    labels: [&'static str; 2],
}

struct AnchorLineStyle<'a> {
    value: f32,
    label: &'a str,
    color: egui::Color32,
    active: bool,
    hovered: bool,
}

fn draw_overlay_background(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter()
        .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(40));
}

fn draw_anchor_line(
    painter: &egui::Painter,
    rect: egui::Rect,
    side: limina_proto::Side,
    style: AnchorLineStyle<'_>,
) {
    let (a, b) = line_endpoints(rect, side, style.value);
    let width = if style.active || style.hovered {
        3.0_f32
    } else {
        2.0_f32
    };
    painter.line_segment([a, b], egui::Stroke::new(width, style.color));

    let value = style.value.clamp(0.0, 1.0);
    let grip_len = if style.active || style.hovered {
        84.0
    } else {
        64.0
    };
    let half = grip_len * 0.5;
    let depth = 8.0;
    let (grip_a, grip_b) = match side {
        limina_proto::Side::Left | limina_proto::Side::Right => {
            let y = rect.top() + rect.height() * value;
            let x = if side == limina_proto::Side::Left {
                rect.left() + depth
            } else {
                rect.right() - depth
            };
            (
                egui::pos2(x, (y - half).max(rect.top())),
                egui::pos2(x, (y + half).min(rect.bottom())),
            )
        }
        limina_proto::Side::Top | limina_proto::Side::Bottom => {
            let x = rect.left() + rect.width() * value;
            let y = if side == limina_proto::Side::Top {
                rect.top() + depth
            } else {
                rect.bottom() - depth
            };
            (
                egui::pos2((x - half).max(rect.left()), y),
                egui::pos2((x + half).min(rect.right()), y),
            )
        }
    };
    painter.line_segment(
        [grip_a, grip_b],
        egui::Stroke::new(width + 4.0, style.color),
    );

    let center = anchor_badge_center(rect, side, style.value);
    let pill = egui::Rect::from_center_size(center, egui::vec2(26.0, 22.0));
    let surface = card_bg();
    let fill = if style.active { style.color } else { surface };
    let text_color = if style.active { surface } else { style.color };
    painter.rect_filled(pill, 2.0, fill);
    painter.rect_stroke(
        pill,
        2.0,
        egui::Stroke::new(
            if style.active || style.hovered {
                2.0_f32
            } else {
                1.5_f32
            },
            style.color,
        ),
        egui::StrokeKind::Inside,
    );
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        style.label,
        egui::FontId::new(12.0, semibold_family()),
        text_color,
    );
}

fn draw_overlay(ui: &mut egui::Ui, rect: egui::Rect, side: limina_proto::Side, draw: OverlayDraw) {
    let painter = ui.painter();

    let cross_start = draw.cross_start.clamp(0.0, 1.0);
    let cross_end = draw.cross_end.clamp(cross_start, 1.0);
    let protected = muted_tone();
    let band_color = accent();
    if cross_start > 0.001 {
        painter.rect_filled(
            side_range_rect(rect, side, 0.0, cross_start, 2.0),
            0.0,
            protected,
        );
    }
    if cross_end < 0.999 {
        painter.rect_filled(
            side_range_rect(rect, side, cross_end, 1.0, 2.0),
            0.0,
            protected,
        );
    }
    painter.rect_filled(
        side_range_rect(rect, side, cross_start, cross_end, 6.0),
        0.0,
        band_color,
    );

    if draw.active.is_none()
        && let Some(cursor) = draw.cursor
    {
        let extent_px = match side {
            limina_proto::Side::Left | limina_proto::Side::Right => rect.height().max(1.0),
            limina_proto::Side::Top | limina_proto::Side::Bottom => rect.width().max(1.0),
        };
        let cursor = cursor.clamp(0.0, 1.0);
        let near_start = (cursor - draw.anchor_start).abs() * extent_px < OVERLAY_LASER_CLEARANCE;
        let near_end = (cursor - draw.anchor_end).abs() * extent_px < OVERLAY_LASER_CLEARANCE;
        if !near_start && !near_end {
            let (a, b) = line_endpoints(rect, side, cursor);
            painter.line_segment([a, b], egui::Stroke::new(3.0_f32, on_accent()));
            painter.line_segment([a, b], egui::Stroke::new(1.5_f32, accent()));
        }
    }

    let start_active = draw.active == Some(CalibrationDrag::Start);
    let start_hovered = draw.hovered == Some(CalibrationDrag::Start);
    let start_color = if start_active || start_hovered {
        accent_dark()
    } else {
        accent()
    };
    draw_anchor_line(
        painter,
        rect,
        side,
        AnchorLineStyle {
            value: draw.anchor_start,
            label: draw.labels[0],
            color: start_color,
            active: start_active,
            hovered: start_hovered,
        },
    );

    let end_active = draw.active == Some(CalibrationDrag::End);
    let end_hovered = draw.hovered == Some(CalibrationDrag::End);
    let end_color = if end_active || end_hovered {
        accent_dark()
    } else {
        accent()
    };
    draw_anchor_line(
        painter,
        rect,
        side,
        AnchorLineStyle {
            value: draw.anchor_end,
            label: draw.labels[1],
            color: end_color,
            active: end_active,
            hovered: end_hovered,
        },
    );
}

fn normalize_value(value: f32, extent: f32) -> u16 {
    ((value.max(0.0) / extent.max(1.0)) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u16
}

fn draft_ranges(draft: &CalibrationSeamDraft, seam: &CalibrationSeamOverlay) -> [u16; 4] {
    let u0 = normalize_value(draft.values[0], seam.local_extent);
    let u1 = normalize_value(draft.values[1], seam.local_extent);
    let v0 = normalize_value(draft.values[2], seam.remote_extent);
    let v1 = normalize_value(draft.values[3], seam.remote_extent);
    if seam.local_first {
        [u0, u1, v0, v1]
    } else {
        [v0, v1, u0, u1]
    }
}

/// 30 Hz per-seam coalescing. A throttled change leaves `pending_preview`
/// set and the caller schedules one more frame, so the last drag/click frame
/// is never dropped.
fn send_source_preview(
    draft: &mut CalibrationSeamDraft,
    seam: &CalibrationSeamOverlay,
    session: u64,
    actions: &UnboundedSender<Action>,
    cursor: Option<u16>,
    pointer: Option<(u16, u16)>,
    force: bool,
) -> bool {
    let ranges = draft_ranges(draft, seam);
    let changed = draft.last_ranges != Some(ranges);
    let cursor_changed = cursor.is_some() && draft.last_cursor != cursor;
    let pointer_changed = pointer.is_some() && draft.last_pointer != pointer;
    let heartbeat_due = draft.last_send.elapsed() >= Duration::from_millis(300);
    let due = force || draft.last_send.elapsed() >= Duration::from_millis(33);
    if !due {
        if changed || cursor_changed || pointer_changed || heartbeat_due {
            draft.pending_preview = true;
        }
        return false;
    }
    if !force
        && !changed
        && !cursor_changed
        && !pointer_changed
        && !heartbeat_due
        && !draft.pending_preview
    {
        return false;
    }
    draft.pending_preview = false;
    let (x_norm, y_norm) = pointer.unzip();
    let _ = actions.send(Action::CalibrationPreview {
        session,
        seam: seam.key.clone(),
        u0: ranges[0],
        u1: ranges[1],
        v0: ranges[2],
        v1: ranges[3],
        cursor,
        x_norm,
        y_norm,
    });
    draft.last_ranges = Some(ranges);
    if cursor.is_some() {
        draft.last_cursor = cursor;
    }
    draft.last_send = Instant::now();
    true
}

fn companion_cursor(
    model: &Model,
    output: u16,
    seam: &CalibrationSeamOverlay,
    session: u64,
) -> Option<f32> {
    model
        .server
        .status
        .visual_cue
        .as_ref()
        .filter(|cue| {
            cue.kind == limina_ipc::VisualCueKind::Calibration
                && cue.output == output
                && cue.side == Some(seam.side)
        })
        .and_then(|cue| cue.calibration)
        .filter(|calibration| calibration.session == session || calibration.session == 0)
        .and_then(|calibration| calibration.cursor)
        .map(|cursor| f32::from(cursor) / 1000.0)
}

fn calibration_cursor_icon(side: limina_proto::Side) -> egui::CursorIcon {
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => egui::CursorIcon::ResizeVertical,
        limina_proto::Side::Top | limina_proto::Side::Bottom => egui::CursorIcon::ResizeHorizontal,
    }
}

#[allow(clippy::too_many_arguments)]
fn source_seam_ui(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    output: &CalibrationOutputOverlay,
    seam: &CalibrationSeamOverlay,
    draft: &mut CalibrationSeamDraft,
    actions: &UnboundedSender<Action>,
    bar_rect: Option<egui::Rect>,
    session: u64,
    companion_cursor: Option<f32>,
) -> (bool, bool) {
    let local_extent = seam.local_extent.max(1.0);
    let remote_extent = seam.remote_extent.max(1.0);
    let side = seam.side;
    let start_norm = draft.values[0] / local_extent;
    let end_norm = draft.values[1] / local_extent;
    let peer_start_norm = draft.values[2] / remote_extent;
    let peer_end_norm = draft.values[3] / remote_extent;
    let (cross_start, cross_end) =
        extrapolate_normalized_span(start_norm, end_norm, peer_start_norm, peer_end_norm);
    let id = |kind: &'static str| {
        egui::Id::new((
            "limina-calibration",
            output.output.id,
            kind,
            seam.side as u8,
            seam.key.clone(),
        ))
    };
    let band_resp = ui.interact(
        side_range_rect(rect, side, cross_start, cross_end, 16.0),
        id("band"),
        egui::Sense::drag(),
    );
    let start_resp = ui.interact(
        line_hit_rect(rect, side, start_norm, OVERLAY_LINE_HIT_THICKNESS),
        id("start"),
        egui::Sense::click_and_drag(),
    );
    let end_resp = ui.interact(
        line_hit_rect(rect, side, end_norm, OVERLAY_LINE_HIT_THICKNESS),
        id("end"),
        egui::Sense::click_and_drag(),
    );
    let hovered = if start_resp.hovered() {
        Some(CalibrationDrag::Start)
    } else if end_resp.hovered() {
        Some(CalibrationDrag::End)
    } else if band_resp.hovered() {
        Some(CalibrationDrag::Band)
    } else {
        None
    };
    let pointer_pos = ui.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()));
    let over_bar = bar_rect
        .zip(pointer_pos)
        .is_some_and(|(bar, pos)| bar.contains(pos));
    let min_span = ((local_extent * 0.1).max(80.0)).min(local_extent);
    let mut escape_consumed = false;
    let mut force_preview = false;

    if let Some(grabbed) = draft.grabbed {
        if ui.input(|input| {
            input.key_pressed(egui::Key::Escape) || input.pointer.secondary_clicked()
        }) {
            if let Some([orig_start, orig_end]) = draft.grab_origin.take() {
                draft.values[0] = orig_start;
                draft.values[1] = orig_end;
            }
            draft.grabbed = None;
            escape_consumed = true;
            force_preview = true;
        } else {
            if !over_bar && let Some(pos) = pointer_pos {
                let along = seek_value(rect, side, pos);
                let prev = (draft.values[0], draft.values[1]);
                match grabbed {
                    CalibrationDrag::Start => {
                        draft.values[0] = (along * local_extent)
                            .clamp(0.0, (draft.values[1] - min_span).max(0.0));
                    }
                    CalibrationDrag::End => {
                        draft.values[1] =
                            (along * local_extent).clamp(draft.values[0] + min_span, local_extent);
                    }
                    CalibrationDrag::Band => {}
                }
                if (draft.values[0], draft.values[1]) != prev {
                    force_preview = false;
                }
            }
            let pin_requested = (!over_bar && ui.input(|input| input.pointer.primary_clicked()))
                || ui.input(|input| {
                    input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
                });
            if pin_requested {
                draft.grabbed = None;
                draft.grab_origin = None;
                force_preview = true;
            }
        }
    } else if draft.drag.is_none() && !over_bar {
        let moved_past_click = ui.input(|input| {
            input
                .pointer
                .press_origin()
                .zip(input.pointer.interact_pos())
                .is_some_and(|(origin, current)| origin.distance(current) >= 4.0)
        });
        if start_resp.clicked() {
            draft.grabbed = Some(CalibrationDrag::Start);
            draft.grab_origin = Some([draft.values[0], draft.values[1]]);
        } else if end_resp.clicked() {
            draft.grabbed = Some(CalibrationDrag::End);
            draft.grab_origin = Some([draft.values[0], draft.values[1]]);
        } else if start_resp.dragged() && moved_past_click {
            draft.drag = Some(CalibrationDrag::Start);
            draft.drag_last = None;
        } else if end_resp.dragged() && moved_past_click {
            draft.drag = Some(CalibrationDrag::End);
            draft.drag_last = None;
        } else if band_resp.drag_started() {
            draft.drag = Some(CalibrationDrag::Band);
            draft.drag_last = None;
        }
        if draft.drag.is_some() && draft.grab_origin.is_none() {
            draft.grab_origin = Some([draft.values[0], draft.values[1]]);
        }
    }

    if draft.drag.is_some()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Escape) || input.pointer.secondary_clicked()
        })
    {
        if let Some([orig_start, orig_end]) = draft.grab_origin.take() {
            draft.values[0] = orig_start;
            draft.values[1] = orig_end;
        }
        draft.drag = None;
        draft.drag_last = None;
        escape_consumed = true;
        force_preview = true;
    } else if let Some(drag) = draft.drag {
        if let Some(pointer) = ui.input(|input| input.pointer.interact_pos()) {
            let along = seek_value(rect, side, pointer);
            match drag {
                CalibrationDrag::Start => {
                    draft.values[0] =
                        (along * local_extent).clamp(0.0, (draft.values[1] - min_span).max(0.0));
                }
                CalibrationDrag::End => {
                    draft.values[1] =
                        (along * local_extent).clamp(draft.values[0] + min_span, local_extent);
                }
                CalibrationDrag::Band => {
                    if let Some(last) = draft.drag_last {
                        let delta = (along - last) * local_extent;
                        let span = draft.values[1] - draft.values[0];
                        let next_start = (draft.values[0] + delta).clamp(0.0, local_extent - span);
                        draft.values[0] = next_start;
                        draft.values[1] = next_start + span;
                    }
                }
            }
            draft.drag_last = Some(along);
        }
        if ui.input(|input| input.pointer.any_released() || !input.pointer.any_down()) {
            draft.drag = None;
            draft.drag_last = None;
            draft.grab_origin = None;
            force_preview = true;
        }
    }

    let active = draft.drag.or(draft.grabbed);
    if active.is_some() || hovered.is_some() {
        ui.ctx().set_cursor_icon(calibration_cursor_icon(side));
    }

    let pointer_moved = ui.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    if pointer_moved || active.is_some() {
        if let Some(pos) =
            ui.input(|input| input.pointer.hover_pos().or(input.pointer.interact_pos()))
        {
            draft.local_cursor = Some(seek_value(rect, side, pos));
            draft.local_owns_cursor = true;
        }
    }
    let local_cursor = if draft.local_owns_cursor {
        draft
            .local_cursor
            .map(|value| (value * 1000.0).round() as u16)
    } else {
        None
    };
    let pointer_norm = pointer_pos.map(|pos| {
        (
            normalize_value(pos.x - rect.min.x, rect.width()),
            normalize_value(pos.y - rect.min.y, rect.height()),
        )
    });
    let sent = send_source_preview(
        draft,
        seam,
        session,
        actions,
        local_cursor,
        pointer_norm,
        force_preview,
    );
    if draft.pending_preview {
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }

    let display_cursor = if draft.local_owns_cursor || active.is_some() {
        draft.local_cursor
    } else {
        companion_cursor.or(draft.local_cursor)
    };
    let anchor_start = draft.values[0] / local_extent;
    let anchor_end = draft.values[1] / local_extent;
    let (cross_start, cross_end) = extrapolate_normalized_span(
        anchor_start,
        anchor_end,
        draft.values[2] / remote_extent,
        draft.values[3] / remote_extent,
    );
    draw_overlay(
        ui,
        rect,
        side,
        OverlayDraw {
            anchor_start,
            anchor_end,
            cross_start,
            cross_end,
            cursor: display_cursor,
            active,
            hovered,
            labels: if seam.local_first {
                ["u0", "u1"]
            } else {
                ["v0", "v1"]
            },
        },
    );
    (escape_consumed, sent)
}

fn draw_remote_overlay(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    remote: &RemoteCalibration,
    hovered: Option<CalibrationDrag>,
) {
    let anchor_start = f32::from(remote.start) / 1000.0;
    let anchor_end = f32::from(remote.end) / 1000.0;
    let (cross_start, cross_end) = extrapolate_normalized_span(
        anchor_start,
        anchor_end,
        f32::from(remote.peer_start) / 1000.0,
        f32::from(remote.peer_end) / 1000.0,
    );
    let active = remote.drag.or(remote.grabbed);
    let cursor = if remote.local_owns_cursor || active.is_some() {
        remote.local_cursor
    } else {
        remote
            .cursor
            .map(|cursor| f32::from(cursor) / 1000.0)
            .or(remote.local_cursor)
    };
    let local_first = remote.key.first.peer == remote.local;
    draw_overlay(
        ui,
        rect,
        remote.side,
        OverlayDraw {
            anchor_start,
            anchor_end,
            cross_start,
            cross_end,
            cursor,
            active,
            hovered,
            labels: if local_first {
                ["u0", "u1"]
            } else {
                ["v0", "v1"]
            },
        },
    );
}

/// Normalized remote pointer position, but only for the output that owns it.
/// Every other overlay returns `None`, so a pointer never leaks across
/// physical outputs.
fn remote_pointer_position(model: &Model, output: u16) -> Option<(u16, u16)> {
    let pointer = model.server.status.calibration_pointer.as_ref()?;
    let owner = parse_peer_id(&pointer.peer)?;
    let local = parse_peer_id(&model.server.status.local_peer_id)?;
    if owner == local {
        return None;
    }
    let topology = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())?;
    let mapped = topology.edges().iter().any(|edge| {
        (edge.from == owner
            && edge.from_output == pointer.output
            && edge.to == local
            && edge.to_output == output)
            || (edge.from == local
                && edge.from_output == output
                && edge.to == owner
                && edge.to_output == pointer.output)
    });
    mapped.then_some((pointer.x_norm, pointer.y_norm))
}

fn draw_remote_pointer(ui: &egui::Ui, rect: egui::Rect, model: &Model, output: u16) {
    let Some((x_norm, y_norm)) = remote_pointer_position(model, output) else {
        return;
    };
    let x = rect.min.x + f32::from(x_norm) / 1000.0 * rect.width();
    let y = rect.min.y + f32::from(y_norm) / 1000.0 * rect.height();
    if !rect.contains(egui::pos2(x, y)) {
        return;
    }
    let halo = egui::Stroke::new(3.0_f32, on_accent());
    let stroke = egui::Stroke::new(1.5_f32, accent_dark());
    let painter = ui.painter();
    for [from, to] in crosshair_segments(rect, egui::pos2(x, y), OVERLAY_DEAD_ZONE_GAP) {
        painter.line_segment([from, to], halo);
        painter.line_segment([from, to], stroke);
    }
    painter.circle_stroke(egui::pos2(x, y), 4.0, halo);
    painter.circle_stroke(egui::pos2(x, y), 4.0, stroke);
}

fn crosshair_segments(rect: egui::Rect, center: egui::Pos2, gap: f32) -> [[egui::Pos2; 2]; 4] {
    let x = center.x.clamp(rect.left(), rect.right());
    let y = center.y.clamp(rect.top(), rect.bottom());
    let gap = gap.max(0.0);
    [
        [
            egui::pos2(rect.left(), y),
            egui::pos2((x - gap).max(rect.left()), y),
        ],
        [
            egui::pos2((x + gap).min(rect.right()), y),
            egui::pos2(rect.right(), y),
        ],
        [
            egui::pos2(x, rect.top()),
            egui::pos2(x, (y - gap).max(rect.top())),
        ],
        [
            egui::pos2(x, (y + gap).min(rect.bottom())),
            egui::pos2(x, rect.bottom()),
        ],
    ]
}

fn remote_overlay_interactions(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    bar_rect: Option<egui::Rect>,
    remote: &mut RemoteCalibration,
    actions: &UnboundedSender<Action>,
) -> (Option<CalibrationDrag>, bool) {
    let start = f32::from(remote.start) / 1000.0;
    let end = f32::from(remote.end) / 1000.0;
    let (cross_start, cross_end) = extrapolate_normalized_span(
        start,
        end,
        f32::from(remote.peer_start) / 1000.0,
        f32::from(remote.peer_end) / 1000.0,
    );
    let band_resp = ui.interact(
        side_range_rect(rect, remote.side, cross_start, cross_end, 16.0),
        egui::Id::new((
            "limina-calibration-remote-band",
            remote.output,
            remote.key.clone(),
        )),
        egui::Sense::drag(),
    );
    let start_resp = ui.interact(
        line_hit_rect(rect, remote.side, start, OVERLAY_LINE_HIT_THICKNESS),
        egui::Id::new((
            "limina-calibration-remote-start",
            remote.output,
            remote.key.clone(),
        )),
        egui::Sense::click_and_drag(),
    );
    let end_resp = ui.interact(
        line_hit_rect(rect, remote.side, end, OVERLAY_LINE_HIT_THICKNESS),
        egui::Id::new((
            "limina-calibration-remote-end",
            remote.output,
            remote.key.clone(),
        )),
        egui::Sense::click_and_drag(),
    );
    let hovered = if start_resp.hovered() {
        Some(CalibrationDrag::Start)
    } else if end_resp.hovered() {
        Some(CalibrationDrag::End)
    } else if band_resp.hovered() {
        Some(CalibrationDrag::Band)
    } else {
        None
    };
    let pointer_pos = ui.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()));
    let over_bar = bar_rect
        .zip(pointer_pos)
        .is_some_and(|(bar, pos)| bar.contains(pos));
    let min_span = ((remote.local_extent * 0.1).max(80.0) / remote.local_extent.max(1.0) * 1000.0)
        .round()
        .clamp(1.0, 1000.0) as u16;
    let mut changed = false;
    let mut escape_consumed = false;

    if let Some(grabbed) = remote.grabbed {
        if ui.input(|input| {
            input.key_pressed(egui::Key::Escape) || input.pointer.secondary_clicked()
        }) {
            if let Some([orig_start, orig_end]) = remote.grab_origin.take() {
                remote.start = orig_start;
                remote.end = orig_end;
                changed = true;
            }
            remote.grabbed = None;
            escape_consumed = true;
        } else {
            if !over_bar && let Some(pos) = pointer_pos {
                let along = seek_value(rect, remote.side, pos);
                let prev = (remote.start, remote.end);
                match grabbed {
                    CalibrationDrag::Start => {
                        remote.start = (along * 1000.0)
                            .round()
                            .clamp(0.0, f32::from(remote.end.saturating_sub(min_span)))
                            as u16;
                    }
                    CalibrationDrag::End => {
                        remote.end = (along * 1000.0).round().clamp(
                            f32::from(remote.start.saturating_add(min_span).min(1000)),
                            1000.0,
                        ) as u16;
                    }
                    CalibrationDrag::Band => {}
                }
                if (remote.start, remote.end) != prev {
                    changed = true;
                }
            }
            let pin_requested = (!over_bar && ui.input(|input| input.pointer.primary_clicked()))
                || ui.input(|input| {
                    input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
                });
            if pin_requested {
                remote.grabbed = None;
                remote.grab_origin = None;
                changed = true;
            }
        }
    } else if remote.drag.is_none() && !over_bar {
        let moved_past_click = ui.input(|input| {
            input
                .pointer
                .press_origin()
                .zip(input.pointer.interact_pos())
                .is_some_and(|(origin, current)| origin.distance(current) >= 4.0)
        });
        if start_resp.clicked() {
            remote.grabbed = Some(CalibrationDrag::Start);
            remote.grab_origin = Some([remote.start, remote.end]);
        } else if end_resp.clicked() {
            remote.grabbed = Some(CalibrationDrag::End);
            remote.grab_origin = Some([remote.start, remote.end]);
        } else if start_resp.dragged() && moved_past_click {
            remote.drag = Some(CalibrationDrag::Start);
            remote.drag_last = None;
        } else if end_resp.dragged() && moved_past_click {
            remote.drag = Some(CalibrationDrag::End);
            remote.drag_last = None;
        } else if band_resp.drag_started() {
            remote.drag = Some(CalibrationDrag::Band);
            remote.drag_last = None;
        }
        if remote.drag.is_some() && remote.grab_origin.is_none() {
            remote.grab_origin = Some([remote.start, remote.end]);
        }
    }

    let mut released = false;
    if remote.drag.is_some()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Escape) || input.pointer.secondary_clicked()
        })
    {
        if let Some([orig_start, orig_end]) = remote.grab_origin.take() {
            remote.start = orig_start;
            remote.end = orig_end;
            changed = true;
        }
        remote.drag = None;
        remote.drag_last = None;
        escape_consumed = true;
    } else if let Some(drag) = remote.drag {
        if let Some(pointer) = ui.input(|input| input.pointer.interact_pos()) {
            let along = seek_value(rect, remote.side, pointer);
            match drag {
                CalibrationDrag::Start => {
                    remote.start = (along * 1000.0)
                        .round()
                        .clamp(0.0, f32::from(remote.end.saturating_sub(min_span)))
                        as u16;
                }
                CalibrationDrag::End => {
                    remote.end = (along * 1000.0).round().clamp(
                        f32::from(remote.start.saturating_add(min_span).min(1000)),
                        1000.0,
                    ) as u16;
                }
                CalibrationDrag::Band => {
                    if let Some(last) = remote.drag_last {
                        let delta = (along - last) * 1000.0;
                        let span = f32::from(remote.end) - f32::from(remote.start);
                        let next_start =
                            (f32::from(remote.start) + delta).clamp(0.0, 1000.0 - span);
                        remote.start = next_start.round() as u16;
                        remote.end = (next_start + span).round() as u16;
                    }
                }
            }
            remote.drag_last = Some(along);
            changed = true;
        }
        if ui.input(|input| input.pointer.any_released() || !input.pointer.any_down()) {
            released = true;
        }
    }

    if released {
        remote.drag = None;
        remote.drag_last = None;
        remote.grab_origin = None;
    }

    let active_gesture = remote.drag.is_some() || remote.grabbed.is_some();
    if active_gesture != remote.gesture_sent {
        let _ = actions.send(Action::CalibrationGesture {
            session: remote.session,
            dragging: active_gesture,
        });
        remote.gesture_sent = active_gesture;
    }
    if active_gesture || hovered.is_some() {
        ui.ctx()
            .set_cursor_icon(calibration_cursor_icon(remote.side));
    }

    let pointer_moved = ui.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    if pointer_moved || active_gesture {
        if let Some(pos) =
            ui.input(|input| input.pointer.hover_pos().or(input.pointer.interact_pos()))
        {
            remote.local_cursor = Some(seek_value(rect, remote.side, pos));
            remote.local_owns_cursor = true;
        }
    }
    let local_cursor = if remote.local_owns_cursor {
        remote
            .local_cursor
            .map(|value| (value * 1000.0).round() as u16)
    } else {
        None
    };
    let cursor_due = local_cursor.is_some()
        && local_cursor != remote.last_sent_cursor
        && remote.last_send.elapsed() >= Duration::from_millis(33);

    let pointer = ui.input(|input| input.pointer.hover_pos().or(input.pointer.interact_pos()));
    let pointer_norm = pointer.map(|pos| {
        (
            normalize_value(pos.x - rect.min.x, rect.width()),
            normalize_value(pos.y - rect.min.y, rect.height()),
        )
    });
    let pointer_changed = pointer_norm.is_some() && remote.last_pointer != pointer_norm;
    let throttled = remote.last_send.elapsed() < Duration::from_millis(33);
    if throttled && !released {
        if changed || cursor_due || pointer_changed {
            remote.pending_preview = true;
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
        return (hovered, escape_consumed);
    }
    if !remote.pending_preview && !changed && !released && !cursor_due && !pointer_changed {
        return (hovered, escape_consumed);
    }
    remote.pending_preview = false;
    let (u0, u1, v0, v1) = if remote.key.first().peer == remote.local {
        (remote.start, remote.end, remote.peer_start, remote.peer_end)
    } else {
        (remote.peer_start, remote.peer_end, remote.start, remote.end)
    };
    let (x_norm, y_norm) = pointer_norm.unzip();
    let _ = actions.send(Action::CalibrationPreview {
        session: remote.session,
        seam: remote.key.clone(),
        u0,
        u1,
        v0,
        v1,
        cursor: local_cursor,
        x_norm,
        y_norm,
    });
    remote.sequence = remote.sequence.saturating_add(1);
    remote.last_send = Instant::now();
    if local_cursor.is_some() {
        remote.last_sent_cursor = local_cursor;
    }
    if pointer_norm.is_some() {
        remote.last_pointer = pointer_norm;
    }
    (hovered, escape_consumed)
}

/// Push the latest held values to the coordinator before a close request, so
/// Save never commits a frame older than the one on screen.
fn flush_preview_frame(model: &mut Model, actions: &UnboundedSender<Action>) {
    let local = parse_peer_id(&model.server.status.local_peer_id);
    let specs = calibration_outputs(model);
    for output in specs {
        match output.role {
            CalibrationOverlayRole::Source => {
                let session = model.calibration.session;
                for seam in &output.seams {
                    let Some(draft) = model.calibration.drafts.get_mut(&seam.key) else {
                        continue;
                    };
                    if draft.initialized_key.as_ref() != Some(&seam.geometry) {
                        continue;
                    }
                    let [u0, u1, v0, v1] = draft_ranges(draft, seam);
                    draft.last_ranges = Some([u0, u1, v0, v1]);
                    let _ = actions.send(Action::CalibrationPreview {
                        session,
                        seam: seam.key.clone(),
                        u0,
                        u1,
                        v0,
                        v1,
                        cursor: draft.last_cursor,
                        x_norm: None,
                        y_norm: None,
                    });
                }
            }
            CalibrationOverlayRole::Target => {
                for seam in &output.seams {
                    let Some(remote) = model.calibration.remotes.get_mut(&seam.key) else {
                        continue;
                    };
                    let (u0, u1, v0, v1) =
                        if remote.key.first().peer == local.unwrap_or(remote.local) {
                            (remote.start, remote.end, remote.peer_start, remote.peer_end)
                        } else {
                            (remote.peer_start, remote.peer_end, remote.start, remote.end)
                        };
                    let _ = actions.send(Action::CalibrationPreview {
                        session: remote.session,
                        seam: remote.key.clone(),
                        u0,
                        u1,
                        v0,
                        v1,
                        cursor: None,
                        x_norm: None,
                        y_norm: None,
                    });
                    remote.sequence = remote.sequence.saturating_add(1);
                }
            }
        }
    }
}

fn calibration_bar(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
) -> Option<egui::Rect> {
    let screen = format!(
        "{} {}",
        t(Key::LayoutCalibrationScreen),
        output.output.id + 1
    );
    let role = output.role;
    let area = egui::Area::new(egui::Id::new(("limina-calibration-bar", output.output.id)))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(card_bg())
                .stroke(egui::Stroke::new(1.0_f32, divider()))
                .corner_radius(2.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(secondary(screen));
                        let session = match role {
                            CalibrationOverlayRole::Source => Some(model.calibration.session),
                            CalibrationOverlayRole::Target => model
                                .calibration
                                .remotes
                                .values()
                                .next()
                                .map(|remote| remote.session),
                        };
                        if AgentApp::primary_button(
                            ui,
                            icons::with_text(Glyph::Check, t(Key::LayoutCalibrationSave)),
                            76.0,
                        )
                        .clicked()
                            && let Some(session) = session
                        {
                            flush_preview_frame(model, actions);
                            let _ = actions.send(Action::RelayCalibration {
                                session,
                                action: "save".to_owned(),
                            });
                        }
                        if AgentApp::secondary_button(
                            ui,
                            icons::with_text(Glyph::Refresh, t(Key::LayoutCalibrationReset)),
                            86.0,
                        )
                        .clicked()
                            && let Some(session) = session
                        {
                            let _ = actions.send(Action::RelayCalibration {
                                session,
                                action: "reset".to_owned(),
                            });
                        }
                        if AgentApp::ghost_button(
                            ui,
                            icons::with_text(Glyph::Close, t(Key::LayoutCalibrationCancel)),
                        )
                        .clicked()
                        {
                            match role {
                                CalibrationOverlayRole::Source => {
                                    finish_source_session(model, actions);
                                }
                                CalibrationOverlayRole::Target => {
                                    clear_remote_calibrations(model, actions, true);
                                }
                            }
                        }
                        if let Some(notice) = model.notice.as_deref() {
                            ui.label(
                                egui::RichText::new(notice)
                                    .size(SECONDARY_SIZE)
                                    .color(error_tone()),
                            );
                        } else if let Some(error) = model.server.status.calibration_error.as_deref()
                        {
                            ui.label(
                                egui::RichText::new(error)
                                    .size(SECONDARY_SIZE)
                                    .color(error_tone()),
                            );
                        }
                    });
                });
        });
    Some(area.response.rect)
}

/// Handle session timeouts, peer close requests, and the shared drag gesture.
/// Called once per frame after the output overlays have run.
pub(crate) fn calibration_overlay_tick(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.calibration.open {
        if model.calibration.last.elapsed() >= Duration::from_secs(600) {
            finish_source_session(model, actions);
        } else {
            let cue_active = model
                .server
                .status
                .visual_cue
                .as_ref()
                .is_some_and(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration);
            if model.calibration.any_previewed()
                && !cue_active
                && model.calibration.last_cue_seen.elapsed() > Duration::from_millis(750)
            {
                finish_source_session(model, actions);
            }
        }
        if model.calibration.open {
            let request = model
                .server
                .status
                .calibration_request
                .clone()
                .filter(|request| request.session == model.calibration.session);
            if let Some(request) = request {
                match request.action.as_str() {
                    "save" | "reset" => {
                        if request.action == "save" {
                            flush_preview_frame(model, actions);
                        }
                        let _ = actions.send(Action::RelayCalibration {
                            session: request.session,
                            action: request.action.clone(),
                        });
                    }
                    "cancel" => model.calibration.finish(actions),
                    _ => {}
                }
            }
        }
    }
    let active = model.calibration.any_gesture();
    if active != model.calibration.gesture_sent {
        let session = model.calibration.session;
        if session != 0 {
            let _ = actions.send(Action::CalibrationGesture {
                session,
                dragging: active,
            });
        }
        model.calibration.gesture_sent = active;
    }
}

/// Render one output's overlay in its own native window (or in the Wayland
/// fallback main window). Returns true when the shared session is terminal
/// and every overlay must disappear.
pub(crate) fn calibration_output_ui(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
    close_requested: bool,
) -> bool {
    if close_requested {
        match output.role {
            CalibrationOverlayRole::Source => finish_source_session(model, actions),
            CalibrationOverlayRole::Target => clear_remote_calibrations(model, actions, true),
        }
        return true;
    }
    let active = match output.role {
        CalibrationOverlayRole::Source => model.calibration.open && !output.seams.is_empty(),
        CalibrationOverlayRole::Target => model.calibration.remotes_active(),
    };
    if !active {
        return true;
    }
    if output.role == CalibrationOverlayRole::Source {
        initialize_source_output(model, output);
    }
    let bar_rect = calibration_bar(ctx, model, actions, output);
    let still_active = match output.role {
        CalibrationOverlayRole::Source => model.calibration.open,
        CalibrationOverlayRole::Target => model.calibration.remotes_active(),
    };
    if !still_active {
        return true;
    }
    let session = model.calibration.session;
    let mut finished = false;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            draw_overlay_background(ui, rect);
            match output.role {
                CalibrationOverlayRole::Source => {
                    let escape_pressed = ui.input(|input| input.key_pressed(egui::Key::Escape));
                    let mut escape_consumed = false;
                    for seam in &output.seams {
                        let companion = companion_cursor(model, output.output.id, seam, session);
                        let draft = model.calibration.draft_mut(&seam.key);
                        let (consumed, sent) = source_seam_ui(
                            ui, rect, output, seam, draft, actions, bar_rect, session, companion,
                        );
                        escape_consumed |= consumed;
                        if sent {
                            model.calibration.last_send = Instant::now();
                        }
                    }
                    if escape_pressed && !escape_consumed {
                        finish_source_session(model, actions);
                        finished = true;
                    }
                }
                CalibrationOverlayRole::Target => {
                    if !model.calibration.remotes_active() {
                        finished = true;
                        return;
                    }
                    let escape_pressed = ui.input(|input| input.key_pressed(egui::Key::Escape));
                    let mut escape_consumed = false;
                    for seam in &output.seams {
                        let Some(remote) = model.calibration.remotes.get_mut(&seam.key) else {
                            continue;
                        };
                        let (hovered, consumed) =
                            remote_overlay_interactions(ui, rect, bar_rect, remote, actions);
                        escape_consumed |= consumed;
                        draw_remote_overlay(ui, rect, remote, hovered);
                    }
                    if escape_pressed && !escape_consumed {
                        clear_remote_calibrations(model, actions, true);
                        finished = true;
                    }
                }
            }
            if !finished {
                draw_remote_pointer(ui, rect, model, output.output.id);
            }
        });
    if ctx.input(|input| {
        input.pointer.any_down()
            || input.pointer.delta() != egui::Vec2::ZERO
            || input.key_pressed(egui::Key::Escape)
    }) {
        model.calibration.last = Instant::now();
    }
    if finished {
        return true;
    }
    match output.role {
        CalibrationOverlayRole::Source => !model.calibration.open,
        CalibrationOverlayRole::Target => !model.calibration.remotes_active(),
    }
}

/// Wayland fallback: one fullscreen main-window overlay for the first
/// participating output. Windows/X11 never call this; their shell creates one
/// native window per output instead.
pub(crate) fn fallback_calibration_overlay(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let outputs = calibration_outputs(model);
    let Some(output) = outputs.first() else {
        if model.calibration.open {
            finish_source_session(model, actions);
        }
        if model.calibration.remotes_active() {
            clear_remote_calibrations(model, actions, false);
        }
        return;
    };
    apply_fallback_viewport(
        ctx,
        &mut model.calibration,
        &output.output,
        model.normal_window_size,
    );
    calibration_output_ui(ctx, model, actions, output, false);
    calibration_overlay_tick(model, actions);
    if model.calibration.open || model.calibration.remotes_active() {
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

    #[test]
    fn calibration_overlay_renders_one_output_and_sends_an_initial_preview() {
        let mut model = multi_device_model();
        let remote = limina_proto::PeerId([2; 16]);
        let local_output = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![local_output.clone()],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(remote),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.calibration.begin();
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("missing overlay source");
        assert_eq!(output.output.id, 0);
        assert_eq!(output.role, CalibrationOverlayRole::Source);
        assert_eq!(output.seams.len(), 1);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let full_output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                calibration_output_ui(ctx, &mut model, &actions, &output, false);
            },
        );
        assert!(
            !full_output.shapes.is_empty(),
            "calibration overlay drew no shapes"
        );
        assert!(
            !model.calibration.fallback_applied,
            "multi-output rendering must not touch the Wayland viewport fallback"
        );
        let mut preview = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::CalibrationPreview { .. }) {
                preview = true;
            }
        }
        assert!(preview, "calibration overlay did not send a preview");
        assert_eq!(
            limina_proto::PeerId([1; 16]),
            parse_peer_id(&model.server.status.local_peer_id).unwrap()
        );
    }

    #[test]
    fn calibration_overlay_can_render_a_remote_preview() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        let test_output = model.server.status.layout.as_ref().expect("layout").outputs[0].clone();
        insert_remote(
            &mut model,
            RemoteCalibration {
                output: 0,
                side: limina_proto::Side::Right,
                start: 200,
                end: 800,
                cursor: Some(500),
                sequence: 7,
                peer_start: 0,
                peer_end: 1000,
                key: limina_layout::SeamKey::new(
                    limina_layout::SeamEnd {
                        peer: limina_proto::PeerId([2; 16]),
                        output: 0,
                        side: limina_proto::Side::Left,
                    },
                    limina_layout::SeamEnd {
                        peer: limina_proto::PeerId([1; 16]),
                        output: 0,
                        side: limina_proto::Side::Right,
                    },
                ),
                geometry: limina_proto::GeometryFingerprint::new(
                    "test",
                    &test_output,
                    &test_output,
                ),
                session: 7,
                local: limina_proto::PeerId([1; 16]),
                local_extent: 600.0,
                remote_extent: 1080.0,
                drag: None,
                drag_last: None,
                grabbed: None,
                grab_origin: None,
                gesture_sent: false,
                last_send: std::time::Instant::now(),
                local_cursor: None,
                local_owns_cursor: false,
                last_sent_cursor: None,
                pending_preview: false,
                last_pointer: None,
                last_seen: std::time::Instant::now(),
            },
        );
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("missing target overlay");
        assert_eq!(output.role, CalibrationOverlayRole::Target);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let full_output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                calibration_output_ui(ctx, &mut model, &actions, &output, false);
            },
        );
        assert!(!full_output.shapes.is_empty());
        assert!(model.calibration.remotes_active());
        let mut echoed = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::CalibrationPreview { .. }) {
                echoed = true;
            }
        }
        assert!(!echoed, "passive target must not echo calibration previews");
    }

    #[test]
    fn remote_escape_closes_and_notifies_source() {
        let mut model = multi_device_model();
        let output = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        insert_remote(
            &mut model,
            RemoteCalibration {
                output: 0,
                side: limina_proto::Side::Right,
                start: 200,
                end: 800,
                peer_start: 0,
                peer_end: 1000,
                cursor: Some(500),
                sequence: 7,
                key: limina_layout::SeamKey::new(
                    limina_layout::SeamEnd {
                        peer: limina_proto::PeerId([2; 16]),
                        output: 0,
                        side: limina_proto::Side::Left,
                    },
                    limina_layout::SeamEnd {
                        peer: limina_proto::PeerId([1; 16]),
                        output: 0,
                        side: limina_proto::Side::Right,
                    },
                ),
                geometry: limina_proto::GeometryFingerprint::new("test", &output, &output),
                session: 41,
                local: limina_proto::PeerId([1; 16]),
                local_extent: 600.0,
                remote_extent: 1080.0,
                drag: None,
                drag_last: None,
                grabbed: None,
                grab_origin: None,
                gesture_sent: true,
                last_send: std::time::Instant::now(),
                local_cursor: None,
                local_owns_cursor: false,
                last_sent_cursor: None,
                pending_preview: false,
                last_pointer: None,
                last_seen: std::time::Instant::now(),
            },
        );
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        clear_remote_calibrations(&mut model, &actions, true);
        assert!(model.calibration.remotes.is_empty());
        let mut gesture = false;
        let mut cancel = false;
        while let Ok(action) = received.try_recv() {
            match action {
                Action::CalibrationGesture { dragging, .. } => gesture = !dragging,
                Action::RelayCalibration { session, action } => {
                    cancel = session == 41 && action == "cancel";
                }
                _ => {}
            }
        }
        assert!(gesture, "close must release a held drag gesture");
        assert!(cancel, "close must ask the source to cancel");
    }

    #[test]
    fn remote_overlay_uses_the_source_session() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.server.status.visual_cue = Some(limina_ipc::VisualCue::calibration(
            9,
            0,
            limina_proto::Side::Right,
            limina_ipc::VisualCalibration {
                session: 42,
                start: 100,
                end: 900,
                cursor: Some(500),
                peer_start: Some(150),
                peer_end: Some(850),
            },
        ));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        sync_remote_calibration(&mut model, &actions);
        let remote = model
            .calibration
            .remotes
            .values()
            .next()
            .expect("remote preview");
        assert_eq!(remote.session, 42);
        assert_eq!(remote.start, 100);
        assert_eq!(remote.peer_start, 150);
    }

    #[test]
    fn remote_cues_accumulate_one_passive_overlay_per_output() {
        let local = limina_proto::PeerId([1; 16]);
        let peer = limina_proto::PeerId([2; 16]);
        let output = |id, x, y, width, height| limina_proto::OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let edge = |from, from_output, side, to, to_output| limina_proto::TopologyEdge {
            from,
            from_output,
            side,
            to,
            to_output,
        };
        let announce = limina_proto::TopologyAnnounce {
            revision: 1,
            author: local,
            nodes: vec![
                limina_proto::TopologyNode {
                    peer: local,
                    name: "local".to_owned(),
                    x: 0,
                    y: 0,
                    presence: limina_proto::NodePresence::Active,
                },
                limina_proto::TopologyNode {
                    peer,
                    name: "peer".to_owned(),
                    x: 1920,
                    y: 0,
                    presence: limina_proto::NodePresence::Active,
                },
            ],
            edges: vec![
                edge(local, 0, limina_proto::Side::Right, peer, 0),
                edge(peer, 0, limina_proto::Side::Left, local, 0),
                edge(local, 1, limina_proto::Side::Right, peer, 1),
                edge(peer, 1, limina_proto::Side::Left, local, 1),
            ],
            aligned: false,
            alignments: Vec::new(),
        };
        let mut model = multi_device_model();
        model.server.status.topology = Some(announce);
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(0, 0, 0, 1920, 1080), output(1, 0, 1080, 1920, 1080)],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(peer),
            revision: 1,
            outputs: vec![output(0, 0, 0, 1920, 1080), output(1, 0, 0, 1920, 1080)],
        }];
        let calibration = |session| limina_ipc::VisualCalibration {
            session,
            start: 100,
            end: 900,
            cursor: None,
            peer_start: Some(150),
            peer_end: Some(850),
        };
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        model.server.status.visual_cue = Some(limina_ipc::VisualCue::calibration(
            9,
            0,
            limina_proto::Side::Right,
            calibration(42),
        ));
        sync_remote_calibration(&mut model, &actions);
        assert_eq!(model.calibration.remotes.len(), 1);
        model.server.status.visual_cue = Some(limina_ipc::VisualCue::calibration(
            10,
            1,
            limina_proto::Side::Right,
            calibration(42),
        ));
        sync_remote_calibration(&mut model, &actions);
        assert_eq!(model.calibration.remotes.len(), 2);

        let outputs = calibration_outputs(&model);
        assert_eq!(outputs.len(), 2);
        assert!(
            outputs
                .iter()
                .all(|candidate| candidate.role == CalibrationOverlayRole::Target)
        );
        assert_eq!(outputs[0].output.id, 0);
        assert_eq!(outputs[1].output.id, 1);
        assert_eq!(outputs[0].seams.len(), 1);
        assert_eq!(outputs[1].seams.len(), 1);
        assert_ne!(outputs[0].seams[0].key, outputs[1].seams[0].key);
    }

    #[test]
    fn anchor_extrapolation_maps_full_edge_and_physical_dead_zones() {
        let anchors = default_overlay_anchors(1920.0, 1080.0);
        let span = extrapolate_crossable_span(
            f64::from(anchors[0]),
            f64::from(anchors[1]),
            f64::from(anchors[2]),
            f64::from(anchors[3]),
            1920.0,
            1080.0,
        )
        .expect("full edge span");
        assert_eq!(span, (0.0, 1920.0, 0.0, 1080.0));

        let unequal = extrapolate_crossable_span(300.0, 700.0, 100.0, 500.0, 1000.0, 600.0)
            .expect("unequal monitor span");
        assert_eq!(unequal, (200.0, 800.0, 0.0, 600.0));

        let roundtrip_anchors = anchors_from_saved_span(unequal.0, unequal.1, unequal.2, unequal.3);
        let roundtrip = extrapolate_crossable_span(
            f64::from(roundtrip_anchors[0]),
            f64::from(roundtrip_anchors[1]),
            f64::from(roundtrip_anchors[2]),
            f64::from(roundtrip_anchors[3]),
            1000.0,
            600.0,
        )
        .expect("roundtrip span");
        assert!((roundtrip.0 - 200.0).abs() < 1e-4);
        assert!((roundtrip.1 - 800.0).abs() < 1e-4);
        assert!((roundtrip.2 - 0.0).abs() < 1e-4);
        assert!((roundtrip.3 - 600.0).abs() < 1e-4);
    }

    #[test]
    fn anchor_line_click_to_grab_move_pin_and_escape_restore() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.calibration.begin();
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("missing overlay output");
        let key = output.seams[0].key.clone();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let run_frame = |model: &mut Model, time: f64, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    calibration_output_ui(ctx, model, &actions, &output, false);
                },
            );
        };

        run_frame(&mut model, 0.0, Vec::new());
        {
            let draft = model.calibration.draft(&key).expect("seam draft");
            assert_eq!(draft.values[0], 150.0);
            assert_eq!(draft.values[1], 450.0);
        }

        let line1_pos = egui::pos2(400.0, 150.0);
        run_frame(&mut model, 0.02, vec![egui::Event::PointerMoved(line1_pos)]);
        run_frame(
            &mut model,
            0.05,
            vec![egui::Event::PointerButton {
                pos: line1_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_frame(
            &mut model,
            0.10,
            vec![egui::Event::PointerButton {
                pos: line1_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            model
                .calibration
                .draft(&key)
                .and_then(|draft| draft.grabbed),
            Some(CalibrationDrag::Start)
        );

        let moved_pos = egui::pos2(400.0, 210.0);
        run_frame(&mut model, 0.15, vec![egui::Event::PointerMoved(moved_pos)]);
        assert!((model.calibration.draft(&key).expect("draft").values[0] - 210.0).abs() < 1.0);

        run_frame(
            &mut model,
            0.20,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            model.calibration.open,
            "Escape while grabbed must not close overlay"
        );
        {
            let draft = model.calibration.draft(&key).expect("seam draft");
            assert_eq!(draft.grabbed, None);
            assert_eq!(draft.values[0], 150.0);
        }

        run_frame(&mut model, 0.22, vec![egui::Event::PointerMoved(line1_pos)]);
        run_frame(
            &mut model,
            0.25,
            vec![egui::Event::PointerButton {
                pos: line1_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_frame(
            &mut model,
            0.30,
            vec![egui::Event::PointerButton {
                pos: line1_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            model
                .calibration
                .draft(&key)
                .and_then(|draft| draft.grabbed),
            Some(CalibrationDrag::Start)
        );

        run_frame(&mut model, 0.33, vec![egui::Event::PointerMoved(moved_pos)]);
        run_frame(
            &mut model,
            0.35,
            vec![egui::Event::PointerButton {
                pos: moved_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_frame(
            &mut model,
            0.40,
            vec![egui::Event::PointerButton {
                pos: moved_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let draft = model.calibration.draft(&key).expect("seam draft");
        assert_eq!(draft.grabbed, None);
        assert!((draft.values[0] - 210.0).abs() < 1.0);
    }

    #[test]
    fn dragging_escape_restores_the_pre_drag_values() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.calibration.begin();
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("missing overlay output");
        let key = output.seams[0].key.clone();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let run_frame = |model: &mut Model, time: f64, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    calibration_output_ui(ctx, model, &actions, &output, false);
                },
            );
        };
        run_frame(&mut model, 0.0, Vec::new());
        let origin = egui::pos2(400.0, 150.0);
        run_frame(&mut model, 0.02, vec![egui::Event::PointerMoved(origin)]);
        run_frame(
            &mut model,
            0.05,
            vec![egui::Event::PointerButton {
                pos: origin,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_frame(
            &mut model,
            0.10,
            vec![egui::Event::PointerMoved(egui::pos2(400.0, 250.0))],
        );
        {
            let draft = model.calibration.draft(&key).expect("seam draft");
            assert_eq!(draft.drag, Some(CalibrationDrag::Start));
            assert!((draft.values[0] - 250.0).abs() < 1.0);
        }
        run_frame(
            &mut model,
            0.15,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let draft = model.calibration.draft(&key).expect("seam draft");
        assert!(
            model.calibration.open,
            "cancelling a drag must not end the session"
        );
        assert_eq!(draft.drag, None);
        assert_eq!(draft.values[0], 150.0);
    }

    #[test]
    fn per_seam_preview_keeps_heartbeat_and_the_last_coalesced_frame() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.calibration.begin();
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("missing overlay output");
        initialize_source_output(&mut model, &output);
        let seam = output.seams[0].clone();
        let session = model.calibration.session;
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        {
            let draft = model.calibration.draft_mut(&seam.key);
            assert!(send_source_preview(
                draft, &seam, session, &actions, None, None, false
            ));
        }
        assert!(matches!(
            received.try_recv(),
            Ok(Action::CalibrationPreview { .. })
        ));
        {
            let draft = model.calibration.draft_mut(&seam.key);
            draft.last_send = Instant::now() - Duration::from_millis(350);
            assert!(send_source_preview(
                draft, &seam, session, &actions, None, None, false
            ));
        }
        assert!(
            matches!(received.try_recv(), Ok(Action::CalibrationPreview { .. })),
            "idle overlay must still emit keepalive heartbeats so the daemon cue does not expire"
        );
        {
            let draft = model.calibration.draft_mut(&seam.key);
            draft.values[0] = 200.0;
            assert!(
                !send_source_preview(draft, &seam, session, &actions, None, None, false),
                "a frame inside the 30 Hz window must be coalesced"
            );
            assert!(draft.pending_preview);
            draft.last_send = Instant::now() - Duration::from_millis(40);
            assert!(
                send_source_preview(draft, &seam, session, &actions, None, None, false),
                "the final coalesced frame must not be dropped"
            );
            assert!(!draft.pending_preview);
        }
        match received.try_recv() {
            Ok(Action::CalibrationPreview { u0, .. }) => assert_eq!(u0, 333),
            other => panic!("missing final preview, got {other:?}"),
        }
    }

    #[test]
    fn calibration_overlay_uses_only_the_accent_family() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                draw_overlay(
                    ui,
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 240.0)),
                    limina_proto::Side::Right,
                    OverlayDraw {
                        anchor_start: 0.3,
                        anchor_end: 0.7,
                        cross_start: 0.25,
                        cross_end: 0.75,
                        cursor: Some(0.5),
                        active: None,
                        hovered: None,
                        labels: ["A", "B"],
                    },
                );
            });
        });
        let mut colors = Vec::new();
        fn collect(shape: &egui::Shape, colors: &mut Vec<egui::Color32>) {
            match shape {
                egui::Shape::Rect(rect) => colors.push(rect.fill),
                egui::Shape::LineSegment { stroke, .. } => colors.push(stroke.color),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, colors);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut colors);
        }
        assert!(colors.contains(&accent()));
        assert!(colors.contains(&on_accent()));
        for legacy in [
            egui::Color32::from_rgb(76, 132, 168),
            egui::Color32::from_rgb(238, 158, 66),
        ] {
            assert!(!colors.contains(&legacy), "legacy overlay color remains");
        }
    }

    #[test]
    fn calibration_finish_clears_state_and_sends_cleanup_once() {
        let mut state = CalibrationUi::default();
        state.begin();
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let session = state.session;
        state.finish(&actions);
        state.finish(&actions);
        assert!(!state.open);
        assert_eq!(state.session, 0);
        assert!(matches!(
            receiver.try_recv(),
            Ok(Action::CalibrationEnd { session: ended }) if ended == session
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn uncalibrated_seam_defaults_to_the_centered_half_edge() {
        assert_eq!(
            default_overlay_anchors(1920.0, 1080.0),
            [480.0, 1440.0, 270.0, 810.0]
        );
        assert_eq!(default_overlay_anchors(0.0, 0.0), [0.25, 0.75, 0.25, 0.75]);
    }

    fn insert_remote(model: &mut Model, remote: RemoteCalibration) {
        model.calibration.remotes.insert(remote.key.clone(), remote);
    }

    fn collect_shape_texts(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => {
                texts.push(icons::strip_label(text.galley.text()).to_owned());
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_shape_texts(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn collect_shape_text_centers(shape: &egui::Shape, texts: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => texts.push((
                icons::strip_label(text.galley.text()).to_owned(),
                text.pos + text.galley.size() / 2.0,
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect_shape_text_centers(shape, texts);
                }
            }
            _ => {}
        }
    }

    fn layout_frame(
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
                        layout_view(ui, model, actions);
                    });
                });
            },
        )
    }

    fn output_text_centers(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_shape_text_centers(&clipped.shape, &mut centers);
        }
        centers
    }

    fn click_at(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        pos: egui::Pos2,
    ) -> egui::FullOutput {
        let modifiers = egui::Modifiers::default();
        layout_frame(
            ctx,
            screen,
            model,
            actions,
            vec![egui::Event::PointerMoved(pos)],
        );
        layout_frame(
            ctx,
            screen,
            model,
            actions,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
        );
        layout_frame(
            ctx,
            screen,
            model,
            actions,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
        )
    }

    fn render_layout_texts(model: &mut Model, actions: &UnboundedSender<Action>) -> Vec<String> {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, model, actions, Vec::new());
            texts.clear();
            for clipped in &output.shapes {
                collect_shape_texts(&clipped.shape, &mut texts);
            }
        }
        texts
    }

    #[test]
    fn single_device_detection_requires_only_the_local_node() {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let topology = limina_layout::Topology::empty(local, "Studio");
        assert!(is_single_device_network(topology.nodes(), Some(local)));
        assert!(!is_single_device_network(topology.nodes(), None));
        assert!(!is_single_device_network(topology.nodes(), Some(remote)));
        let mut multi = topology.clone();
        multi.upsert_node(remote, "Laptop").expect("remote");
        assert!(!is_single_device_network(multi.nodes(), Some(local)));
    }

    #[test]
    fn legend_and_long_device_name_helpers_are_localized_and_safe() {
        let entries = legend_entries();
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].0, entries[1].0);
        for lang in [i18n::Lang::En, i18n::Lang::Zh] {
            let connected = i18n::text(lang, Key::LayoutLegendConnected);
            let unplaced = i18n::text(lang, Key::LayoutLegendUnplaced);
            assert!(!connected.is_empty());
            assert!(!unplaced.is_empty());
            assert_ne!(connected, unplaced);
        }
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 110.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    layout_legend(ui);
                });
            },
        );
        crate::ui::assert_text_fits_horizontally(&output, "narrow layout legend");
        let rendered = output_text_centers(&output);
        for key in [Key::LayoutLegendConnected, Key::LayoutLegendUnplaced] {
            let labels = [
                i18n::text(i18n::Lang::En, key),
                i18n::text(i18n::Lang::Zh, key),
            ];
            assert!(
                rendered
                    .iter()
                    .any(|(text, _)| labels.contains(&text.as_str())),
                "rendered legend is missing {key:?}: {rendered:?}"
            );
        }
        let mut solid = 0;
        let mut dashed = 0;
        for clipped in &output.shapes {
            count_legend_strokes(&clipped.shape, &mut solid, &mut dashed);
        }
        assert!(solid >= 1, "solid connected-edge swatch missing");
        assert!(dashed >= 4, "dashed unplaced/dimmed swatch missing");
        let local = limina_proto::PeerId([1; 16]);
        let long_name = "Studio workstation with a very long descriptive name";
        let topology = limina_layout::Topology::empty(local, long_name);
        let label = topology_name(&topology, local);
        assert!(label.ends_with('…'));
        assert!(label.chars().count() <= 25);
    }

    fn count_legend_strokes(shape: &egui::Shape, solid: &mut usize, dashed: &mut usize) {
        match shape {
            egui::Shape::LineSegment { stroke, .. } => {
                if stroke.color == accent() && stroke.width >= 2.0 {
                    *solid += 1;
                } else if stroke.color == muted_tone() && stroke.width <= 1.0 {
                    *dashed += 1;
                }
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    count_legend_strokes(shape, solid, dashed);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn copy_button_publishes_the_id_and_sets_the_notice() {
        let (mut model, _) = single_device_model();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        for _ in 0..2 {
            let _ = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        }
        let id = peer_hex(limina_proto::PeerId([1; 16]));
        let response = ctx
            .read_response(egui::Id::new(("copy-id-button", id.as_str())))
            .expect("copy button should be rendered and hit-testable");
        let output = click_at(&ctx, screen, &mut model, &actions, response.rect.center());
        assert!(
            output.platform_output.commands.iter().any(
                |command| matches!(command, egui::OutputCommand::CopyText(text) if text == &id)
            )
        );
        let expected = [
            i18n::text(i18n::Lang::En, Key::CommonCopied),
            i18n::text(i18n::Lang::Zh, Key::CommonCopied),
        ];
        assert!(
            model
                .notice
                .as_deref()
                .is_some_and(|notice| expected.contains(&notice))
        );
    }

    fn single_device_model() -> (Model, Vec<String>) {
        let local = limina_proto::PeerId([1; 16]);
        let topology = limina_layout::Topology::empty(local, "Studio");
        let announce = topology.announcement();
        let model = Model {
            server: ServerState {
                status: limina_ipc::Status {
                    local_peer_id: peer_hex(local),
                    local_name: Some("Studio".to_owned()),
                    presence: "active".to_owned(),
                    connected: true,
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: Some(announce.clone()),
                    }],
                    topology: Some(announce),
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        let unassigned = vec![
            i18n::text(i18n::Lang::En, Key::CommonUnassigned).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::CommonUnassigned).to_owned(),
        ];
        (model, unassigned)
    }

    #[test]
    fn single_device_layout_hides_neighbor_grid_and_offers_add_and_rename() {
        let (mut model, unassigned) = single_device_model();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let texts = render_layout_texts(&mut model, &actions);
        assert!(
            !texts.iter().any(|text| unassigned.contains(text)),
            "single-device layout should not render neighbor dropdowns: {texts:?}"
        );
        let only_device = [
            i18n::text(i18n::Lang::En, Key::LayoutOnlyThisDevice),
            i18n::text(i18n::Lang::Zh, Key::LayoutOnlyThisDevice),
        ];
        assert!(
            texts
                .iter()
                .any(|text| only_device.contains(&text.as_str())),
            "single-device card title missing: {texts:?}"
        );
        let add_device = [
            i18n::text(i18n::Lang::En, Key::CommonAddDevice),
            i18n::text(i18n::Lang::Zh, Key::CommonAddDevice),
        ];
        assert!(
            texts.iter().any(|text| add_device.contains(&text.as_str())),
            "single-device Add device action missing: {texts:?}"
        );
        let rename = [
            i18n::text(i18n::Lang::En, Key::CommonRename),
            i18n::text(i18n::Lang::Zh, Key::CommonRename),
        ];
        assert!(
            texts.iter().any(|text| rename.contains(&text.as_str())),
            "single-device rename path missing: {texts:?}"
        );
    }

    #[test]
    fn pending_reconnect_disables_layout_reconnect_and_keeps_add_device_usable() {
        let (mut model, _) = single_device_model();
        model.pending_action = Some(crate::model::PendingAction::Reconnect);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let working = [
            i18n::text(i18n::Lang::En, Key::CommonWorking),
            i18n::text(i18n::Lang::Zh, Key::CommonWorking),
        ];
        let reconnect = [
            i18n::text(i18n::Lang::En, Key::CommonReconnect),
            i18n::text(i18n::Lang::Zh, Key::CommonReconnect),
        ];
        let add_device = [
            i18n::text(i18n::Lang::En, Key::CommonAddDevice),
            i18n::text(i18n::Lang::Zh, Key::CommonAddDevice),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        assert!(
            centers
                .iter()
                .any(|(text, _)| working.contains(&text.as_str())),
            "pending Reconnect should render the working indicator: {centers:?}"
        );
        let reconnect_pos = centers
            .iter()
            .filter(|(text, _)| reconnect.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("layout Reconnect control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, reconnect_pos);
        let mut actions_seen = Vec::new();
        while let Ok(action) = received.try_recv() {
            actions_seen.push(action);
        }
        assert!(
            !actions_seen
                .iter()
                .any(|action| matches!(action, Action::Reconnect)),
            "pending Reconnect button dispatched a duplicate"
        );
        let add_pos = centers
            .iter()
            .filter(|(text, _)| add_device.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("Add device action missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, add_pos);
        let mut paired = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::Pair) {
                paired = true;
            }
        }
        assert!(
            paired,
            "unrelated Add device action was disabled by pending Reconnect"
        );
    }

    #[test]
    fn headless_away_and_leave_require_confirmation() {
        let (mut model, _) = single_device_model();
        model.server.status.local_input_present = Some(false);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let away = [
            i18n::text(i18n::Lang::En, Key::StatusAway),
            i18n::text(i18n::Lang::Zh, Key::StatusAway),
        ];
        let leave = [
            i18n::text(i18n::Lang::En, Key::CommonLeaveNetwork),
            i18n::text(i18n::Lang::Zh, Key::CommonLeaveNetwork),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let away_pos = centers
            .iter()
            .filter(|(text, _)| away.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("Away control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, away_pos);
        assert!(matches!(
            model.confirm,
            Some(ConfirmKind::HeadlessAway { .. })
        ));
        assert!(
            !received
                .try_recv()
                .is_ok_and(|action| matches!(action, Action::Away)),
            "headless Away must wait for confirmation"
        );
        model.confirm = None;
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let leave_pos = centers
            .iter()
            .filter(|(text, _)| leave.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("Leave network control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, leave_pos);
        assert!(matches!(
            model.confirm,
            Some(ConfirmKind::HeadlessLeave { .. })
        ));
        assert!(
            !received
                .try_recv()
                .is_ok_and(|action| matches!(action, Action::NetworkLeave(_))),
            "headless Leave network must wait for confirmation"
        );
    }

    #[test]
    fn layout_add_device_button_opens_pairing() {
        let (mut model, _) = single_device_model();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let add_device = [
            i18n::text(i18n::Lang::En, Key::CommonAddDevice),
            i18n::text(i18n::Lang::Zh, Key::CommonAddDevice),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let pos = centers
            .iter()
            .filter(|(text, _)| add_device.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("Add device action is missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, pos);
        let mut paired = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::Pair) {
                paired = true;
            }
        }
        assert!(paired, "layout Add device button did not send Action::Pair");
    }

    #[test]
    fn single_device_rename_button_uses_existing_set_device_name_path() {
        let (mut model, _) = single_device_model();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let rename = [
            i18n::text(i18n::Lang::En, Key::CommonRename),
            i18n::text(i18n::Lang::Zh, Key::CommonRename),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let rename_pos = centers
            .iter()
            .filter(|(text, _)| rename.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .max_by(|a, b| a.y.total_cmp(&b.y))
            .expect("single-device Rename control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, rename_pos);
        assert!(
            model.draft.device_name_draft.is_some(),
            "Rename did not open the editor"
        );
        model.draft.device_name_draft = Some("Studio 2".to_owned());
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let save = [
            i18n::text(i18n::Lang::En, Key::CommonSave),
            i18n::text(i18n::Lang::Zh, Key::CommonSave),
        ];
        let save_pos = centers
            .iter()
            .filter(|(text, _)| save.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("single-device Save control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        let mut renamed = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::SetDeviceName(name) if name == "Studio 2") {
                renamed = true;
            }
        }
        assert!(
            renamed,
            "single-device Rename save did not send Action::SetDeviceName"
        );
    }

    fn multi_device_model() -> Model {
        let (mut model, _) = single_device_model();
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "Studio");
        topology.upsert_node(remote, "desk").expect("remote node");
        let mut announce = topology
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .expect("edge");
        announce.revision = 2;
        model.server.status.topology = Some(announce.clone());
        if let Some(network) = model.server.status.networks.first_mut() {
            network.topology = Some(announce);
        }
        model
    }

    #[test]
    fn current_network_name_shares_row_with_label_and_rename() {
        let (mut model, _) = single_device_model();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let labels = [
            i18n::text(i18n::Lang::En, Key::LayoutActiveNetwork),
            i18n::text(i18n::Lang::Zh, Key::LayoutActiveNetwork),
        ];
        let renames = [
            i18n::text(i18n::Lang::En, Key::CommonRename),
            i18n::text(i18n::Lang::Zh, Key::CommonRename),
        ];
        let name = centers
            .iter()
            .filter(|(text, _)| text == "Home")
            .map(|(_, pos)| *pos)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("current network name missing");
        let label = centers
            .iter()
            .filter(|(text, _)| labels.contains(&text.as_str()))
            .map(|(_, pos)| *pos)
            .min_by(|a, b| (a.y - name.y).abs().total_cmp(&(b.y - name.y).abs()))
            .expect("current network label missing");
        let rename = centers
            .iter()
            .filter(|(text, _)| renames.contains(&text.as_str()))
            .map(|(_, pos)| *pos)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("current network rename control missing");
        assert!(
            (name.y - label.y).abs() < 6.0 && (name.y - rename.y).abs() < 6.0,
            "network name should share the label/rename row: label={label:?} name={name:?} rename={rename:?}"
        );
        assert!(
            label.x < name.x && name.x < rename.x,
            "network row order should be label, name, rename: label={label:?} name={name:?} rename={rename:?}"
        );
    }

    #[test]
    fn rename_inputs_match_action_button_height() {
        let (mut model, _) = single_device_model();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        model.draft.network_name_draft = Some("Home".to_owned());
        model.draft.network_name_target = Some("net-1".to_owned());
        for _ in 0..2 {
            let _ = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        }
        let network_input = ctx
            .read_response(egui::Id::new(("network-rename-input", "net-1")))
            .expect("network rename input missing");
        assert!(
            (network_input.rect.height() - 40.0).abs() < 0.5,
            "network rename input height {} does not match 40px buttons",
            network_input.rect.height()
        );

        model.draft.network_name_draft = None;
        model.draft.network_name_target = None;
        model.draft.device_name_draft = Some("Studio".to_owned());
        for _ in 0..2 {
            let _ = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        }
        let device_input = ctx
            .read_response(egui::Id::new("device-rename-input"))
            .expect("device rename input missing");
        assert!(
            (device_input.rect.height() - 40.0).abs() < 0.5,
            "device rename input height {} does not match 40px buttons",
            device_input.rect.height()
        );
    }

    #[test]
    fn single_device_network_rename_saves_trimmed_name() {
        let (mut model, _) = single_device_model();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let rename = [
            i18n::text(i18n::Lang::En, Key::CommonRename),
            i18n::text(i18n::Lang::Zh, Key::CommonRename),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let network_rename_pos = centers
            .iter()
            .filter(|(text, _)| rename.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("network Rename control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, network_rename_pos);
        assert_eq!(model.draft.network_name_draft.as_deref(), Some("Home"));
        assert_eq!(model.draft.network_name_target.as_deref(), Some("net-1"));
        assert!(model.draft.device_name_draft.is_none());
        model.draft.network_name_draft = Some(" Home 2 ".to_owned());
        let save = [
            i18n::text(i18n::Lang::En, Key::CommonSave),
            i18n::text(i18n::Lang::Zh, Key::CommonSave),
        ];
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let save_pos = centers
            .iter()
            .filter(|(text, _)| save.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("network Save control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        let mut renamed = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::NetworkRename(name) if name == "Home 2") {
                renamed = true;
            }
        }
        assert!(
            renamed,
            "network Rename save did not send trimmed Action::NetworkRename"
        );
        assert_eq!(model.draft.network_name_draft.as_deref(), Some(" Home 2 "));
    }

    #[test]
    fn multi_device_layout_also_exposes_network_rename() {
        let mut model = multi_device_model();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let rename = [
            i18n::text(i18n::Lang::En, Key::CommonRename),
            i18n::text(i18n::Lang::Zh, Key::CommonRename),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let network_rename_pos = centers
            .iter()
            .filter(|(text, _)| rename.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .min_by(|a, b| a.y.total_cmp(&b.y))
            .expect("multi-device network Rename control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, network_rename_pos);
        assert_eq!(model.draft.network_name_draft.as_deref(), Some("Home"));
        assert_eq!(model.draft.network_name_target.as_deref(), Some("net-1"));
        assert!(model.draft.device_name_draft.is_none());
    }

    #[test]
    fn inactive_network_draft_is_preserved_and_not_rendered_in_current_network() {
        let (mut model, _) = single_device_model();
        model.server.status.networks.push(limina_ipc::NetworkView {
            id: "net-2".to_owned(),
            name: "Office".to_owned(),
            active: false,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: None,
        });
        model.draft.network_name_draft = Some("Office Draft".to_owned());
        model.draft.network_name_target = Some("net-2".to_owned());
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let texts = render_layout_texts(&mut model, &actions);
        assert_eq!(
            model.draft.network_name_draft.as_deref(),
            Some("Office Draft")
        );
        assert_eq!(model.draft.network_name_target.as_deref(), Some("net-2"));
        let save = [
            i18n::text(i18n::Lang::En, Key::CommonSave),
            i18n::text(i18n::Lang::Zh, Key::CommonSave),
        ];
        assert!(!texts.iter().any(|text| save.contains(&text.as_str())));
    }

    #[test]
    fn invalid_network_rename_keeps_draft_and_shows_localized_error() {
        let (mut model, _) = single_device_model();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        model.draft.network_name_draft = Some("   ".to_owned());
        model.draft.network_name_target = Some("net-1".to_owned());
        let save = [
            i18n::text(i18n::Lang::En, Key::CommonSave),
            i18n::text(i18n::Lang::Zh, Key::CommonSave),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let save_pos = centers
            .iter()
            .filter(|(text, _)| save.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("network Save control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        assert_eq!(
            model.error.as_deref(),
            Some(t(Key::ErrorNetworkNameInvalid))
        );
        assert_eq!(model.draft.network_name_draft.as_deref(), Some("   "));
        assert!(
            !received
                .try_recv()
                .is_ok_and(|action| matches!(action, Action::NetworkRename(_))),
            "invalid network name must not dispatch rename"
        );
    }

    #[test]
    fn edge_edit_actions_capture_network_and_base_revision() {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "Studio");
        topology.upsert_node(remote, "desk").expect("remote node");
        let link_base = topology.revision();
        let link_context = EdgeEditContext {
            topology: &topology,
            nodes: topology.nodes(),
            peer_outputs: &[],
            network_id: "net-1",
        };
        let link = edge_edit_action(
            &link_context,
            local,
            local,
            limina_proto::Side::Right,
            Some(remote),
        )
        .expect("link plan")
        .expect("link action");
        assert_eq!(
            topology.revision(),
            link_base,
            "planning an edit must not mutate the rendered topology"
        );
        assert!(topology.edges().is_empty());
        match link {
            Action::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => {
                assert_eq!(expected_network_id, "net-1");
                assert_eq!(expected_revision, link_base);
                assert!(topology.revision > link_base);
                assert_eq!(topology.edges.len(), 2);
            }
            other => panic!("unexpected link action: {other:?}"),
        }

        let mut linked = topology.clone();
        linked
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .expect("linked edge");
        let unlink_base = linked.revision();
        let unlink_context = EdgeEditContext {
            topology: &linked,
            nodes: linked.nodes(),
            peer_outputs: &[],
            network_id: "net-1",
        };
        let unlink = edge_edit_action(
            &unlink_context,
            local,
            local,
            limina_proto::Side::Right,
            None,
        )
        .expect("unlink plan")
        .expect("unlink action");
        match unlink {
            Action::SetTopology {
                topology,
                expected_network_id,
                expected_revision,
            } => {
                assert_eq!(expected_network_id, "net-1");
                assert_eq!(expected_revision, unlink_base);
                assert!(topology.edges.is_empty());
            }
            other => panic!("unexpected unlink action: {other:?}"),
        }
    }

    #[test]
    fn layout_errors_map_to_structured_plain_localized_messages() {
        let peer = limina_proto::PeerId([1; 16]);
        let side = limina_proto::Side::Right;
        let errors = [
            (limina_layout::LayoutError::StaleRevision, "layout_outdated"),
            (
                limina_layout::LayoutError::UnknownOutput(1),
                "layout_screen_missing",
            ),
            (
                limina_layout::LayoutError::DuplicateEdge {
                    from_output: 0,
                    side,
                },
                "layout_edge_conflict",
            ),
            (
                limina_layout::LayoutError::TooManyNodes,
                "layout_too_many_devices",
            ),
            (
                limina_layout::LayoutError::EmptyNodeName,
                "layout_name_invalid",
            ),
            (
                limina_layout::LayoutError::DuplicateNode(peer),
                "layout_device_duplicate",
            ),
            (
                limina_layout::LayoutError::UnknownNode(peer),
                "layout_device_missing",
            ),
            (
                limina_layout::LayoutError::SelfEdge(peer),
                "layout_self_edge",
            ),
            (
                limina_layout::LayoutError::DuplicateSide(peer, side),
                "layout_side_duplicate",
            ),
            (
                limina_layout::LayoutError::MissingReciprocal(peer, side),
                "layout_connection_invalid",
            ),
            (
                limina_layout::LayoutError::InvalidCalibration,
                "layout_connection_invalid",
            ),
        ];
        i18n::set_lang(i18n::Lang::En);
        for (error, code) in errors {
            assert_eq!(layout_error_code(&error), code);
            let message = layout_error_message(&error);
            assert!(!message.contains("MissingReciprocal"));
            assert!(!message.contains("UnknownOutput"));
            assert!(!message.contains(code));
            assert!(message.chars().count() >= 8 && message != code && !message.trim().is_empty());
        }
        let zh = i18n::text(i18n::Lang::Zh, Key::ErrorLayoutErrorOutdated);
        assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)));
        assert!(!zh.contains("layout_outdated"));
        i18n::set_lang(i18n::Lang::En);
    }

    #[test]
    fn topology_hex_round_trips() {
        let peer = limina_proto::PeerId([0xab; 16]);
        let text = peer_hex(peer);
        assert_eq!(text.len(), 32);
        assert_eq!(parse_peer_id(&text), Some(peer));
        let mixed = "中文中文中文中文中文中文中文中文中文中文中";
        assert_eq!(parse_peer_id(mixed), None);
    }

    #[test]
    fn topology_names_disambiguate_duplicate_devices() {
        let first = limina_proto::PeerId([1; 16]);
        let second = limina_proto::PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(first, "Studio");
        topology.upsert_node(second, "Studio").expect("remote node");
        let first_label = topology_name(&topology, first);
        let second_label = topology_name(&topology, second);
        assert!(first_label.starts_with("Studio ("));
        assert!(second_label.starts_with("Studio ("));
        assert_ne!(first_label, second_label);
    }

    #[test]
    fn manual_control_action_tracks_connection_and_outbound_target() {
        let peer = "00112233445566778899aabbccddeeff";
        assert!(manual_control_action(true, true, None, peer).is_none());
        assert!(manual_control_action(false, false, None, peer).is_none());

        match manual_control_action(false, true, None, peer) {
            Some(Action::Operate(target)) => assert_eq!(target, peer),
            other => panic!("unexpected action: {other:?}"),
        }
        match manual_control_action(false, true, Some(peer), peer) {
            Some(Action::ReleaseTarget) => {}
            other => panic!("unexpected action: {other:?}"),
        }
        // Another active outbound still offers the control button so the
        // daemon can explain the refusal.
        match manual_control_action(false, true, Some("ffffffffffffffffffffffffffffffff"), peer) {
            Some(Action::Operate(target)) => assert_eq!(target, peer),
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn manual_target_controls_are_localized() {
        for lang in [i18n::Lang::En, i18n::Lang::Zh] {
            assert!(!i18n::text(lang, Key::CommonControlDevice).is_empty());
            assert!(!i18n::text(lang, Key::CommonReturnLocal).is_empty());
        }
        assert_ne!(
            i18n::text(i18n::Lang::En, Key::CommonControlDevice),
            i18n::text(i18n::Lang::Zh, Key::CommonControlDevice)
        );
        assert_ne!(
            i18n::text(i18n::Lang::En, Key::CommonReturnLocal),
            i18n::text(i18n::Lang::Zh, Key::CommonReturnLocal)
        );
    }

    #[test]
    fn legend_only_renders_above_a_multi_device_canvas() {
        let legend_labels: Vec<String> = [Key::LayoutLegendConnected, Key::LayoutLegendUnplaced]
            .into_iter()
            .flat_map(|key| {
                [
                    i18n::text(i18n::Lang::En, key).to_owned(),
                    i18n::text(i18n::Lang::Zh, key).to_owned(),
                ]
            })
            .collect();
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();

        let (mut no_network, _) = single_device_model();
        no_network.server.status.active_network = None;
        let texts = render_layout_texts(&mut no_network, &actions);
        assert!(
            !texts.iter().any(|text| legend_labels.contains(text)),
            "no-network layout must not render the topology legend: {texts:?}"
        );

        let (mut single, _) = single_device_model();
        let texts = render_layout_texts(&mut single, &actions);
        assert!(
            !texts.iter().any(|text| legend_labels.contains(text)),
            "single-device layout must not render the topology legend: {texts:?}"
        );

        let (mut single_without_local_peer, _) = single_device_model();
        single_without_local_peer
            .server
            .status
            .local_peer_id
            .clear();
        let texts = render_layout_texts(&mut single_without_local_peer, &actions);
        assert!(
            !texts.iter().any(|text| legend_labels.contains(text)),
            "single-node topology with no local peer must not render a legend without a canvas: {texts:?}"
        );

        let mut multi = multi_device_model();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut multi, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let devices_label = [
            i18n::text(i18n::Lang::En, Key::LayoutDevices),
            i18n::text(i18n::Lang::Zh, Key::LayoutDevices),
        ];
        let devices_y = centers
            .iter()
            .find(|(text, _)| devices_label.contains(&text.as_str()))
            .map(|(_, pos)| pos.y)
            .unwrap_or(f32::NAN);
        for label in &legend_labels {
            if let Some((_, pos)) = centers.iter().find(|(text, _)| text == label) {
                assert!(
                    pos.y.is_finite() && pos.y > devices_y,
                    "legend {label:?} should sit below the device-list header, above the canvas"
                );
                return;
            }
        }
        panic!("multi-device layout did not render the topology legend: {centers:?}");
    }

    #[test]
    fn rapid_network_rename_submit_is_suppressed_until_an_error_allows_retry() {
        let (mut model, _) = single_device_model();
        model.draft.network_name_draft = Some("Home 2".to_owned());
        model.draft.network_name_target = Some("net-1".to_owned());
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let save = [
            i18n::text(i18n::Lang::En, Key::CommonSave),
            i18n::text(i18n::Lang::Zh, Key::CommonSave),
        ];
        let find_save =
            |ctx: &egui::Context, model: &mut Model, actions: &UnboundedSender<Action>| {
                let mut centers = Vec::new();
                for _ in 0..2 {
                    let output = layout_frame(ctx, screen, model, actions, Vec::new());
                    centers = output_text_centers(&output);
                }
                centers
                    .iter()
                    .filter(|(text, _)| save.contains(&text.as_str()))
                    .map(|(_, center)| *center)
                    .next()
                    .expect("network Save control missing")
            };
        let save_pos = find_save(&ctx, &mut model, &actions);
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        let mut renaming = 0usize;
        while let Ok(action) = received.try_recv() {
            if matches!(&action, Action::NetworkRename(name) if name == "Home 2") {
                renaming += 1;
            }
        }
        assert_eq!(renaming, 1, "first save should send one rename");
        // Simulate the worker not having published busy yet; a second fast
        // click must not dispatch the same rename again.
        model.busy = false;
        let save_pos = find_save(&ctx, &mut model, &actions);
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::NetworkRename(_)) {
                renaming += 1;
            }
        }
        assert_eq!(renaming, 1, "rapid duplicate save was not suppressed");
        // After the daemon reports an error, retrying is allowed immediately.
        model.error = Some("rename failed".to_owned());
        model.busy = false;
        let save_pos = find_save(&ctx, &mut model, &actions);
        let _ = click_at(&ctx, screen, &mut model, &actions, save_pos);
        let mut retried = false;
        while let Ok(action) = received.try_recv() {
            if matches!(&action, Action::NetworkRename(name) if name == "Home 2") {
                retried = true;
            }
        }
        assert!(retried, "retry after an error should dispatch again");
    }

    #[test]
    fn calibration_outputs_split_adjacent_seams_by_output() {
        let local = limina_proto::PeerId([1; 16]);
        let peer_b = limina_proto::PeerId([2; 16]);
        let peer_c = limina_proto::PeerId([3; 16]);
        let output = |id, x, y, width, height| limina_proto::OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let node = |peer, name: &str, x, y| limina_proto::TopologyNode {
            peer,
            name: name.to_owned(),
            x,
            y,
            presence: limina_proto::NodePresence::Active,
        };
        let edge = |from, from_output, side, to, to_output| limina_proto::TopologyEdge {
            from,
            from_output,
            side,
            to,
            to_output,
        };
        let announce = limina_proto::TopologyAnnounce {
            revision: 1,
            author: local,
            nodes: vec![
                node(local, "local", 0, 0),
                node(peer_b, "b", 1920, 0),
                node(peer_c, "c", 1920, 1080),
            ],
            edges: vec![
                edge(local, 0, limina_proto::Side::Right, peer_b, 0),
                edge(peer_b, 0, limina_proto::Side::Left, local, 0),
                edge(local, 1, limina_proto::Side::Right, peer_c, 0),
                edge(peer_c, 0, limina_proto::Side::Left, local, 1),
            ],
            aligned: false,
            alignments: Vec::new(),
        };
        let peer_view = |peer| limina_ipc::PeerView {
            peer_id: peer_hex(peer),
            name: String::new(),
            address: None,
            connected: true,
        };
        let mut model = multi_device_model();
        model.server.status.topology = Some(announce);
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(0, 0, 0, 1920, 1080), output(1, 0, 1080, 1920, 1080)],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_b),
                revision: 1,
                outputs: vec![output(0, 0, 0, 1920, 1080)],
            },
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_c),
                revision: 1,
                outputs: vec![output(0, 0, 0, 1920, 1080)],
            },
        ];
        model.server.status.peers = vec![peer_view(peer_b), peer_view(peer_c)];
        model.calibration.begin();
        let outputs = calibration_outputs(&model);
        assert_eq!(
            outputs.len(),
            2,
            "each participating output gets one window"
        );
        assert_eq!(outputs[0].output.id, 0);
        assert_eq!(outputs[1].output.id, 1);
        assert_eq!(outputs[0].seams.len(), 1);
        assert_eq!(outputs[1].seams.len(), 1);
        assert_eq!(outputs[0].seams[0].key.second.peer, peer_b);
        assert_eq!(outputs[1].seams[0].key.second.peer, peer_c);
        assert_eq!(outputs[0].seams[0].side, limina_proto::Side::Right);
        assert_eq!(outputs[1].seams[0].side, limina_proto::Side::Right);
        assert_ne!(outputs[0].seams[0].key, outputs[1].seams[0].key);
        assert!(
            outputs
                .iter()
                .all(|candidate| candidate.role == CalibrationOverlayRole::Source)
        );
    }

    #[test]
    fn one_output_overlay_owns_every_adjacent_seam() {
        let local = limina_proto::PeerId([1; 16]);
        let peer_b = limina_proto::PeerId([2; 16]);
        let peer_c = limina_proto::PeerId([3; 16]);
        let output = |id, x, y, width, height| limina_proto::OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let node = |peer, name: &str, x, y| limina_proto::TopologyNode {
            peer,
            name: name.to_owned(),
            x,
            y,
            presence: limina_proto::NodePresence::Active,
        };
        let edge = |from, from_output, side, to, to_output| limina_proto::TopologyEdge {
            from,
            from_output,
            side,
            to,
            to_output,
        };
        let announce = limina_proto::TopologyAnnounce {
            revision: 1,
            author: local,
            nodes: vec![
                node(local, "local", 0, 0),
                node(peer_b, "b", 1920, 0),
                node(peer_c, "c", 0, 1080),
            ],
            edges: vec![
                edge(local, 0, limina_proto::Side::Right, peer_b, 0),
                edge(peer_b, 0, limina_proto::Side::Left, local, 0),
                edge(local, 0, limina_proto::Side::Bottom, peer_c, 0),
                edge(peer_c, 0, limina_proto::Side::Top, local, 0),
            ],
            aligned: false,
            alignments: Vec::new(),
        };
        let peer_view = |peer| limina_ipc::PeerView {
            peer_id: peer_hex(peer),
            name: String::new(),
            address: None,
            connected: true,
        };
        let mut model = multi_device_model();
        model.server.status.topology = Some(announce);
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(0, 0, 0, 1920, 1080)],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_b),
                revision: 1,
                outputs: vec![output(0, 0, 0, 1920, 1080)],
            },
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_c),
                revision: 1,
                outputs: vec![output(0, 0, 0, 1920, 1080)],
            },
        ];
        model.server.status.peers = vec![peer_view(peer_b), peer_view(peer_c)];
        model.calibration.begin();
        let outputs = calibration_outputs(&model);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].output.id, 0);
        assert_eq!(outputs[0].seams.len(), 2);
        let sides: Vec<_> = outputs[0].seams.iter().map(|seam| seam.side).collect();
        assert!(sides.contains(&limina_proto::Side::Right));
        assert!(sides.contains(&limina_proto::Side::Bottom));
        assert!(
            outputs[0]
                .seams
                .iter()
                .all(|seam| seam.key.first.output == 0 || seam.key.second.output == 0)
        );
    }

    #[test]
    fn remote_pointer_targets_only_its_own_output() {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut model = multi_device_model();
        model.server.status.local_peer_id = peer_hex(local);
        model.server.status.calibration_pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(remote),
            output: 0,
            x_norm: 250,
            y_norm: 750,
            seq: 3,
        });
        assert_eq!(remote_pointer_position(&model, 0), Some((250, 750)));
        assert_eq!(
            remote_pointer_position(&model, 1),
            None,
            "the crosshair must not leak onto another physical output"
        );
        model
            .server
            .status
            .calibration_pointer
            .as_mut()
            .expect("pointer")
            .peer = peer_hex(local);
        assert_eq!(
            remote_pointer_position(&model, 0),
            None,
            "a local pointer is not a remote crosshair"
        );
    }

    #[test]
    fn closing_any_overlay_cancels_the_shared_session() {
        let mut model = multi_device_model();
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![limina_proto::OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        }];
        model.calibration.begin();
        let expected_session = model.calibration.session;
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("source overlay");
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        assert!(calibration_output_ui(
            &ctx, &mut model, &actions, &output, true
        ));
        assert!(!model.calibration.open);
        assert!(calibration_outputs(&model).is_empty());
        let mut cancel = false;
        let mut ended = false;
        while let Ok(action) = received.try_recv() {
            match action {
                Action::RelayCalibration { session, action } => {
                    cancel = session == expected_session && action == "cancel";
                }
                Action::CalibrationEnd { .. } => ended = true,
                _ => {}
            }
        }
        assert!(cancel, "closing an overlay must cancel the shared session");
        assert!(ended);
    }

    #[test]
    fn calibratable_seams_filters_offline_and_occluded_outputs() {
        let local = limina_proto::PeerId([1; 16]);
        let peer_b = limina_proto::PeerId([2; 16]);
        let peer_c = limina_proto::PeerId([3; 16]);
        let node = |peer, name: &str, x, y| limina_proto::TopologyNode {
            peer,
            name: name.to_owned(),
            x,
            y,
            presence: limina_proto::NodePresence::Active,
        };
        let out = |id, x, y, width, height| limina_proto::OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let announce = limina_proto::TopologyAnnounce {
            revision: 1,
            author: local,
            nodes: vec![
                node(local, "penumbra", 0, 0),
                node(peer_b, "infinitude", 1920, 0),
                node(peer_c, "windy", 5200, 0),
            ],
            edges: vec![
                limina_proto::TopologyEdge {
                    from: local,
                    from_output: 0,
                    side: limina_proto::Side::Right,
                    to: peer_b,
                    to_output: 0,
                },
                limina_proto::TopologyEdge {
                    from: peer_b,
                    from_output: 0,
                    side: limina_proto::Side::Left,
                    to: local,
                    to_output: 0,
                },
                limina_proto::TopologyEdge {
                    from: local,
                    from_output: 0,
                    side: limina_proto::Side::Right,
                    to: peer_b,
                    to_output: 1,
                },
                limina_proto::TopologyEdge {
                    from: peer_b,
                    from_output: 1,
                    side: limina_proto::Side::Left,
                    to: local,
                    to_output: 0,
                },
                limina_proto::TopologyEdge {
                    from: local,
                    from_output: 0,
                    side: limina_proto::Side::Right,
                    to: peer_c,
                    to_output: 0,
                },
                limina_proto::TopologyEdge {
                    from: peer_c,
                    from_output: 0,
                    side: limina_proto::Side::Left,
                    to: local,
                    to_output: 0,
                },
            ],
            aligned: false,
            alignments: Vec::new(),
        };
        let topology = limina_layout::Topology::from_announcement(announce).expect("topology");
        let local_layout = limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![out(0, 0, 0, 1067, 1707)],
            edges: Vec::new(),
        };
        let peer_outputs = vec![
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_b),
                revision: 1,
                outputs: vec![out(0, 0, 0, 1969, 1108), out(1, 1970, 0, 1067, 1707)],
            },
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(peer_c),
                revision: 1,
                outputs: vec![out(0, 0, 0, 1920, 1080)],
            },
        ];
        let peer_view = |peer, connected| limina_ipc::PeerView {
            peer_id: peer_hex(peer),
            name: String::new(),
            connected,
            address: None,
        };

        // B online (2 monitors), C offline -> only A:0 -> B:0 survives.
        let seams = calibratable_seams(
            &topology,
            local,
            Some(&local_layout),
            &peer_outputs,
            &[peer_view(peer_b, true), peer_view(peer_c, false)],
        );
        assert_eq!(seams.len(), 1);
        assert_eq!(seams[0].to, peer_b);
        assert_eq!(seams[0].to_output, 0);

        // Both B and C online -> C is still occluded behind B.
        let seams = calibratable_seams(
            &topology,
            local,
            Some(&local_layout),
            &peer_outputs,
            &[peer_view(peer_b, true), peer_view(peer_c, true)],
        );
        assert_eq!(seams.len(), 1);
        assert_eq!(seams[0].to, peer_b);
        assert_eq!(seams[0].to_output, 0);

        // When B goes offline and C is online -> A:0 -> C:0 becomes calibratable.
        let seams = calibratable_seams(
            &topology,
            local,
            Some(&local_layout),
            &peer_outputs,
            &[peer_view(peer_b, false), peer_view(peer_c, true)],
        );
        assert_eq!(seams.len(), 1);
        assert_eq!(seams[0].to, peer_c);
        assert_eq!(seams[0].to_output, 0);
    }

    #[test]
    fn orientation_change_ignores_stale_calibration_and_reinitializes_overlay() {
        let mut model = multi_device_model();
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let portrait = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1067,
            height: 1707,
            scale_milli: 1500,
            seat: "seat0".to_owned(),
        };
        let landscape = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1707,
            height: 1067,
            scale_milli: 1500,
            seat: "seat0".to_owned(),
        };
        let remote_out = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1969,
            height: 1108,
            scale_milli: 1300,
            seat: "seat0".to_owned(),
        };
        let key = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: remote,
                output: 0,
                side: limina_proto::Side::Left,
            },
        );
        let network_id = model
            .server
            .status
            .active_network
            .clone()
            .unwrap_or_default();
        let portrait_geom = geometry_for_key(&network_id, &key, local, &portrait, &remote_out);
        let cal = limina_layout::SeamCalibration::new(
            key.clone(),
            portrait_geom,
            100.0,
            1600.0,
            0.0,
            1108.0,
        )
        .expect("valid portrait calibration");
        let mut topology = limina_layout::Topology::from_announcement(
            model.server.status.topology.clone().unwrap(),
        )
        .expect("topology");
        let announce = topology
            .set_calibration(local, cal)
            .expect("set calibration");
        model.server.status.topology = Some(announce);
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(remote),
            revision: 1,
            outputs: vec![remote_out],
        }];

        // Open overlay while local monitor is in portrait -> loads portrait calibration.
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![portrait],
            edges: Vec::new(),
        });
        model.calibration.begin();
        let source_portrait = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("portrait source");
        initialize_source_output(&mut model, &source_portrait);
        assert!(
            model
                .calibration
                .draft(&key)
                .expect("portrait draft")
                .values[1]
                > 1100.0
        );

        // Rotate local monitor to landscape while overlay is open -> old calibration is
        // stale, so overlay re-initializes cleanly inside the new 1067px height.
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 2,
            outputs: vec![landscape],
            edges: Vec::new(),
        });
        let source_landscape = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("landscape source");
        initialize_source_output(&mut model, &source_landscape);
        let values = model
            .calibration
            .draft(&key)
            .expect("landscape draft")
            .values;
        assert!(
            values[0] >= 0.0 && values[1] <= 1067.0,
            "rotated monitor must re-initialize anchors within new extent, got {values:?}"
        );
    }
    #[test]
    fn crosshair_segments_keep_a_dead_zone_at_the_edges() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 50.0));
        for center in [
            egui::pos2(50.0, 25.0),
            egui::pos2(2.0, 1.0),
            egui::pos2(99.0, 49.0),
        ] {
            for [from, to] in crosshair_segments(rect, center, 14.0) {
                assert!(from.x <= to.x, "horizontal segment must not invert");
                assert!(from.y <= to.y, "vertical segment must not invert");
                assert!(rect.contains(from) && rect.contains(to));
            }
        }
        let middle = crosshair_segments(rect, egui::pos2(50.0, 25.0), 14.0);
        assert_eq!(middle[0][1].x, 36.0);
        assert_eq!(middle[1][0].x, 64.0);
        assert_eq!(middle[2][1].y, 11.0);
        assert_eq!(middle[3][0].y, 39.0);
    }
    #[test]
    fn source_finish_requests_a_shared_cancel_before_local_end() {
        let mut model = Model::default();
        model.calibration.open = true;
        model.calibration.session = 41;
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        finish_source_session(&mut model, &actions);
        let mut relay = None;
        let mut end = None;
        while let Ok(action) = received.try_recv() {
            match action {
                Action::RelayCalibration { session, action } => relay = Some((session, action)),
                Action::CalibrationEnd { session } => end = Some(session),
                _ => {}
            }
        }
        assert_eq!(relay, Some((41, "cancel".to_owned())));
        assert_eq!(end, Some(41));
        assert!(!model.calibration.open);
    }
}
