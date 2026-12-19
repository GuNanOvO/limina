use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, CalibrationDrag, CalibrationUi, ConfirmKind, DeviceDirectory, Model, OverlayRestore,
    RemoteCalibration, action_enabled, editable_network_name, local_input_missing,
    normalized_network_name, topology_edit_action,
};

pub(crate) use crate::model::peer_hex;

use super::super::AgentApp;
use super::super::canvas::{
    CanvasEpoch, CanvasResetTarget, canvas_shapes, side_aligned_position,
    topology_canvas_with_reset,
};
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
    let border = if hovered { accent() } else { ink() };
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, if hovered { accent_soft() } else { card_bg() });
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(
            if response.has_focus() {
                2.5_f32
            } else {
                1.5_f32
            },
            border,
        ),
        egui::StrokeKind::Inside,
    );
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(2.0),
            0.0,
            egui::Stroke::new(2.5_f32, focus_ring()),
            egui::StrokeKind::Inside,
        );
    }
    let center = rect.center();
    let back = egui::Rect::from_min_size(center + egui::vec2(-6.0, -6.0), egui::vec2(8.0, 8.0));
    let front = egui::Rect::from_min_size(center + egui::vec2(-2.0, -2.0), egui::vec2(8.0, 8.0));
    let icon = egui::Stroke::new(1.2_f32, if hovered { ink() } else { muted_tone() });
    painter.rect_stroke(back, 1.0, icon, egui::StrokeKind::Inside);
    painter.rect_filled(front, 1.0, card_bg());
    painter.rect_stroke(front, 1.0, icon, egui::StrokeKind::Inside);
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
            if !model.busy && AgentApp::primary_button(ui, t(Key::CommonSave), 72.0).clicked() {
                submit = true;
            }
            if AgentApp::ghost_button(ui, t(Key::CommonCancel)).clicked() {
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
                if AgentApp::primary_button(ui, t(Key::NetworksTitle), 160.0).clicked() {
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
                t(Key::CommonReconnect),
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
        if AgentApp::secondary_button(ui, t(Key::CommonAddDevice), 130.0).clicked() {
            let _ = actions.send(Action::Pair);
        }
        if model.server.status.presence == "away" {
            let enabled = action_enabled(model, &Action::ResumeNetwork);
            if AgentApp::secondary_button_enabled(ui, t(Key::StatusResumeNetwork), 124.0, enabled)
                .clicked()
            {
                let _ = actions.send(Action::ResumeNetwork);
            }
            if !enabled {
                pending_indicator(ui);
            }
        } else {
            let enabled = action_enabled(model, &Action::Away);
            if AgentApp::secondary_button_enabled(ui, t(Key::StatusAway), 118.0, enabled).clicked()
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
        if danger_button(ui, t(Key::CommonLeaveNetwork), 130.0).clicked() {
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
        if danger_button(ui, t(Key::CommonCloseNetwork), 150.0).clicked() {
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
            &names,
            CalibrationContext {
                network_id: &network.id,
                peer_outputs: &model.server.status.peer_outputs,
                local_layout: model.server.status.layout.as_ref(),
                error: &mut model.error,
            },
            &mut model.calibration,
            actions,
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
                    if danger_button(ui, t(Key::CommonRemoveFromNetwork), 150.0).clicked() {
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

fn default_calibration_values(local_extent: f32, remote_extent: f32) -> [f32; 4] {
    [0.0, local_extent.max(1.0), 0.0, remote_extent.max(1.0)]
}

struct CalibrationContext<'a> {
    network_id: &'a str,
    peer_outputs: &'a [limina_ipc::PeerOutputs],
    local_layout: Option<&'a limina_proto::LayoutAnnounce>,
    error: &'a mut Option<String>,
}

fn calibration_panel(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    local: Option<limina_proto::PeerId>,
    names: &DeviceDirectory,
    context: CalibrationContext<'_>,
    calibration: &mut CalibrationUi,
    actions: &UnboundedSender<Action>,
) {
    let Some(local) = local else {
        return;
    };
    let state = calibration;
    let mut edges: Vec<limina_proto::TopologyEdge> = topology
        .edges()
        .iter()
        .filter(|edge| edge.from == local)
        .copied()
        .collect();
    edges.sort_by_key(|edge| (edge.from_output, edge.side as u8, edge.to.0));
    if !state.open {
        if AgentApp::secondary_button_enabled(ui, t(Key::LayoutCalibrate), 170.0, !edges.is_empty())
            .clicked()
        {
            state.begin();
        }
        return;
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        state.finish(actions);
        return;
    }
    if state.last.elapsed() >= Duration::from_secs(600) {
        state.finish(actions);
        return;
    }
    if ui.input(|input| input.pointer.any_down()) {
        state.last = Instant::now();
    }
    if edges.is_empty() {
        state.finish(actions);
        ui.label(body(t(Key::LayoutCalibrationNoSeam)));
        return;
    }
    if state.seam >= edges.len() {
        state.seam = 0;
    }
    let edge = edges[state.seam];
    let local_output = context.local_layout.and_then(|layout| {
        layout
            .outputs
            .iter()
            .find(|output| output.id == edge.from_output)
            .cloned()
    });
    let remote_output = context
        .peer_outputs
        .iter()
        .find(|report| report.peer_id == peer_hex(edge.to))
        .and_then(|report| {
            report
                .outputs
                .iter()
                .find(|output| output.id == edge.to_output)
                .cloned()
        });
    let local_end = limina_layout::SeamEnd {
        peer: local,
        output: edge.from_output,
        side: edge.side,
    };
    let remote_end = limina_layout::SeamEnd {
        peer: edge.to,
        output: edge.to_output,
        side: edge.side.opposite(),
    };
    let key = limina_layout::SeamKey::new(local_end, remote_end);
    let local_extent = local_output
        .as_ref()
        .map(|output| side_extent(output, edge.side))
        .unwrap_or(1080.0);
    let remote_extent = remote_output
        .as_ref()
        .map(|output| side_extent(output, edge.side.opposite()))
        .unwrap_or(1080.0);
    if state.initialized != Some(state.seam) {
        if let Some(calibration) = topology.calibration(&key) {
            let (u0, u1) = calibration.range(key.first());
            let (v0, v1) = calibration.range(key.second());
            let local_first = key.first().peer == local;
            state.values = if local_first {
                [u0 as f32, u1 as f32, v0 as f32, v1 as f32]
            } else {
                [v0 as f32, v1 as f32, u0 as f32, u1 as f32]
            };
        } else {
            // An uncalibrated seam is the whole physical edge. Applying a
            // 10% inset here would silently create dead zones just by opening
            // and saving the editor.
            state.values = default_calibration_values(local_extent, remote_extent);
        }
        state.initialized = Some(state.seam);
    }
    card_frame()
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(semibold(t(Key::LayoutCalibrationTitle), BODY_SIZE));
            ui.add_space(6.0);
            let local_name = names.label(&peer_hex(local));
            let peer_name = names.label(&peer_hex(edge.to));
            let local_label = format!(
                "{} · {} · {} {}({})",
                t(Key::LayoutCalibrationLocalGroup),
                local_name,
                t(Key::LayoutCalibrationScreen),
                edge.from_output + 1,
                t(side_display(edge.side))
            );
            let peer_label = format!(
                "{} · {} · {} {}({})",
                t(Key::LayoutCalibrationPeerGroup),
                peer_name,
                t(Key::LayoutCalibrationScreen),
                edge.to_output + 1,
                t(side_display(edge.side.opposite()))
            );
            egui::ComboBox::from_id_salt("limina-calibration-seam")
                .selected_text(format!("{local_label} ↔ {peer_label}"))
                .show_ui(ui, |ui| {
                    for (index, candidate) in edges.iter().enumerate() {
                        let candidate_local = format!(
                            "{} · {} · {} {}({})",
                            t(Key::LayoutCalibrationLocalGroup),
                            local_name,
                            t(Key::LayoutCalibrationScreen),
                            candidate.from_output + 1,
                            t(side_display(candidate.side))
                        );
                        let candidate_peer = format!(
                            "{} · {} · {} {}({})",
                            t(Key::LayoutCalibrationPeerGroup),
                            names.label(&peer_hex(candidate.to)),
                            t(Key::LayoutCalibrationScreen),
                            candidate.to_output + 1,
                            t(side_display(candidate.side.opposite()))
                        );
                        if ui
                            .selectable_label(
                                index == state.seam,
                                format!("{candidate_local} ↔ {candidate_peer}"),
                            )
                            .clicked()
                        {
                            state.seam = index;
                            state.initialized = None;
                            state.previewed = None;
                            state.last_preview = Instant::now() - Duration::from_secs(1);
                        }
                    }
                });
            ui.add_space(8.0);
            ui.label(semibold(local_label.clone(), BODY_SIZE));
            for (index, value) in state.values[..2].iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(label(t(if index == 0 {
                        Key::LayoutCalibrationStart
                    } else {
                        Key::LayoutCalibrationEnd
                    })));
                    ui.add(egui::Slider::new(value, 0.0..=local_extent.max(1.0)).show_value(true));
                });
            }
            ui.add_space(6.0);
            ui.label(semibold(peer_label.clone(), BODY_SIZE));
            for (offset, value) in state.values[2..].iter_mut().enumerate() {
                let index = offset + 2;
                ui.horizontal(|ui| {
                    ui.label(label(t(if index == 2 {
                        Key::LayoutCalibrationStart
                    } else {
                        Key::LayoutCalibrationEnd
                    })));
                    ui.add(egui::Slider::new(value, 0.0..=remote_extent.max(1.0)).show_value(true));
                });
            }
            let normalize = |value: f32, extent: f32| {
                ((value.max(0.0) / extent.max(1.0)) * 1000.0)
                    .round()
                    .clamp(0.0, 1000.0) as u16
            };
            let (u0, u1, v0, v1) = if key.first().peer == local {
                (
                    normalize(state.values[0], local_extent),
                    normalize(state.values[1], local_extent),
                    normalize(state.values[2], remote_extent),
                    normalize(state.values[3], remote_extent),
                )
            } else {
                (
                    normalize(state.values[2], remote_extent),
                    normalize(state.values[3], remote_extent),
                    normalize(state.values[0], local_extent),
                    normalize(state.values[1], local_extent),
                )
            };
            let ranges = [u0, u1, v0, v1];
            let elapsed = state.last_preview.elapsed();
            if state.session != 0
                && state.initialized == Some(state.seam)
                && ((state.previewed != Some(ranges) && elapsed >= Duration::from_millis(33))
                    || elapsed >= Duration::from_millis(300))
            {
                state.seq = state.seq.saturating_add(1);
                let _ = actions.send(Action::CalibrationPreview {
                    session: state.session,
                    seq: state.seq,
                    seam: key.clone(),
                    u0,
                    u1,
                    v0,
                    v1,
                    cursor: None,
                });
                state.previewed = Some(ranges);
                state.last_preview = Instant::now();
            }
            ui.ctx().request_repaint_after(Duration::from_millis(300));
            let min_span = |extent: f32| (extent * 0.1).max(80.0).min(extent.max(1.0));
            let valid = state.values[0] >= 0.0
                && state.values[1] <= local_extent.max(1.0)
                && state.values[2] >= 0.0
                && state.values[3] <= remote_extent.max(1.0)
                && state.values[1] - state.values[0] >= min_span(local_extent)
                && state.values[3] - state.values[2] >= min_span(remote_extent);
            if !valid {
                ui.label(egui::RichText::new(t(Key::LayoutCalibrationInvalid)).color(error_tone()));
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if AgentApp::primary_button_enabled(ui, t(Key::LayoutCalibrationSave), 110.0, valid)
                    .clicked()
                    && let (Some(local_output), Some(remote_output)) =
                        (local_output.as_ref(), remote_output.as_ref())
                {
                    let geometry = if key.first().peer == local {
                        limina_layout::GeometryFingerprint::new(
                            context.network_id,
                            local_output,
                            remote_output,
                        )
                    } else {
                        limina_layout::GeometryFingerprint::new(
                            context.network_id,
                            remote_output,
                            local_output,
                        )
                    };
                    let (u0, u1, v0, v1) = if key.first().peer == local {
                        (
                            f64::from(state.values[0]),
                            f64::from(state.values[1]),
                            f64::from(state.values[2]),
                            f64::from(state.values[3]),
                        )
                    } else {
                        (
                            f64::from(state.values[2]),
                            f64::from(state.values[3]),
                            f64::from(state.values[0]),
                            f64::from(state.values[1]),
                        )
                    };
                    match limina_layout::SeamCalibration::new(key.clone(), geometry, u0, u1, v0, v1)
                    {
                        Ok(calibration) => {
                            let mut edited = topology.clone();
                            if let Ok(announce) = edited.set_calibration(local, calibration) {
                                let _ = actions.send(topology_edit_action(
                                    announce,
                                    context.network_id,
                                    topology.revision(),
                                ));
                                state.finish(actions);
                            } else {
                                *context.error = Some(t(Key::LayoutCalibrationInvalid).to_owned());
                            }
                        }
                        Err(_) => {
                            *context.error = Some(t(Key::LayoutCalibrationInvalid).to_owned());
                        }
                    }
                }
                if AgentApp::secondary_button(ui, t(Key::LayoutCalibrationReset), 140.0).clicked() {
                    let mut edited = topology.clone();
                    if let Ok(Some(announce)) = edited.clear_calibration(local, &key) {
                        let _ = actions.send(topology_edit_action(
                            announce,
                            context.network_id,
                            topology.revision(),
                        ));
                    }
                    state.finish(actions);
                }
                if AgentApp::secondary_button(ui, t(Key::LayoutCalibrationCancel), 110.0).clicked()
                {
                    state.finish(actions);
                }
            });
        });
}

pub(crate) fn restore_calibration_overlay(ctx: &egui::Context, model: &mut Model) {
    overlay_restore(ctx, &mut model.calibration);
}

fn clear_remote_calibration(
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    notify_source: bool,
) {
    if let Some(remote) = model.calibration.remote.take() {
        if remote.gesture_sent {
            let _ = actions.send(Action::CalibrationGesture {
                session: remote.session,
                dragging: false,
            });
        }
        if notify_source {
            // The target side cannot end the source's local draft through its
            // own node. Ask the source editor to cancel, and always clear the
            // local overlay now so the pointer is never trapped.
            let _ = actions.send(Action::RelayCalibration {
                session: remote.session,
                action: "cancel".to_owned(),
            });
        }
        model.calibration.remote_ignore_until = Some(Instant::now() + Duration::from_secs(2));
    }
}

pub(crate) fn sync_remote_calibration(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.calibration.open
        || model
            .calibration
            .remote_ignore_until
            .is_some_and(|until| Instant::now() < until)
    {
        clear_remote_calibration(model, actions, false);
        return;
    }
    let Some(cue) = model
        .server
        .status
        .visual_cue
        .as_ref()
        .filter(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration)
    else {
        clear_remote_calibration(model, actions, false);
        return;
    };
    if model
        .calibration
        .remote
        .as_ref()
        .is_some_and(|remote| remote.drag.is_some())
    {
        return;
    }
    let (Some(calibration), Some(side)) = (cue.calibration, cue.side) else {
        model.calibration.remote = None;
        return;
    };
    if model
        .calibration
        .remote
        .as_ref()
        .is_some_and(|remote| remote.sequence == cue.sequence)
    {
        return;
    }
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        model.calibration.remote = None;
        return;
    };
    let Some(topology) = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
    else {
        model.calibration.remote = None;
        return;
    };
    let Some(edge) = topology
        .edges()
        .iter()
        .find(|edge| edge.from == local && edge.from_output == cue.output && edge.side == side)
        .copied()
    else {
        model.calibration.remote = None;
        return;
    };
    let Some(local_output) = model.server.status.layout.as_ref().and_then(|layout| {
        layout
            .outputs
            .iter()
            .find(|output| output.id == edge.from_output)
    }) else {
        model.calibration.remote = None;
        return;
    };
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
        });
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
    let peer_start = calibration.peer_start.unwrap_or(calibration.start);
    let peer_end = calibration.peer_end.unwrap_or(calibration.end);
    let remote_output = remote_output
        .cloned()
        .unwrap_or_else(|| limina_proto::OutputAnnounce {
            id: edge.to_output,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        });
    let network_id = model
        .server
        .status
        .active_network
        .clone()
        .unwrap_or_default();
    let geometry = geometry_for_key(&network_id, &key, local, local_output, &remote_output);
    model.calibration.remote = Some(RemoteCalibration {
        output: cue.output,
        side,
        start: calibration.start,
        end: calibration.end,
        peer_start,
        peer_end,
        cursor: calibration.cursor,
        sequence: cue.sequence,
        key,
        geometry,
        session: if calibration.session != 0 {
            calibration.session
        } else {
            cue.sequence.max(1)
        },
        local,
        local_extent: side_extent(local_output, side),
        remote_extent: side_extent(&remote_output, side.opposite()),
        drag: None,
        drag_last: None,
        gesture_sent: false,
        last_send: Instant::now() - Duration::from_secs(1),
    });
}

fn overlay_restore(ctx: &egui::Context, state: &mut CalibrationUi) {
    if !state.overlay_applied {
        return;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::Normal,
    ));
    if let Some(restore) = state.restore.as_ref() {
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
    state.restore_attempts = state.restore_attempts.saturating_add(1);
    if state.restore_attempts < 3 {
        ctx.request_repaint_after(Duration::from_millis(16));
        return;
    }
    state.overlay_applied = false;
    state.restore = None;
    state.restore_attempts = 0;
}

fn apply_overlay_viewport(
    ctx: &egui::Context,
    state: &mut CalibrationUi,
    output: &limina_proto::OutputAnnounce,
    native_wayland: bool,
    window_size: [f32; 2],
) {
    if state.overlay_applied {
        return;
    }
    let viewport = ctx.input(|input| input.viewport().clone());
    // X11 does not always expose `inner_rect` before the first resize. Fall
    // back to egui's screen rect so leaving the overlay can never strand the
    // normal window at the calibration viewport size.
    let fallback = ctx.screen_rect();
    let size = viewport
        .inner_rect
        .map(|rect| [rect.width(), rect.height()])
        .unwrap_or(window_size);
    let position = viewport
        .outer_rect
        .map(|rect| [rect.min.x, rect.min.y])
        .or(Some([fallback.min.x, fallback.min.y]));
    state.restore = Some(OverlayRestore {
        size: Some(size),
        position,
    });
    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::AlwaysOnTop,
    ));
    if native_wayland {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
            output.x as f32,
            output.y as f32,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            f32::from(output.width),
            f32::from(output.height),
        )));
    }
    state.overlay_applied = true;
}

struct SourceOverlay {
    topology: limina_layout::Topology,
    key: limina_layout::SeamKey,
    network_id: String,
    local: limina_proto::PeerId,
    output: limina_proto::OutputAnnounce,
    remote_output: limina_proto::OutputAnnounce,
    side: limina_proto::Side,
    local_extent: f32,
    remote_extent: f32,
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

fn source_overlay(model: &Model) -> Option<SourceOverlay> {
    let local = parse_peer_id(&model.server.status.local_peer_id)?;
    let announce = model.server.status.topology.clone()?;
    let topology = limina_layout::Topology::from_announcement(announce).ok()?;
    let mut edges: Vec<limina_proto::TopologyEdge> = topology
        .edges()
        .iter()
        .filter(|edge| edge.from == local)
        .copied()
        .collect();
    edges.sort_by_key(|edge| (edge.from_output, edge.side as u8, edge.to.0));
    if edges.is_empty() {
        return None;
    }
    let state = &model.calibration;
    let edge = edges[state.seam.min(edges.len() - 1)];
    let output = model
        .server
        .status
        .layout
        .as_ref()?
        .outputs
        .iter()
        .find(|output| output.id == edge.from_output)?
        .clone();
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
        });
    let local_extent = side_extent(&output, edge.side);
    let remote_extent = remote_output
        .map(|output| side_extent(output, edge.side.opposite()))
        .unwrap_or(1080.0);
    let remote_output = remote_output
        .cloned()
        .unwrap_or_else(|| limina_proto::OutputAnnounce {
            id: edge.to_output,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        });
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
    Some(SourceOverlay {
        topology,
        key,
        network_id: model
            .server
            .status
            .active_network
            .clone()
            .unwrap_or_default(),
        local,
        output,
        remote_output,
        side: edge.side,
        local_extent,
        remote_extent,
    })
}

fn initialize_overlay_values(state: &mut CalibrationUi, source: &SourceOverlay) {
    if state.initialized == Some(state.seam) {
        return;
    }
    if let Some(calibration) = source.topology.calibration(&source.key) {
        let (u0, u1) = calibration.range(source.key.first());
        let (v0, v1) = calibration.range(source.key.second());
        let local_first = source.key.first().peer == source.local;
        state.values = if local_first {
            [u0 as f32, u1 as f32, v0 as f32, v1 as f32]
        } else {
            [v0 as f32, v1 as f32, u0 as f32, u1 as f32]
        };
    } else {
        state.values = default_calibration_values(source.local_extent, source.remote_extent);
    }
    state.initialized = Some(state.seam);
    state.dirty = false;
    state.previewed = None;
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

fn handle_pos(rect: egui::Rect, side: limina_proto::Side, value: f32) -> egui::Pos2 {
    let value = value.clamp(0.0, 1.0);
    match side {
        limina_proto::Side::Left => {
            egui::pos2(rect.left() + 10.0, rect.top() + rect.height() * value)
        }
        limina_proto::Side::Right => {
            egui::pos2(rect.right() - 10.0, rect.top() + rect.height() * value)
        }
        limina_proto::Side::Top => {
            egui::pos2(rect.left() + rect.width() * value, rect.top() + 10.0)
        }
        limina_proto::Side::Bottom => {
            egui::pos2(rect.left() + rect.width() * value, rect.bottom() - 10.0)
        }
    }
}

fn draw_overlay(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    side: limina_proto::Side,
    start: f32,
    end: f32,
    cursor: Option<f32>,
) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(46));
    let protected = egui::Color32::from_rgba_premultiplied(130, 138, 152, 36);
    let band = egui::Color32::from_rgba_premultiplied(34, 170, 214, 210);
    let glow = egui::Color32::from_rgba_premultiplied(34, 170, 214, 60);
    painter.rect_filled(side_range_rect(rect, side, 0.0, start, 2.0), 0.0, protected);
    painter.rect_filled(side_range_rect(rect, side, end, 1.0, 2.0), 0.0, protected);
    painter.rect_filled(side_range_rect(rect, side, start, end, 8.0), 0.0, band);
    if let Some(cursor) = cursor {
        let cursor = cursor.clamp(0.0, 1.0);
        let (a, b) = match side {
            limina_proto::Side::Left | limina_proto::Side::Right => {
                let y = rect.top() + rect.height() * cursor;
                (egui::pos2(rect.left(), y), egui::pos2(rect.right(), y))
            }
            limina_proto::Side::Top | limina_proto::Side::Bottom => {
                let x = rect.left() + rect.width() * cursor;
                (egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom()))
            }
        };
        painter.line_segment([a, b], egui::Stroke::new(6.0_f32, glow));
        painter.line_segment([a, b], egui::Stroke::new(2.0_f32, band));
    }
}

fn overlay_ranges(state: &CalibrationUi, source: &SourceOverlay) -> [u16; 4] {
    let normalize = |value: f32, extent: f32| {
        ((value.max(0.0) / extent.max(1.0)) * 1000.0)
            .round()
            .clamp(0.0, 1000.0) as u16
    };
    let u0 = normalize(state.values[0], source.local_extent);
    let u1 = normalize(state.values[1], source.local_extent);
    let v0 = normalize(state.values[2], source.remote_extent);
    let v1 = normalize(state.values[3], source.remote_extent);
    if source.key.first().peer == source.local {
        [u0, u1, v0, v1]
    } else {
        [v0, v1, u0, u1]
    }
}

fn send_overlay_preview(
    state: &mut CalibrationUi,
    source: &SourceOverlay,
    actions: &UnboundedSender<Action>,
    cursor: Option<u16>,
    force: bool,
) {
    let ranges = overlay_ranges(state, source);
    let changed = state.last_ranges != Some(ranges);
    let cursor_changed = state.last_cursor != cursor;
    if !force && state.last_send.elapsed() < Duration::from_millis(33) {
        return;
    }
    if !force
        && !changed
        && !cursor_changed
        && state.last_send.elapsed() < Duration::from_millis(300)
    {
        return;
    }
    if changed || cursor_changed || force {
        state.seq = state.seq.saturating_add(1);
        let _ = actions.send(Action::CalibrationPreview {
            session: state.session,
            seq: state.seq,
            seam: source.key.clone(),
            u0: ranges[0],
            u1: ranges[1],
            v0: ranges[2],
            v1: ranges[3],
            cursor,
        });
        state.last_ranges = Some(ranges);
        state.last_cursor = cursor;
        state.last_send = Instant::now();
    }
}

fn save_overlay_calibration(
    model: &mut Model,
    source: &SourceOverlay,
    actions: &UnboundedSender<Action>,
) -> bool {
    let geometry = if source.key.first().peer == source.local {
        limina_layout::GeometryFingerprint::new(
            &source.network_id,
            &source.output,
            &source.remote_output,
        )
    } else {
        limina_layout::GeometryFingerprint::new(
            &source.network_id,
            &source.remote_output,
            &source.output,
        )
    };
    let (u0, u1, v0, v1) = if source.key.first().peer == source.local {
        (
            f64::from(model.calibration.values[0]),
            f64::from(model.calibration.values[1]),
            f64::from(model.calibration.values[2]),
            f64::from(model.calibration.values[3]),
        )
    } else {
        (
            f64::from(model.calibration.values[2]),
            f64::from(model.calibration.values[3]),
            f64::from(model.calibration.values[0]),
            f64::from(model.calibration.values[1]),
        )
    };
    let Ok(calibration) =
        limina_layout::SeamCalibration::new(source.key.clone(), geometry, u0, u1, v0, v1)
    else {
        model.notice = Some(t(Key::LayoutCalibrationInvalid).to_owned());
        return false;
    };
    let mut edited = source.topology.clone();
    let Ok(announce) = edited.set_calibration(source.local, calibration) else {
        model.notice = Some(t(Key::LayoutCalibrationInvalid).to_owned());
        return false;
    };
    let _ = actions.send(topology_edit_action(
        announce,
        &source.network_id,
        source.topology.revision(),
    ));
    model.calibration.finish(actions);
    true
}

fn reset_overlay_calibration(
    model: &mut Model,
    source: &SourceOverlay,
    actions: &UnboundedSender<Action>,
) {
    let mut edited = source.topology.clone();
    if let Ok(Some(announce)) = edited.clear_calibration(source.local, &source.key) {
        let _ = actions.send(topology_edit_action(
            announce,
            &source.network_id,
            source.topology.revision(),
        ));
    }
    model.calibration.finish(actions);
}

fn commit_remote_calibration(
    model: &mut Model,
    action: &str,
    actions: &UnboundedSender<Action>,
) -> bool {
    let Some(remote) = model.calibration.remote.clone() else {
        return false;
    };
    let Some(announce) = model.server.status.topology.clone() else {
        return false;
    };
    let Some(network_id) = model.server.status.active_network.clone() else {
        return false;
    };
    let base_revision = announce.revision;
    let Ok(mut topology) = limina_layout::Topology::from_announcement(announce) else {
        return false;
    };
    let edited = match action {
        "save" => {
            let local =
                |value: u16| f64::from(value) / 1000.0 * f64::from(remote.local_extent.max(1.0));
            let peer =
                |value: u16| f64::from(value) / 1000.0 * f64::from(remote.remote_extent.max(1.0));
            let (u0, u1, v0, v1) = if remote.key.first().peer == remote.local {
                (
                    local(remote.start),
                    local(remote.end),
                    peer(remote.peer_start),
                    peer(remote.peer_end),
                )
            } else {
                (
                    peer(remote.peer_start),
                    peer(remote.peer_end),
                    local(remote.start),
                    local(remote.end),
                )
            };
            let Ok(calibration) = limina_layout::SeamCalibration::new(
                remote.key.clone(),
                remote.geometry.clone(),
                u0,
                u1,
                v0,
                v1,
            ) else {
                model.notice = Some(t(Key::LayoutCalibrationInvalid).to_owned());
                return false;
            };
            topology.set_calibration(remote.local, calibration).ok()
        }
        "reset" => topology
            .clear_calibration(remote.local, &remote.key)
            .ok()
            .flatten(),
        _ => return false,
    };
    if let Some(announcement) = edited {
        let _ = actions.send(topology_edit_action(
            announcement,
            &network_id,
            base_revision,
        ));
        model.notice = Some(t(Key::NoticeTopologyUpdated).to_owned());
    } else if action == "save" {
        model.notice = Some(t(Key::LayoutCalibrationInvalid).to_owned());
        return false;
    }
    clear_remote_calibration(model, actions, true);
    true
}

fn remote_overlay_bar(ctx: &egui::Context, model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.calibration.remote.is_none() {
        return;
    }
    egui::Area::new(egui::Id::new("limina-calibration-remote-bar"))
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(190))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button(t(Key::LayoutCalibrationSave)).clicked() {
                            let _ = commit_remote_calibration(model, "save", actions);
                        }
                        if ui.button(t(Key::LayoutCalibrationReset)).clicked() {
                            let _ = commit_remote_calibration(model, "reset", actions);
                        }
                        if ui.button(t(Key::LayoutCalibrationCancel)).clicked() {
                            clear_remote_calibration(model, actions, true);
                        }
                        if ui.button(t(Key::CommonClose)).clicked() {
                            clear_remote_calibration(model, actions, true);
                        }
                    });
                });
        });
}

fn remote_overlay_interactions(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    state: &mut CalibrationUi,
    actions: &UnboundedSender<Action>,
) {
    let Some(remote) = state.remote.as_mut() else {
        return;
    };
    let start = f32::from(remote.start) / 1000.0;
    let end = f32::from(remote.end) / 1000.0;
    let start_pos = handle_pos(rect, remote.side, start);
    let end_pos = handle_pos(rect, remote.side, end);
    let band_resp = ui.interact(
        side_range_rect(rect, remote.side, start, end, 20.0),
        egui::Id::new("limina-calibration-remote-band"),
        egui::Sense::click_and_drag(),
    );
    let start_resp = ui.interact(
        egui::Rect::from_center_size(start_pos, egui::vec2(48.0, 48.0)),
        egui::Id::new("limina-calibration-remote-start"),
        egui::Sense::click_and_drag(),
    );
    let end_resp = ui.interact(
        egui::Rect::from_center_size(end_pos, egui::vec2(48.0, 48.0)),
        egui::Id::new("limina-calibration-remote-end"),
        egui::Sense::click_and_drag(),
    );
    if start_resp.drag_started() {
        remote.drag = Some(CalibrationDrag::Start);
        remote.drag_last = None;
    } else if end_resp.drag_started() {
        remote.drag = Some(CalibrationDrag::End);
        remote.drag_last = None;
    } else if band_resp.drag_started() {
        remote.drag = Some(CalibrationDrag::Band);
        remote.drag_last = None;
    }
    let mut released = false;
    if let Some(drag) = remote.drag {
        let min_span = ((remote.local_extent * 0.1).max(80.0) / remote.local_extent.max(1.0)
            * 1000.0)
            .round()
            .clamp(1.0, 1000.0) as u16;
        if let Some(pointer) = ui.input(|input| input.pointer.interact_pos()) {
            let along = seek_value(rect, remote.side, pointer);
            match drag {
                CalibrationDrag::Start => {
                    remote.start = (along * 1000.0)
                        .round()
                        .clamp(0.0, f32::from(remote.end.saturating_sub(min_span)))
                        as u16
                }
                CalibrationDrag::End => {
                    remote.end = (along * 1000.0)
                        .round()
                        .clamp(f32::from(remote.start.saturating_add(min_span)), 1000.0)
                        as u16
                }
                CalibrationDrag::Band => {
                    if let Some(last) = remote.drag_last {
                        let delta = (along - last) * 1000.0;
                        let span = f32::from(remote.end) - f32::from(remote.start);
                        let start = (f32::from(remote.start) + delta).clamp(0.0, 1000.0 - span);
                        remote.start = start.round() as u16;
                        remote.end = (start + span).round() as u16;
                    }
                }
            }
            remote.drag_last = Some(along);
        }
        if ui.input(|input| input.pointer.any_released()) {
            released = true;
        }
    }
    if remote.drag.is_none() && !released {
        // Passive target view: never echo the source cursor back into an
        // endless preview loop. Only an active handle drag sends edits.
        return;
    }
    let cursor = ui
        .input(|input| input.pointer.hover_pos())
        .map(|pos| (seek_value(rect, remote.side, pos) * 1000.0).round() as u16);
    let (u0, u1, v0, v1) = if remote.key.first().peer == remote.local {
        (remote.start, remote.end, remote.peer_start, remote.peer_end)
    } else {
        (remote.peer_start, remote.peer_end, remote.start, remote.end)
    };
    let _ = actions.send(Action::CalibrationPreview {
        session: remote.session,
        seq: remote.sequence.saturating_add(1),
        seam: remote.key.clone(),
        u0,
        u1,
        v0,
        v1,
        cursor,
    });
    remote.sequence = remote.sequence.saturating_add(1);
    remote.last_send = Instant::now();
    state.dirty = true;
    if released {
        remote.drag = None;
        remote.drag_last = None;
    }
}

pub(crate) fn calibration_overlay(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    native_wayland: bool,
) {
    let source = source_overlay(model);
    let mut remote = model.calibration.remote.clone();
    let cue_active = model
        .server
        .status
        .visual_cue
        .as_ref()
        .is_some_and(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration);
    if model.calibration.open
        && model.calibration.last_ranges.is_some()
        && !cue_active
        && model.calibration.last_send.elapsed() > Duration::from_millis(800)
    {
        model.calibration.finish(actions);
        overlay_restore(ctx, &mut model.calibration);
        return;
    }
    if !model.calibration.open && remote.is_none() {
        overlay_restore(ctx, &mut model.calibration);
        return;
    }
    let target_output = if model.calibration.open {
        source.as_ref().map(|source| source.output.clone())
    } else {
        remote.as_ref().and_then(|remote| {
            model
                .server
                .status
                .layout
                .as_ref()?
                .outputs
                .iter()
                .find(|output| output.id == remote.output)
                .cloned()
        })
    };
    if model.calibration.open
        && let Some(request) = model.server.status.calibration_request.clone()
        && request.session == model.calibration.session
        && let Some(source) = source.as_ref()
    {
        match request.action.as_str() {
            "save" => {
                save_overlay_calibration(model, source, actions);
            }
            "reset" => reset_overlay_calibration(model, source, actions),
            "cancel" => model.calibration.finish(actions),
            _ => {}
        }
    }
    let Some(target_output) = target_output else {
        if model.calibration.open {
            model.calibration.finish(actions);
        }
        overlay_restore(ctx, &mut model.calibration);
        return;
    };
    apply_overlay_viewport(
        ctx,
        &mut model.calibration,
        &target_output,
        native_wayland,
        model.normal_window_size,
    );
    if let Some(source) = source.as_ref() {
        initialize_overlay_values(&mut model.calibration, source);
        if model.calibration.drag.is_none()
            && let Some(cue) = model
                .server
                .status
                .visual_cue
                .as_ref()
                .filter(|cue| cue.kind == limina_ipc::VisualCueKind::Calibration)
            && cue.sequence != model.calibration.last_cue_sequence
            && let Some(calibration) = cue.calibration
            && calibration.peer_start.is_some()
            && calibration.peer_end.is_some()
        {
            model.calibration.values[0] =
                f32::from(calibration.start) / 1000.0 * source.local_extent;
            model.calibration.values[1] = f32::from(calibration.end) / 1000.0 * source.local_extent;
            if let (Some(peer_start), Some(peer_end)) =
                (calibration.peer_start, calibration.peer_end)
            {
                model.calibration.values[2] = f32::from(peer_start) / 1000.0 * source.remote_extent;
                model.calibration.values[3] = f32::from(peer_end) / 1000.0 * source.remote_extent;
            }
            model.calibration.last_cue_sequence = cue.sequence;
        }
    }
    let mut finished = false;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            let (side, start, end, cursor) = if let Some(source) = source.as_ref() {
                let start = model.calibration.values[0] / source.local_extent.max(1.0);
                let end = model.calibration.values[1] / source.local_extent.max(1.0);
                let cursor = ui
                    .input(|input| input.pointer.hover_pos())
                    .map(|pos| seek_value(rect, source.side, pos));
                (source.side, start, end, cursor)
            } else if let Some(remote) = remote.as_ref() {
                let cursor = if remote.drag.is_some() {
                    ui.input(|input| input.pointer.hover_pos())
                        .map(|pos| seek_value(rect, remote.side, pos))
                } else {
                    remote.cursor.map(|cursor| f32::from(cursor) / 1000.0)
                };
                (
                    remote.side,
                    f32::from(remote.start) / 1000.0,
                    f32::from(remote.end) / 1000.0,
                    cursor,
                )
            } else {
                return;
            };
            draw_overlay(ui, rect, side, start, end, cursor);
            if remote.is_some() {
                if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                    clear_remote_calibration(model, actions, true);
                    remote = None;
                    finished = true;
                    return;
                }
                remote_overlay_interactions(ui, rect, &mut model.calibration, actions);
                remote = model.calibration.remote.clone();
                return;
            }
            let Some(source) = source.as_ref() else {
                return;
            };
            let start_pos = handle_pos(rect, side, start);
            let end_pos = handle_pos(rect, side, end);
            let band_resp = ui.interact(
                side_range_rect(rect, side, start, end, 20.0),
                egui::Id::new("limina-calibration-band"),
                egui::Sense::click_and_drag(),
            );
            let start_resp = ui.interact(
                egui::Rect::from_center_size(start_pos, egui::vec2(48.0, 48.0)),
                egui::Id::new("limina-calibration-start"),
                egui::Sense::click_and_drag(),
            );
            let end_resp = ui.interact(
                egui::Rect::from_center_size(end_pos, egui::vec2(48.0, 48.0)),
                egui::Id::new("limina-calibration-end"),
                egui::Sense::click_and_drag(),
            );
            if start_resp.drag_started() {
                model.calibration.drag = Some(CalibrationDrag::Start);
                model.calibration.drag_last = None;
            } else if end_resp.drag_started() {
                model.calibration.drag = Some(CalibrationDrag::End);
                model.calibration.drag_last = None;
            } else if band_resp.drag_started() {
                model.calibration.drag = Some(CalibrationDrag::Band);
                model.calibration.drag_last = None;
            }
            if let Some(drag) = model.calibration.drag {
                let min_span =
                    ((source.local_extent * 0.1).max(80.0)).min(source.local_extent.max(1.0));
                let pointer = ui.input(|input| input.pointer.interact_pos());
                if let Some(pointer) = pointer {
                    let along = seek_value(rect, side, pointer);
                    match drag {
                        CalibrationDrag::Start => {
                            model.calibration.values[0] = (along * source.local_extent.max(1.0))
                                .clamp(0.0, (model.calibration.values[1] - min_span).max(0.0));
                        }
                        CalibrationDrag::End => {
                            model.calibration.values[1] = (along * source.local_extent.max(1.0))
                                .clamp(model.calibration.values[0] + min_span, source.local_extent);
                        }
                        CalibrationDrag::Band => {
                            if let Some(last) = model.calibration.drag_last {
                                let delta = (along - last) * source.local_extent.max(1.0);
                                let span =
                                    model.calibration.values[1] - model.calibration.values[0];
                                let start = (model.calibration.values[0] + delta)
                                    .clamp(0.0, source.local_extent - span);
                                model.calibration.values[0] = start;
                                model.calibration.values[1] = start + span;
                            }
                        }
                    }
                    model.calibration.drag_last = Some(along);
                    model.calibration.dirty = true;
                }
                if ui.input(|input| input.pointer.any_released()) {
                    model.calibration.drag = None;
                    model.calibration.drag_last = None;
                }
            }
            let dragging = model.calibration.drag.is_some();
            if dragging != model.calibration.gesture_sent {
                let _ = actions.send(Action::CalibrationGesture {
                    session: model.calibration.session,
                    dragging,
                });
                model.calibration.gesture_sent = dragging;
            }
            if model.calibration.drag.is_some() {
                send_overlay_preview(
                    &mut model.calibration,
                    source,
                    actions,
                    cursor.map(|cursor| (cursor * 1000.0).round() as u16),
                    true,
                );
            } else {
                send_overlay_preview(
                    &mut model.calibration,
                    source,
                    actions,
                    cursor.map(|cursor| (cursor * 1000.0).round() as u16),
                    false,
                );
            }
            let painter = ui.painter();
            for position in [start_pos, end_pos] {
                painter.circle_filled(position, 12.0, egui::Color32::from_rgb(20, 28, 40));
                painter.circle_stroke(
                    position,
                    12.0,
                    egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(34, 170, 214)),
                );
            }
            if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                model.calibration.finish(actions);
                finished = true;
            }
            if model.calibration.last.elapsed() >= Duration::from_secs(600) {
                model.calibration.finish(actions);
                finished = true;
            }
            if ui.input(|input| {
                input.pointer.any_down()
                    || input.pointer.delta() != egui::Vec2::ZERO
                    || input.key_pressed(egui::Key::Escape)
            }) {
                model.calibration.last = Instant::now();
            }
        });
    if finished || (!model.calibration.open && remote.is_none()) {
        overlay_restore(ctx, &mut model.calibration);
        return;
    }
    if remote.is_some() {
        remote_overlay_bar(ctx, model, actions);
        ctx.request_repaint_after(Duration::from_millis(16));
        return;
    }
    let Some(source) = source else {
        return;
    };
    let top = egui::Area::new(egui::Id::new("limina-calibration-bar"))
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(190))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut seams: Vec<_> = source
                            .topology
                            .edges()
                            .iter()
                            .filter(|edge| edge.from == source.local)
                            .copied()
                            .collect();
                        seams.sort_by_key(|edge| (edge.from_output, edge.side as u8, edge.to.0));
                        if seams.len() > 1 {
                            let selected = seams
                                .get(model.calibration.seam)
                                .map(|edge| {
                                    format!(
                                        "{} · {}",
                                        edge.from_output + 1,
                                        t(side_display(edge.side))
                                    )
                                })
                                .unwrap_or_default();
                            egui::ComboBox::from_id_salt("limina-calibration-overlay-seam")
                                .selected_text(selected)
                                .show_ui(ui, |ui| {
                                    for (index, edge) in seams.iter().enumerate() {
                                        let label = format!(
                                            "{} · {}",
                                            edge.from_output + 1,
                                            t(side_display(edge.side))
                                        );
                                        if ui
                                            .selectable_label(
                                                index == model.calibration.seam,
                                                label,
                                            )
                                            .clicked()
                                            && index != model.calibration.seam
                                        {
                                            model.calibration.seam = index;
                                            model.calibration.initialized = None;
                                            model.calibration.dirty = true;
                                        }
                                    }
                                });
                        }
                        if ui.button(t(Key::LayoutCalibrationSave)).clicked() {
                            save_overlay_calibration(model, &source, actions);
                        }
                        if ui.button(t(Key::LayoutCalibrationReset)).clicked() {
                            reset_overlay_calibration(model, &source, actions);
                        }
                        if ui.button(t(Key::LayoutCalibrationCancel)).clicked() {
                            model.calibration.finish(actions);
                        }
                    });
                });
        });
    let _ = top;
    if !model.calibration.open && remote.is_none() {
        overlay_restore(ctx, &mut model.calibration);
    }
    ctx.request_repaint_after(Duration::from_millis(16));
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

    #[test]
    fn calibration_overlay_renders_and_sends_an_initial_preview() {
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
        assert!(source_overlay(&model).is_some(), "missing overlay source");
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| calibration_overlay(ctx, &mut model, &actions, false),
        );
        assert!(model.calibration.overlay_applied);
        assert_eq!(
            model
                .calibration
                .restore
                .as_ref()
                .and_then(|restore| restore.size),
            Some([620.0, 760.0]),
            "overlay must remember a restorable window size"
        );
        assert!(
            !output.shapes.is_empty(),
            "calibration overlay drew no shapes"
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
        model.calibration.remote = Some(RemoteCalibration {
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
            geometry: limina_proto::GeometryFingerprint::new("test", &test_output, &test_output),
            session: 7,
            local: limina_proto::PeerId([1; 16]),
            local_extent: 600.0,
            remote_extent: 1080.0,
            drag: None,
            drag_last: None,
            gesture_sent: false,
            last_send: std::time::Instant::now(),
        });
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| calibration_overlay(ctx, &mut model, &actions, false),
        );
        assert!(model.calibration.overlay_applied);
        assert!(!output.shapes.is_empty());
        assert!(model.calibration.remote.is_some());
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
        model.calibration.remote = Some(RemoteCalibration {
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
            gesture_sent: true,
            last_send: std::time::Instant::now(),
        });
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        clear_remote_calibration(&mut model, &actions, true);
        assert!(model.calibration.remote.is_none());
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
        let remote = model.calibration.remote.as_ref().expect("remote preview");
        assert_eq!(remote.session, 42);
        assert_eq!(remote.start, 100);
        assert_eq!(remote.peer_start, 150);
    }

    #[test]
    fn remote_save_commits_a_valid_seam_calibration() {
        let mut model = multi_device_model();
        let local_output = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let remote_output = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![local_output.clone()],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![limina_ipc::PeerOutputs {
            peer_id: peer_hex(limina_proto::PeerId([2; 16])),
            revision: 1,
            outputs: vec![remote_output.clone()],
        }];
        model.calibration.remote = Some(RemoteCalibration {
            output: 0,
            side: limina_proto::Side::Right,
            start: 200,
            end: 800,
            peer_start: 100,
            peer_end: 900,
            cursor: None,
            sequence: 7,
            key: limina_layout::SeamKey::new(
                limina_layout::SeamEnd {
                    peer: limina_proto::PeerId([1; 16]),
                    output: 0,
                    side: limina_proto::Side::Right,
                },
                limina_layout::SeamEnd {
                    peer: limina_proto::PeerId([2; 16]),
                    output: 0,
                    side: limina_proto::Side::Left,
                },
            ),
            geometry: limina_proto::GeometryFingerprint::new(
                "Studio",
                &local_output,
                &remote_output,
            ),
            session: 41,
            local: limina_proto::PeerId([1; 16]),
            local_extent: 600.0,
            remote_extent: 1080.0,
            drag: None,
            drag_last: None,
            gesture_sent: false,
            last_send: std::time::Instant::now(),
        });
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        assert!(commit_remote_calibration(&mut model, "save", &actions));
        assert!(model.calibration.remote.is_none());
        let mut topology = None;
        let mut cancelled = false;
        while let Ok(action) = received.try_recv() {
            match action {
                Action::SetTopology {
                    topology: announce,
                    expected_revision,
                    ..
                } => {
                    assert_eq!(expected_revision, 2);
                    topology = Some(announce);
                }
                Action::RelayCalibration { session, action } => {
                    cancelled = session == 41 && action == "cancel";
                }
                _ => {}
            }
        }
        let topology = topology.expect("save must submit a topology edit");
        let calibration = topology.alignments.first().expect("saved calibration");
        assert_eq!(calibration.u0, 120.0);
        assert_eq!(calibration.u1, 480.0);
        assert_eq!(calibration.v0, 108.0);
        assert_eq!(calibration.v1, 972.0);
        assert!(cancelled, "target save must ask the source editor to close");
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
    fn uncalibrated_seam_defaults_to_the_full_edge() {
        assert_eq!(
            default_calibration_values(1920.0, 1080.0),
            [0.0, 1920.0, 0.0, 1080.0]
        );
        assert_eq!(default_calibration_values(0.0, 0.0), [0.0, 1.0, 0.0, 1.0]);
    }

    fn collect_shape_texts(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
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
                text.galley.text().to_owned(),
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
}
