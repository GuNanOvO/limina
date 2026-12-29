use std::path::PathBuf;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, CalibrationUi, ConfirmKind, DeviceDirectory, Model, action_enabled,
    editable_network_name, local_input_missing, normalized_network_name, topology_edit_action,
    validate_pinned_address,
};

pub(crate) use crate::model::peer_hex;

use super::super::AgentApp;
use super::super::canvas::{
    CanvasEpoch, CanvasResetTarget, canvas_shapes, side_aligned_position,
    topology_canvas_with_reset,
};
use super::super::icons::{self, Glyph};
use super::super::theme::*;
use super::status::{device_name_control, peer_error_label, pending_indicator};

fn peer_rtt_label(rtt_ms: u32) -> String {
    if rtt_ms == 0 {
        "<1 ms".to_owned()
    } else {
        format!("{rtt_ms} ms")
    }
}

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
            Error::DuplicateOutput(_) | Error::UnknownOutput(_) | Error::InvalidHiddenOutputs => {
                Self::ScreenMissing
            }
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
    AgentApp::metadata_row(ui, |ui| {
        for (key, solid) in legend_entries() {
            draw_legend_swatch(ui, solid);
            ui.add_space(SPACE_1);
            ui.label(secondary(t(key)));
            ui.add_space(SPACE_3);
        }
    });
}

fn copy_id_button(ui: &mut egui::Ui, id: &str) -> bool {
    ui.push_id(("copy-id-button", id), |ui| {
        AgentApp::icon_button(ui, Glyph::Copy, t(Key::CommonCopyId)).clicked()
    })
    .inner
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
        ui.label(type_text(
            TypeRole::SectionTitle,
            t(Key::LayoutOnlyThisDevice),
        ));
        ui.add_space(SPACE_2);
        AgentApp::aligned_row(ui, ControlSize::Compact.height(), |ui| {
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

struct CardDropState {
    highlight: bool,
    paths: Vec<PathBuf>,
}

fn card_drop_state(ctx: &egui::Context, rect: egui::Rect) -> CardDropState {
    ctx.input(|input| {
        let Some(pointer) = input
            .pointer
            .latest_pos()
            .or_else(|| input.pointer.hover_pos())
        else {
            return CardDropState {
                highlight: false,
                paths: Vec::new(),
            };
        };
        if !rect.contains(pointer) {
            return CardDropState {
                highlight: false,
                paths: Vec::new(),
            };
        }
        let paths: Vec<PathBuf> = input
            .raw
            .dropped_files
            .iter()
            .filter_map(|file| file.path.clone())
            .collect();
        CardDropState {
            highlight: !input.raw.hovered_files.is_empty() || !paths.is_empty(),
            paths,
        }
    })
}

fn pinned_address_control(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    peer_id: &str,
    pinned_address: Option<&str>,
) {
    egui::CollapsingHeader::new(semibold(t(Key::LayoutConnectionDetails), BODY_SIZE))
        .id_salt(("peer-connection-details", peer_id))
        .icon(icons::collapsing_icon)
        .default_open(false)
        .show(ui, |ui| {
            ui.label(label(t(Key::LayoutPinnedAddress)));
            ui.add_space(SPACE_1);
            let stored = model.draft.peer_pinned_address_drafts.get(peer_id).cloned();
            let mut draft = stored.unwrap_or_else(|| pinned_address.unwrap_or_default().to_owned());
            let mut changed = false;
            let mut submit = false;
            let mut clear = false;
            let available = ui.available_width();
            let button_width = ControlWidth::Narrow.resolve(0.0);
            let input_width = (available - button_width * 2.0 - SPACE_2 * 2.0).max(140.0);
            AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
                let response = AgentApp::styled_input(
                    ui,
                    egui::Id::new(("peer-pinned-address", peer_id)),
                    &mut draft,
                    input_width,
                    Some(t(Key::LayoutPinnedAddressPlaceholder)),
                    None,
                    256,
                );
                changed = response.changed();
                if AgentApp::primary_button_width_enabled(
                    ui,
                    t(Key::LayoutPinnedAddressSet),
                    ControlWidth::Narrow,
                    !model.busy,
                )
                .clicked()
                {
                    submit = true;
                }
                if AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::LayoutPinnedAddressClear),
                    ControlWidth::Narrow,
                    !model.busy && (pinned_address.is_some() || !draft.trim().is_empty()),
                )
                .clicked()
                {
                    clear = true;
                }
            });
            if changed {
                model
                    .draft
                    .peer_pinned_address_drafts
                    .insert(peer_id.to_owned(), draft.clone());
            }
            if submit {
                match validate_pinned_address(&draft) {
                    Ok(address) => {
                        model
                            .draft
                            .peer_pinned_address_drafts
                            .insert(peer_id.to_owned(), draft);
                        let _ = actions.send(Action::SetPeerPinnedAddress {
                            peer_id: peer_id.to_owned(),
                            address,
                        });
                    }
                    Err(error) => {
                        model
                            .draft
                            .peer_pinned_address_drafts
                            .insert(peer_id.to_owned(), draft);
                        model.error = Some(error);
                    }
                }
            } else if clear {
                let _ = actions.send(Action::SetPeerPinnedAddress {
                    peer_id: peer_id.to_owned(),
                    address: None,
                });
            }
        });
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
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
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
                && AgentApp::primary_button_width_enabled(
                    ui,
                    icons::with_text(Glyph::Check, t(Key::CommonSave)),
                    ControlWidth::Narrow,
                    true,
                )
                .clicked()
            {
                submit = true;
            }
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Close, t(Key::CommonCancel)),
                ControlWidth::Narrow,
                true,
            )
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
        let action = AgentApp::entity_header_row(
            ui,
            i18n::display_network_name(&network.name),
            Some((t(label_key), muted_tone())),
            (!model.busy).then_some(t(Key::CommonRename)),
        );
        if action.is_some_and(|response| response.clicked()) {
            model.draft.network_name_draft =
                Some(editable_network_name(&model.server.status, &network.id));
            model.draft.network_name_target = Some(network.id.clone());
            model.error = None;
        }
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

fn layout_network_summary_card(
    ui: &mut egui::Ui,
    model: &mut Model,
    network: &limina_ipc::NetworkView,
    actions: &UnboundedSender<Action>,
) {
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        network_name_control(ui, model, network, actions, Key::LayoutActiveNetwork);
        ui.add_space(SPACE_2);
        device_name_control(ui, model, actions);
        ui.add_space(SPACE_2);
        let count = network.member_count().to_string();
        ui.label(secondary(i18n::format(
            Key::CommonMembers,
            &[("count", count.as_str())],
        )));
        let reconnect_enabled = action_enabled(model, &Action::Reconnect);
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Refresh, t(Key::CommonReconnect)),
                ControlWidth::Regular,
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
}

pub(crate) fn layout_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    ui.add_space(SPACE_5);
    ui.label(type_text(TypeRole::PageTitle, t(Key::LayoutTitle)));
    ui.add_space(SPACE_2);
    let Some(active) = model.server.status.active_network.clone() else {
        AgentApp::card().show(ui, |ui| {
            ui.label(type_text(
                TypeRole::SectionTitle,
                t(Key::LayoutNoActiveNetwork),
            ));
            ui.add_space(SPACE_1);
            ui.label(body(t(Key::LayoutNoActiveNetworkDetail)));
            ui.add_space(SPACE_3);
            if AgentApp::primary_button_width_enabled(
                ui,
                icons::with_text(Glyph::ArrowRight, t(Key::NetworksTitle)),
                ControlWidth::Wide,
                true,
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
    layout_network_summary_card(ui, model, &network, actions);
    ui.add_space(SPACE_2);
    AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Add, t(Key::CommonAddDevice)),
            ControlWidth::Regular,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::Pair);
        }
        if model.server.status.presence == "away" {
            let enabled = action_enabled(model, &Action::ResumeNetwork);
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Play, t(Key::StatusResumeNetwork)),
                ControlWidth::Regular,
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
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Pause, t(Key::StatusAway)),
                ControlWidth::Regular,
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
        if AgentApp::danger_button_width(
            ui,
            icons::with_text(Glyph::SignOut, t(Key::CommonLeaveNetwork)),
            ControlWidth::Regular,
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
        if AgentApp::danger_button_width(
            ui,
            icons::with_text(Glyph::Trash, t(Key::CommonCloseNetwork)),
            ControlWidth::Regular,
        )
        .clicked()
        {
            model.confirm = Some(ConfirmKind::CloseNetwork {
                id: network.id.clone(),
                name: network_label.clone(),
            });
        }
    });
    ui.add_space(SPACE_4);
    ui.label(label(t(Key::LayoutDevices)));
    ui.add_space(SPACE_2);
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
            ui.add_space(SPACE_2);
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
        ui.add_space(SPACE_2);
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
            actions,
            model.server.status.calibration_session.is_some(),
        );
        ui.add_space(SPACE_3);
        for node in &nodes {
            let is_local = local == Some(node.peer);
            let full_id = peer_hex(node.peer);
            let peer_view = model
                .server
                .status
                .peers
                .iter()
                .find(|peer| peer.peer_id == full_id);
            let connected = (is_local || peer_view.is_some_and(|peer| peer.connected))
                && node.presence == limina_proto::NodePresence::Active;
            let pinned_address = peer_view.and_then(|peer| peer.pinned_address.clone());
            let peer_rtt_ms = peer_view.and_then(|peer| peer.rtt_ms);
            let peer_app_version = peer_view.and_then(|peer| peer.app_version.clone());
            let available = node.presence == limina_proto::NodePresence::Active;
            let frame = card_frame()
                .fill(if !available { disabled_bg() } else { card_bg() })
                .stroke(egui::Stroke::new(
                    if is_local { 1.5_f32 } else { 1.0_f32 },
                    if is_local { accent() } else { border() },
                ))
                .inner_margin(egui::Margin::same(SPACE_4 as i8));
            let card_response = frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
                    let name = names.label(&full_id);
                    ui.label(semibold(name, DEVICE_NAME_SIZE));
                    let status = if connected {
                        t(Key::CommonOnline)
                    } else {
                        t(Key::CommonOffline)
                    };
                    if connected {
                        egui::Frame::new()
                            .fill(success_soft())
                            .corner_radius(RECT_RADIUS)
                            .inner_margin(egui::Margin::symmetric(SPACE_1 as i8, 0))
                            .show(ui, |ui| {
                                ui.label(type_text(TypeRole::Caption, status).color(success()));
                            });
                    } else {
                        ui.label(type_text(TypeRole::Caption, status).color(muted_tone()));
                    }
                    if is_local {
                        ui.label(
                            type_text(TypeRole::Caption, t(Key::CommonThisNode))
                                .color(accent_dark()),
                        );
                    }
                    if connected
                        && !is_local
                        && let Some(rtt_ms) = peer_rtt_ms
                    {
                        ui.label(
                            type_text(TypeRole::Caption, peer_rtt_label(rtt_ms))
                                .color(muted_tone()),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if copy_id_button(ui, &full_id) {
                            copied_id = Some(full_id.clone());
                        }
                    });
                });
                if !is_local
                    && let Some(error) = model
                        .server
                        .status
                        .last_peer_error
                        .as_ref()
                        .filter(|error| error.peer_id.as_deref() == Some(full_id.as_str()))
                {
                    ui.add_space(SPACE_1);
                    ui.label(secondary(peer_error_label(error)).color(error_tone()));
                }
                if !is_local
                    && connected
                    && let Some(version) = peer_app_version.as_deref().filter(|version| {
                        limina_ipc::significant_version_difference(
                            env!("CARGO_PKG_VERSION"),
                            version,
                        )
                    })
                {
                    ui.add_space(SPACE_1);
                    let label = i18n::format(Key::LayoutPeerVersion, &[("version", version)]);
                    ui.label(secondary(label).color(muted_tone()));
                }
                if !is_local {
                    ui.add_space(SPACE_2);
                    pinned_address_control(ui, model, actions, &full_id, pinned_address.as_deref());
                }
                ui.add_space(SPACE_2);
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
                        AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
                            ui.label(label(t(side_display(side))));
                            let width = (ui.available_width() - SPACE_2).max(120.0);
                            side_combo(ui, side, width);
                        });
                    }
                } else {
                    egui::Grid::new(("device-sides", node.peer.0))
                        .num_columns(4)
                        .spacing(egui::vec2(SPACE_2, SPACE_2))
                        .show(ui, |ui| {
                            for pair in [
                                [limina_proto::Side::Left, limina_proto::Side::Right],
                                [limina_proto::Side::Top, limina_proto::Side::Bottom],
                            ] {
                                for side in pair {
                                    ui.label(label(t(side_display(side))));
                                    side_combo(ui, side, 160.0);
                                }
                                ui.end_row();
                            }
                        });
                }
                if connected || is_local {
                    ui.add_space(SPACE_2);
                    if AgentApp::secondary_button_width_enabled(
                        ui,
                        icons::with_text(Glyph::Monitor, t(Key::LayoutIdentifyScreen)),
                        ControlWidth::Wide,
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
                    ui.add_space(SPACE_2);
                    let (label, icon) = if matches!(action, Action::ReleaseTarget) {
                        (t(Key::CommonReturnLocal), Glyph::ArrowLeft)
                    } else {
                        (t(Key::CommonControlDevice), Glyph::ArrowRight)
                    };
                    let enabled = action_enabled(model, &action);
                    if AgentApp::secondary_button_width_enabled(
                        ui,
                        icons::with_text(icon, label),
                        ControlWidth::Wide,
                        enabled,
                    )
                    .clicked()
                    {
                        let _ = actions.send(action);
                    }
                    if !enabled {
                        pending_indicator(ui);
                    }
                }
                if !is_local {
                    ui.add_space(SPACE_2);
                    if AgentApp::danger_button_width(
                        ui,
                        icons::with_text(Glyph::Trash, t(Key::CommonRemoveFromNetwork)),
                        ControlWidth::Wide,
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
            if connected && !is_local {
                let drop = card_drop_state(ui.ctx(), card_response.response.rect);
                if drop.highlight {
                    ui.painter().rect_stroke(
                        card_response.response.rect,
                        CORNER_RADIUS,
                        egui::Stroke::new(1.5_f32, accent()),
                        egui::StrokeKind::Inside,
                    );
                    ui.add_space(SPACE_1);
                    ui.label(secondary(t(Key::LayoutDropFiles)).color(accent_dark()));
                }
                if !drop.paths.is_empty() {
                    let _ = actions.send(Action::SendDirectFiles {
                        peer_id: full_id.clone(),
                        paths: drop.paths,
                    });
                }
            }
            ui.add_space(SPACE_2);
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

struct CalibrationContext<'a> {
    peer_outputs: &'a [limina_ipc::PeerOutputs],
    peers: &'a [limina_ipc::PeerView],
    local_layout: Option<&'a limina_proto::LayoutAnnounce>,
}

fn online_peers_for_layout(
    topology: &limina_layout::Topology,
    local: limina_proto::PeerId,
    peers: &[limina_ipc::PeerView],
) -> std::collections::HashSet<limina_proto::PeerId> {
    let mut online = std::collections::HashSet::new();
    online.insert(local);
    for node in topology.nodes() {
        if node.peer == local || node.presence != limina_proto::NodePresence::Active {
            continue;
        }
        if peers.is_empty()
            || peers
                .iter()
                .any(|peer| peer.peer_id == peer_hex(node.peer) && peer.connected)
        {
            online.insert(node.peer);
        }
    }
    online
}

fn outputs_by_peer_for_layout(
    topology: &limina_layout::Topology,
    local: limina_proto::PeerId,
    local_layout: Option<&limina_proto::LayoutAnnounce>,
    peer_outputs: &[limina_ipc::PeerOutputs],
) -> std::collections::HashMap<limina_proto::PeerId, Vec<limina_proto::OutputAnnounce>> {
    let mut outputs = std::collections::HashMap::new();
    for node in topology.nodes() {
        let node_outputs = if node.peer == local {
            local_layout.map(|layout| layout.outputs.clone())
        } else {
            let hex = peer_hex(node.peer);
            peer_outputs
                .iter()
                .find(|report| report.peer_id == hex)
                .map(|report| report.outputs.clone())
        };
        if let Some(node_outputs) = node_outputs.filter(|outputs| !outputs.is_empty()) {
            outputs.insert(node.peer, node_outputs);
        }
    }
    outputs
}

pub(crate) fn calibratable_seams(
    topology: &limina_layout::Topology,
    local: limina_proto::PeerId,
    local_layout: Option<&limina_proto::LayoutAnnounce>,
    peer_outputs: &[limina_ipc::PeerOutputs],
    peers: &[limina_ipc::PeerView],
) -> Vec<limina_proto::TopologyEdge> {
    let online = online_peers_for_layout(topology, local, peers);
    let outputs = outputs_by_peer_for_layout(topology, local, local_layout, peer_outputs);
    topology
        .effective_edges_for_online(&online, &outputs)
        .into_iter()
        .filter(|edge| edge.from == local)
        .collect()
}

/// Start the shared calibration session from the Layout view. The session
/// itself is edited on the per-output overlays, never inline here.
fn calibration_panel(
    ui: &mut egui::Ui,
    topology: &limina_layout::Topology,
    local: Option<limina_proto::PeerId>,
    context: CalibrationContext<'_>,
    calibration: &mut CalibrationUi,
    actions: &UnboundedSender<Action>,
    session_active: bool,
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
    if !session_active
        && calibration.session == 0
        && AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Crosshair, t(Key::LayoutCalibrate)),
            ControlWidth::Wide,
            !edges.is_empty(),
        )
        .clicked()
    {
        let session = calibration.begin();
        let _ = actions.send(Action::CalibrationOpen { session });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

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
        let last = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        fn find_copy_glyph(shape: &egui::Shape) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text().contains(Glyph::Copy.ch()) => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find_copy_glyph),
                _ => None,
            }
        }
        let copy_center = last
            .shapes
            .iter()
            .find_map(|clipped| find_copy_glyph(&clipped.shape))
            .expect("copy button should be rendered and hit-testable");
        let output = click_at(&ctx, screen, &mut model, &actions, copy_center);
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
    fn device_card_shows_live_latency_and_version() {
        let mut model = multi_device_model();
        let remote = limina_proto::PeerId([2; 16]);
        model.server.status.peers = vec![limina_ipc::PeerView {
            peer_id: peer_hex(remote),
            name: "desk".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: Some("0.5.0".to_owned()),
            rtt_ms: Some(0),
            rttvar_ms: Some(2),
        }];
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let render_texts = |model: &mut Model| {
            let ctx = egui::Context::default();
            AgentApp::install_style(&ctx);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1800.0));
            let mut texts = Vec::new();
            for _ in 0..2 {
                let output = layout_frame(&ctx, screen, model, &actions, Vec::new());
                texts.clear();
                for clipped in &output.shapes {
                    collect_shape_texts(&clipped.shape, &mut texts);
                }
            }
            texts
        };
        let texts = render_texts(&mut model);
        assert!(
            texts.iter().any(|text| text.contains("<1 ms")),
            "latency missing: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("0.5.0")),
            "version hint missing: {texts:?}"
        );

        model.server.status.peers[0].app_version = Some(env!("CARGO_PKG_VERSION").to_owned());
        model.server.status.peers[0].rtt_ms = Some(12);
        let texts = render_texts(&mut model);
        assert!(texts.iter().any(|text| text.contains("12 ms")));
        assert!(!texts.iter().any(|text| text.contains("0.5.0")));
    }

    #[test]
    fn device_connection_details_set_and_clear_pin_actions() {
        let mut model = multi_device_model();
        let remote = limina_proto::PeerId([2; 16]);
        let peer_id = peer_hex(remote);
        model.server.status.peers = vec![limina_ipc::PeerView {
            peer_id: peer_id.clone(),
            name: "desk".to_owned(),
            address: Some("203.0.113.10:29381".to_owned()),
            pinned_address: Some("203.0.113.10:29381".to_owned()),
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        }];
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 2200.0));
        let header_labels = [
            i18n::text(i18n::Lang::En, Key::LayoutConnectionDetails).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::LayoutConnectionDetails).to_owned(),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers = output_text_centers(&output);
        }
        let header = centers
            .iter()
            .find(|(text, _)| header_labels.contains(text))
            .map(|(_, center)| *center)
            .expect("connection details fold header missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, header);
        let mut texts = Vec::new();
        for _ in 0..4 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            texts.clear();
            for clipped in &output.shapes {
                collect_shape_texts(&clipped.shape, &mut texts);
            }
        }
        let label = [
            i18n::text(i18n::Lang::En, Key::LayoutPinnedAddress),
            i18n::text(i18n::Lang::Zh, Key::LayoutPinnedAddress),
        ];
        assert!(
            texts.iter().any(|text| label.contains(&text.as_str())),
            "pinned address label missing: {texts:?}"
        );
        let input = ctx
            .read_response(egui::Id::new(("peer-pinned-address", peer_id.as_str())))
            .expect("pinned address input missing");
        assert!(
            (input.rect.height() - ControlSize::Standard.height()).abs() < 0.5,
            "pinned address input height {} does not match Standard control height",
            input.rect.height()
        );

        model
            .draft
            .peer_pinned_address_drafts
            .insert(peer_id.clone(), "203.0.113.20:29381".to_owned());
        for _ in 0..2 {
            let _ = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        }
        let set_labels = [
            i18n::text(i18n::Lang::En, Key::LayoutPinnedAddressSet).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::LayoutPinnedAddressSet).to_owned(),
        ];
        let set_pos = output_text_centers(&layout_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            Vec::new(),
        ))
        .into_iter()
        .find(|(text, _)| set_labels.contains(text))
        .map(|(_, center)| center)
        .expect("pinned address Set control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, set_pos);
        let mut set_action = None;
        while let Ok(action) = received.try_recv() {
            if let Action::SetPeerPinnedAddress { peer_id, address } = action {
                set_action = Some((peer_id, address));
            }
        }
        assert_eq!(
            set_action,
            Some((peer_id.clone(), Some("203.0.113.20:29381".to_owned())))
        );

        for _ in 0..2 {
            let _ = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        }
        let clear_labels = [
            i18n::text(i18n::Lang::En, Key::LayoutPinnedAddressClear).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::LayoutPinnedAddressClear).to_owned(),
        ];
        let clear_pos = output_text_centers(&layout_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            Vec::new(),
        ))
        .into_iter()
        .find(|(text, _)| clear_labels.contains(text))
        .map(|(_, center)| center)
        .expect("pinned address Clear control missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, clear_pos);
        let mut clear_action = None;
        while let Ok(action) = received.try_recv() {
            if let Action::SetPeerPinnedAddress { peer_id, address } = action {
                clear_action = Some((peer_id, address));
            }
        }
        assert_eq!(clear_action, Some((peer_id, None)));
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
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
        fn collect_raw(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_raw(shape, texts);
                    }
                }
                _ => {}
            }
        }
        let mut raw = Vec::new();
        for clipped in &output.shapes {
            collect_raw(&clipped.shape, &mut raw);
        }
        assert!(
            raw.iter().any(|text| {
                text.contains(Glyph::Trash.ch()) && text.contains(t(Key::CommonCloseNetwork))
            }),
            "close network action should carry the Trash glyph: {raw:?}"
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
    fn calibratable_seams_bridge_offline_middle_machine() {
        let a = limina_proto::PeerId([1; 16]);
        let b = limina_proto::PeerId([2; 16]);
        let c = limina_proto::PeerId([3; 16]);
        let mut topology = limina_layout::Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b node");
        topology.upsert_node(c, "c").expect("c node");
        topology.set_position(a, a, 0, 0).expect("a position");
        topology.set_position(a, b, 1920, 0).expect("b position");
        topology.set_position(a, c, 3840, 0).expect("c position");
        topology
            .set_edge(a, a, limina_proto::Side::Right, b)
            .expect("a-b edge");
        topology
            .set_edge(a, b, limina_proto::Side::Right, c)
            .expect("b-c edge");
        let output = |peer: limina_proto::PeerId| limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: peer_hex(peer),
        };
        let local_layout = limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(a)],
            edges: Vec::new(),
        };
        let peer_outputs = vec![
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(b),
                revision: 1,
                outputs: vec![output(b)],
            },
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(c),
                revision: 1,
                outputs: vec![output(c)],
            },
        ];
        let peers = |b_connected: bool| {
            vec![
                limina_ipc::PeerView {
                    peer_id: peer_hex(b),
                    name: "b".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: b_connected,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                limina_ipc::PeerView {
                    peer_id: peer_hex(c),
                    name: "c".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
            ]
        };
        let seams = calibratable_seams(
            &topology,
            a,
            Some(&local_layout),
            &peer_outputs,
            &peers(false),
        );
        assert_eq!(
            seams
                .iter()
                .map(|edge| (
                    edge.from,
                    edge.from_output,
                    edge.side,
                    edge.to,
                    edge.to_output
                ))
                .collect::<Vec<_>>(),
            vec![(a, 0, limina_proto::Side::Right, c, 0)]
        );
        let seams = calibratable_seams(
            &topology,
            a,
            Some(&local_layout),
            &peer_outputs,
            &peers(true),
        );
        assert_eq!(
            seams
                .iter()
                .map(|edge| (
                    edge.from,
                    edge.from_output,
                    edge.side,
                    edge.to,
                    edge.to_output
                ))
                .collect::<Vec<_>>(),
            vec![(a, 0, limina_proto::Side::Right, b, 0)]
        );
    }

    #[test]
    fn layout_view_enables_calibration_button_when_middle_machine_is_offline() {
        let (mut model, _) = single_device_model();
        let local = limina_proto::PeerId([1; 16]);
        let middle = limina_proto::PeerId([2; 16]);
        let remote = limina_proto::PeerId([3; 16]);
        let mut topology = limina_layout::Topology::empty(local, "Studio");
        topology.upsert_node(middle, "middle").expect("middle node");
        topology.upsert_node(remote, "remote").expect("remote node");
        topology
            .set_position(local, local, 0, 0)
            .expect("local pos");
        topology
            .set_position(local, middle, 1920, 0)
            .expect("middle pos");
        topology
            .set_position(local, remote, 3840, 0)
            .expect("remote pos");
        topology
            .set_edge(local, local, limina_proto::Side::Right, middle)
            .expect("local-middle edge");
        topology
            .set_edge(local, middle, limina_proto::Side::Right, remote)
            .expect("middle-remote edge");
        let announce = topology.announcement();
        let output = |peer: limina_proto::PeerId| limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: peer_hex(peer),
        };
        model.server.status.topology = Some(announce.clone());
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(local)],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(middle),
                revision: 1,
                outputs: vec![output(middle)],
            },
            limina_ipc::PeerOutputs {
                peer_id: peer_hex(remote),
                revision: 1,
                outputs: vec![output(remote)],
            },
        ];
        model.server.status.peers = vec![
            limina_ipc::PeerView {
                peer_id: peer_hex(middle),
                name: "middle".to_owned(),
                address: None,
                pinned_address: None,
                connected: false,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            },
            limina_ipc::PeerView {
                peer_id: peer_hex(remote),
                name: "remote".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            },
        ];
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1500.0));
        let labels = [
            i18n::text(i18n::Lang::En, Key::LayoutCalibrate).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::LayoutCalibrate).to_owned(),
        ];
        let mut calibrate_pos = None;
        for _ in 0..2 {
            let output = layout_frame(&ctx, screen, &mut model, &actions, Vec::new());
            calibrate_pos = output_text_centers(&output)
                .into_iter()
                .find(|(text, _)| labels.iter().any(|label| text.contains(label)))
                .map(|(_, center)| center);
        }
        let calibrate_pos = calibrate_pos.expect("calibrate button missing");
        let _ = click_at(&ctx, screen, &mut model, &actions, calibrate_pos);
        let mut opened = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::CalibrationOpen { .. }) {
                opened = true;
            }
        }
        assert!(opened, "calibrate button must emit CalibrationOpen");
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
            name.x < label.x && label.x < rename.x,
            "network row order should be name, status, rename: name={name:?} label={label:?} rename={rename:?}"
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
            (network_input.rect.height() - ControlSize::Standard.height()).abs() < 0.5,
            "network rename input height {} does not match Standard control height",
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
            (device_input.rect.height() - ControlSize::Standard.height()).abs() < 0.5,
            "device rename input height {} does not match Standard control height",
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
    fn device_card_drop_sends_files_only_to_connected_remote_device() {
        let mut model = multi_device_model();
        model.server.status.peers.push(limina_ipc::PeerView {
            peer_id: "02".repeat(16),
            name: "desk".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        });
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1800.0));
        let run = |ctx: &egui::Context,
                   model: &mut Model,
                   events: Vec<egui::Event>,
                   hovered_files: Vec<egui::HoveredFile>,
                   dropped_files: Vec<egui::DroppedFile>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    hovered_files,
                    dropped_files,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            layout_view(ui, model, &actions);
                        });
                    });
                },
            )
        };
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = run(&ctx, &mut model, Vec::new(), Vec::new(), Vec::new());
            centers = output_text_centers(&output);
        }
        let remote_center = centers
            .iter()
            .filter(|(text, _)| text.eq_ignore_ascii_case("desk"))
            .map(|(_, center)| *center)
            .max_by(|a, b| a.y.total_cmp(&b.y))
            .expect("remote device card label");
        let temp = tempfile::tempdir().expect("tempdir");
        let dropped = temp.path().join("drop.txt");
        std::fs::write(&dropped, b"drop").expect("write");
        while received.try_recv().is_ok() {}

        let hover_output = run(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(remote_center)],
            vec![egui::HoveredFile {
                path: Some(dropped.clone()),
                ..Default::default()
            }],
            Vec::new(),
        );
        let mut texts = Vec::new();
        for clipped in &hover_output.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        let drop_labels = [
            i18n::text(i18n::Lang::En, Key::LayoutDropFiles).to_owned(),
            i18n::text(i18n::Lang::Zh, Key::LayoutDropFiles).to_owned(),
        ];
        assert!(
            texts.iter().any(|text| drop_labels.contains(text)),
            "connected remote card must show the drop hint: {texts:?}"
        );
        assert!(
            received.try_recv().is_err(),
            "hovering files must not start a transfer"
        );

        let _ = run(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(remote_center)],
            Vec::new(),
            vec![egui::DroppedFile {
                path: Some(dropped.clone()),
                ..Default::default()
            }],
        );
        match received.try_recv() {
            Ok(Action::SendDirectFiles { peer_id, paths }) => {
                assert_eq!(peer_id, "02".repeat(16));
                assert_eq!(paths, vec![dropped.clone()]);
            }
            other => panic!("expected direct send action, got {other:?}"),
        }

        for peer in &mut model.server.status.peers {
            if peer.peer_id == "02".repeat(16) {
                peer.connected = false;
            }
        }
        let _ = run(&ctx, &mut model, Vec::new(), Vec::new(), Vec::new());
        let _ = run(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(remote_center)],
            Vec::new(),
            vec![egui::DroppedFile {
                path: Some(dropped.clone()),
                ..Default::default()
            }],
        );
        assert!(
            received.try_recv().is_err(),
            "offline device must not receive dropped files"
        );

        let local_center = centers
            .iter()
            .filter(|(text, _)| {
                let local = i18n::text(i18n::Lang::En, Key::CommonThisNode);
                let zh_local = i18n::text(i18n::Lang::Zh, Key::CommonThisNode);
                text == local || text == zh_local
            })
            .map(|(_, center)| *center)
            .next()
            .expect("local device card marker");
        let _ = run(
            &ctx,
            &mut model,
            vec![egui::Event::PointerMoved(local_center)],
            Vec::new(),
            vec![egui::DroppedFile {
                path: Some(dropped),
                ..Default::default()
            }],
        );
        assert!(
            received.try_recv().is_err(),
            "local device must not receive dropped files"
        );
    }
}
