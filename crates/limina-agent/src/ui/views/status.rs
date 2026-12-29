use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{self, Key, t};
use crate::model::{
    Action, ConnectionIssueFingerprint, DeviceDirectory, DismissedConnectionIssue, Model,
    OfflinePrimaryAction, PeerErrorIdentity, StatusHomeState, SyncErrorIdentity, action_enabled,
    can_toggle_game_mode, editable_local_device_name, emergency_shortcut_label,
    emergency_summary_label, local_device_label, normalized_device_name, offline_primary_action,
    paired_device_count, status_home_state,
};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::theme::*;
use super::super::widgets::StatusTone;
use super::layout::peer_hex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureBlockCode {
    AdminWindow,
    SecureDesktop,
    ProtectedWindow,
    QueryUnavailable,
    HelperUnavailable,
    Unknown,
}

impl CaptureBlockCode {
    pub(crate) fn from_reason(reason: &str) -> Self {
        let lower = reason.trim().to_ascii_lowercase();
        if lower.contains("secure desktop") {
            Self::SecureDesktop
        } else if lower.contains("higher integrity") {
            Self::AdminWindow
        } else if lower.contains("inaccessible or protected") || lower.contains("protected process")
        {
            Self::ProtectedWindow
        } else if lower.contains("helper token") || lower.contains("localsystem") {
            Self::HelperUnavailable
        } else if lower.contains("unavailable") {
            Self::QueryUnavailable
        } else {
            Self::Unknown
        }
    }

    pub(crate) const fn as_code(self) -> &'static str {
        match self {
            Self::AdminWindow => "admin_window",
            Self::SecureDesktop => "secure_desktop",
            Self::ProtectedWindow => "protected_window",
            Self::QueryUnavailable => "query_unavailable",
            Self::HelperUnavailable => "helper_unavailable",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self.as_code() {
            "admin_window" => t(Key::StatusBlockedAdmin),
            "secure_desktop" => t(Key::StatusBlockedSecureDesktop),
            "protected_window" => t(Key::StatusBlockedProtected),
            "query_unavailable" => t(Key::StatusBlockedUnavailable),
            "helper_unavailable" => t(Key::StatusBlockedHelper),
            _ => t(Key::StatusBlockedUnknown),
        }
    }
}

pub(crate) fn capture_block_message(reason: &str) -> &'static str {
    CaptureBlockCode::from_reason(reason).message()
}

pub(crate) fn capture_blocking_reason(status: &limina_ipc::Status) -> Option<&str> {
    status
        .capture_block_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
}

pub(crate) fn capture_block_status_text(status: &limina_ipc::Status) -> Option<String> {
    if let Some(reason) = capture_blocking_reason(status) {
        Some(capture_block_message(reason).to_owned())
    } else if status.session == "blocked" {
        Some(t(Key::StatusBlockedDetail).to_owned())
    } else {
        None
    }
}

pub(crate) fn device_online_counts(status: &limina_ipc::Status) -> (usize, usize) {
    let local = status.local_peer_id.trim().to_ascii_lowercase();
    let mut all = BTreeSet::new();
    let mut online = BTreeSet::new();
    let mut insert = |peer_id: &str| {
        let key = peer_id.trim().to_ascii_lowercase();
        if !key.is_empty() && key != local {
            all.insert(key);
        }
    };
    for peer in &status.peers {
        insert(&peer.peer_id);
        if peer.connected {
            let key = peer.peer_id.trim().to_ascii_lowercase();
            if !key.is_empty() && key != local {
                online.insert(key);
            }
        }
    }
    if let Some(topology) = &status.topology {
        for node in &topology.nodes {
            insert(&peer_hex(node.peer));
        }
    }
    for network in &status.networks {
        for member in &network.members {
            insert(&member.peer_id);
        }
    }
    let total = paired_device_count(status);
    let online = online.into_iter().filter(|id| all.contains(id)).count();
    (online.min(total), total)
}

pub(crate) fn sync_error_reason_label(code: &str) -> &'static str {
    match code.trim().to_ascii_lowercase().as_str() {
        "validation" => t(Key::StatusSyncErrorValidation),
        "sender" => t(Key::StatusSyncErrorSender),
        "membership" => t(Key::StatusSyncErrorMembership),
        "member" => t(Key::StatusSyncErrorMember),
        "certificate" => t(Key::StatusSyncErrorCertificate),
        "topology" => t(Key::StatusSyncErrorTopology),
        _ => t(Key::StatusSyncErrorUnknown),
    }
}

pub(crate) fn sync_error_label(
    error: &limina_ipc::NetworkSyncError,
    names: &DeviceDirectory,
) -> String {
    let reason = sync_error_reason_label(&error.code).to_owned();
    match error
        .peer_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(peer_id) => {
            let device = names.label(peer_id);
            i18n::format(
                Key::StatusSyncErrorFrom,
                &[("device", &device), ("reason", &reason)],
            )
        }
        None => reason,
    }
}

fn offline_detail_key_for(windows: bool, service_installed: bool) -> Key {
    if windows && service_installed {
        Key::StatusDaemonOfflineDetailWindowsService
    } else if windows {
        Key::StatusDaemonOfflineDetailWindows
    } else {
        Key::StatusDaemonOfflineDetail
    }
}

fn offline_detail_key(model: &Model) -> Key {
    offline_detail_key_for(cfg!(windows), model.windows_service_installed)
}

fn offline_primary_label_for(windows: bool, service_installed: bool) -> Key {
    if windows && service_installed {
        Key::StatusStartService
    } else if windows {
        Key::StatusStartPortable
    } else {
        Key::StatusInitialize
    }
}

fn multi_focus_title(model: &Model) -> Key {
    let status = &model.server.status;
    if status.session == "blocked" {
        Key::StatusTitleBlocked
    } else if status.capture != "on" {
        Key::StatusTitleCaptureOff
    } else if status.peer.is_some() {
        Key::StatusTitleRemote
    } else {
        Key::StatusTitleThisScreen
    }
}

fn multi_focus_detail(model: &Model) -> Key {
    let status = &model.server.status;
    if status.session == "blocked" {
        Key::StatusBlockedDetail
    } else if status.capture != "on" {
        Key::StatusDetailCaptureOff
    } else if status.peer.is_some() {
        Key::StatusDetailRemote
    } else {
        Key::StatusDetailThisScreen
    }
}

fn focus_title(model: &Model) -> Key {
    match status_home_state(model) {
        StatusHomeState::Offline => Key::StatusDaemonOfflineTitle,
        StatusHomeState::Welcome => Key::StatusWelcomeTitle,
        StatusHomeState::SingleDevice => Key::StatusSingleDeviceTitle,
        StatusHomeState::MultiDevice => multi_focus_title(model),
    }
}

fn focus_detail(model: &Model) -> Key {
    match status_home_state(model) {
        StatusHomeState::Offline => offline_detail_key(model),
        StatusHomeState::Welcome => Key::StatusWelcomeDetail,
        StatusHomeState::SingleDevice => Key::StatusSingleDeviceDetail,
        StatusHomeState::MultiDevice => multi_focus_detail(model),
    }
}

fn active_network_info(model: &Model) -> Option<(String, String)> {
    let id = model.server.status.active_network.as_deref()?.trim();
    if id.is_empty() {
        return None;
    }
    let name = model
        .server
        .status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(id))
        .map(|network| i18n::display_network_name(&network.name).to_owned())
        .unwrap_or_else(|| t(Key::CommonNone).to_owned());
    Some((id.to_owned(), name))
}

fn status_sentence(model: &Model) -> String {
    let status = &model.server.status;
    match status_home_state(model) {
        StatusHomeState::Offline => t(offline_detail_key(model)).to_owned(),
        StatusHomeState::Welcome => t(Key::StatusWelcomeDetail).to_owned(),
        StatusHomeState::SingleDevice => {
            let network = active_network_info(model)
                .map(|(_, name)| name)
                .unwrap_or_else(|| t(Key::CommonNone).to_owned());
            i18n::format(Key::StatusSentenceSingle, &[("network", &network)])
        }
        StatusHomeState::MultiDevice => {
            let local = local_device_label(status);
            if status.session == "blocked" {
                match capture_blocking_reason(status) {
                    Some(reason) => i18n::format(
                        Key::StatusBlockedOnDevice,
                        &[
                            ("device", &local),
                            ("reason", capture_block_message(reason)),
                        ],
                    ),
                    None => i18n::format(Key::StatusSentenceBlocked, &[("device", &local)]),
                }
            } else if status.capture != "on" {
                i18n::format(Key::StatusSentenceCaptureOff, &[("device", &local)])
            } else if let Some(peer) = status.peer.as_deref() {
                let names = DeviceDirectory::from_status(status);
                let device = names.label(peer);
                i18n::format(
                    Key::StatusSentenceRemote,
                    &[("device", &device), ("local", &local)],
                )
            } else {
                i18n::format(Key::StatusSentenceThisDevice, &[("device", &local)])
            }
        }
    }
}

pub(crate) fn participation_label(value: &str) -> &'static str {
    match value {
        "active" => t(Key::StatusParticipatingActive),
        "away" => t(Key::StatusParticipatingAway),
        "left" => t(Key::StatusParticipatingLeft),
        "closed" => t(Key::StatusParticipatingClosed),
        _ => t(Key::CommonNotReported),
    }
}

pub(crate) fn capture_label(value: &str) -> &'static str {
    if value == "on" {
        t(Key::StatusCaptureOn)
    } else {
        t(Key::StatusCaptureOff)
    }
}

pub(crate) fn mesh_port_label(status: &limina_ipc::Status) -> Option<String> {
    if status.listen_port == 0 {
        return None;
    }
    Some(match status.port_fallback_from {
        Some(from) => i18n::format(
            Key::DiagnosticsPortFallbackFrom,
            &[
                ("port", &status.listen_port.to_string()),
                ("from", &from.to_string()),
            ],
        ),
        None => status.listen_port.to_string(),
    })
}

pub(crate) fn effective_label(value: bool) -> &'static str {
    if value {
        t(Key::StatusEffectiveOn)
    } else {
        t(Key::StatusEffectiveOff)
    }
}

pub(crate) fn session_label(value: &str) -> &'static str {
    match value {
        "allowed" => t(Key::StatusSessionAllowed),
        "locked" => t(Key::StatusSessionLocked),
        "inactive" => t(Key::StatusSessionInactive),
        "blocked" => t(Key::StatusSessionBlocked),
        _ => t(Key::StatusSessionUnknown),
    }
}

fn lease_state_label(state: &str) -> &'static str {
    match state {
        "active" => t(Key::StatusLeaseStateActive),
        "provisional" => t(Key::StatusLeaseStateProvisional),
        _ => t(Key::CommonNotReported),
    }
}

fn lease_peer_label(
    peer: &str,
    state: &str,
    remaining_ms: u64,
    key: Key,
    names: &DeviceDirectory,
) -> String {
    i18n::format(
        key,
        &[
            ("peer", &names.label(peer)),
            ("state", lease_state_label(state)),
            ("seconds", &(remaining_ms / 1000).to_string()),
        ],
    )
}

pub(crate) fn outbound_label(
    lease: Option<&limina_ipc::LeaseView>,
    names: &DeviceDirectory,
) -> String {
    match lease {
        Some(lease) => lease_peer_label(
            &lease.target,
            &lease.state,
            lease.remaining_ms,
            Key::StatusOutboundValue,
            names,
        ),
        None => t(Key::StatusLeaseNone).to_owned(),
    }
}

pub(crate) fn inbounds_label(leases: &[limina_ipc::LeaseView], names: &DeviceDirectory) -> String {
    if leases.is_empty() {
        return t(Key::StatusLeaseNone).to_owned();
    }
    leases
        .iter()
        .map(|lease| {
            lease_peer_label(
                &lease.source,
                &lease.state,
                lease.remaining_ms,
                Key::StatusInboundValue,
                names,
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn reject_reason_label(reason: &str) -> String {
    let key = match reason {
        "Away" => Key::StatusRejectAway,
        "Locked" => Key::StatusRejectLocked,
        "NoLease" => Key::StatusRejectNoLease,
        "LeaseBusy" => Key::StatusRejectBusy,
        "Cooldown" => Key::StatusRejectCooldown,
        "EdgeSuppressed" => Key::StatusRejectEdgeSuppressed,
        "Unreachable" => Key::StatusRejectUnreachable,
        "CaptureOff" => Key::StatusRejectCaptureOff,
        "LeaseExpired" => Key::StatusRejectExpired,
        "SourceMismatch" => Key::StatusRejectSourceMismatch,
        "NotTarget" => Key::StatusRejectNotTarget,
        "SessionUnavailable" => Key::StatusRejectSession,
        "InvalidInput" => Key::StatusRejectInvalid,
        "LocalInput" => Key::StatusRejectLocalInput,
        _ => Key::StatusRejectUnknown,
    };
    t(key).to_owned()
}

pub(crate) fn reject_label(reject: &limina_ipc::RejectView, names: &DeviceDirectory) -> String {
    i18n::format(
        Key::StatusRejectValue,
        &[
            ("peer", &names.label(&reject.peer)),
            ("reason", &reject_reason_label(&reject.reason)),
        ],
    )
}

pub(crate) fn device_name_control(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    if let Some(mut draft) = model.draft.device_name_draft.clone() {
        let mut submit = false;
        let mut cancel = false;
        let mut changed = false;
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            ui.label(label(t(Key::StatusDevice)));
            let response =
                AgentApp::rename_input(ui, egui::Id::new("device-rename-input"), &mut draft, 180.0);
            changed = response.changed();
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if AgentApp::primary_button_width_enabled(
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
            model.draft.device_name_draft = Some(draft.clone());
        }
        if submit {
            match normalized_device_name(&draft) {
                Ok(name) => {
                    model.draft.device_name_draft = Some(draft);
                    let _ = actions.send(Action::SetDeviceName(name));
                }
                Err(error) => {
                    model.draft.device_name_draft = Some(draft);
                    model.error = Some(error);
                }
            }
        } else if cancel {
            model.draft.device_name_draft = None;
            model.error = None;
        }
    } else {
        let action = AgentApp::entity_header_row(
            ui,
            &local_device_label(&model.server.status),
            Some((t(Key::StatusDevice), muted_tone())),
            Some(t(Key::CommonRename)),
        );
        if action.is_some_and(|response| response.clicked()) {
            model.draft.device_name_draft = Some(editable_local_device_name(&model.server.status));
            model.error = None;
        }
    }
}

pub(crate) fn peer_error_label(error: &limina_proto::LastPeerError) -> String {
    let reason = match error.code {
        limina_proto::PeerErrorCode::VersionMismatch => t(Key::DiagnosticsPeerErrorVersionMismatch),
        limina_proto::PeerErrorCode::NetworkMismatch => t(Key::DiagnosticsPeerErrorNetworkMismatch),
        limina_proto::PeerErrorCode::CertificateMismatch => {
            t(Key::DiagnosticsPeerErrorCertificateMismatch)
        }
        limina_proto::PeerErrorCode::Unauthenticated => t(Key::DiagnosticsPeerErrorUnauthenticated),
        limina_proto::PeerErrorCode::UnknownFrame => t(Key::DiagnosticsPeerErrorUnknownFrame),
        limina_proto::PeerErrorCode::TlsHandshake => t(Key::DiagnosticsPeerErrorTlsHandshake),
        limina_proto::PeerErrorCode::Protocol => t(Key::DiagnosticsPeerErrorProtocol),
    };
    let age = peer_error_age(error.timestamp_ms);
    let peer_version = error
        .peer_version
        .as_deref()
        .filter(|version| !version.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| t(Key::DiagnosticsPeerErrorVersionUnknown).to_owned());
    i18n::format(
        Key::DiagnosticsPeerErrorSummary,
        &[
            ("reason", reason),
            ("peer", peer_version.as_str()),
            ("local", &error.local_version),
            ("age", &age),
        ],
    )
}

fn peer_error_age(timestamp_ms: u64) -> String {
    let seconds = now_unix_ms().saturating_sub(timestamp_ms) / 1000;
    if seconds < 5 {
        return t(Key::DiagnosticsPeerErrorJustNow).to_owned();
    }
    let (value, key) = if seconds < 60 {
        (seconds, Key::DiagnosticsPeerErrorSecondsAgo)
    } else if seconds < 3600 {
        (seconds / 60, Key::DiagnosticsPeerErrorMinutesAgo)
    } else if seconds < 86_400 {
        (seconds / 3600, Key::DiagnosticsPeerErrorHoursAgo)
    } else {
        (seconds / 86_400, Key::DiagnosticsPeerErrorDaysAgo)
    };
    i18n::format(key, &[("value", &value.to_string())])
}

pub(crate) fn lock_access_label(status: &limina_ipc::Status) -> &'static str {
    if status.remote_lock_allowed {
        t(Key::StatusGrantAllowed)
    } else {
        t(Key::StatusGrantDenied)
    }
}

fn diagnostics_button_width(ui: &egui::Ui) -> f32 {
    let text = icons::labelled_tone(
        Glyph::Wrench,
        ink(),
        t(Key::StatusDiagnostics),
        ControlSize::Standard.icon_size(),
        egui::FontId::new(ControlSize::Standard.font_size(), semibold_family()),
        ink(),
    );
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    (galley.size().x + 2.0 * ControlSize::Standard.padding().x)
        .max(ControlWidth::Regular.resolve(0.0))
}

fn status_header_inline_fits(available_width: f32, title_width: f32, button_width: f32) -> bool {
    title_width + SPACE_2 + button_width <= available_width
}

fn diagnostics_button(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    if AgentApp::secondary_button_width_enabled(
        ui,
        icons::with_text(Glyph::Wrench, t(Key::StatusDiagnostics)),
        ControlWidth::Regular,
        true,
    )
    .clicked()
    {
        model.diagnostics_open = true;
        model.node_log_tail = None;
        model.node_log_loading = true;
        let _ = actions.send(Action::LoadNodeLog);
    }
}

fn status_header(
    ui: &mut egui::Ui,
    model: &mut Model,
    title: &str,
    detail: &str,
    actions: &UnboundedSender<Action>,
) {
    ui.add_space(SPACE_5);
    let available = ui.available_width();
    let title_galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), TypeRole::PageTitle.font_id(), ink());
    let button_width = diagnostics_button_width(ui);
    if status_header_inline_fits(available, title_galley.size().x, button_width) {
        AgentApp::aligned_row(ui, ControlSize::Standard.height(), |ui| {
            ui.label(type_text(TypeRole::PageTitle, title));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                diagnostics_button(ui, model, actions);
            });
        });
    } else {
        ui.label(type_text(TypeRole::PageTitle, title));
        ui.add_space(SPACE_2);
        ui.horizontal_wrapped(|ui| {
            diagnostics_button(ui, model, actions);
        });
    }
    ui.add_space(SPACE_2);
    prose(ui, TypeRole::Body, detail);
}

fn has_saved_networks(model: &Model) -> bool {
    model
        .server
        .status
        .networks
        .iter()
        .any(|network| !network.closed)
}

fn take_focus_button(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
    let enabled = action_enabled(model, &Action::TakeFocus);
    let response = AgentApp::secondary_button_width_enabled(
        ui,
        icons::with_text(Glyph::Keyboard, t(Key::StatusTakeFocus)),
        ControlWidth::Wide,
        enabled,
    )
    .on_hover_text(t(Key::StatusTakeFocusHint));
    if response.clicked() {
        let _ = actions.send(Action::TakeFocus);
    }
    if !enabled {
        pending_indicator(ui);
    }
}

fn game_mode_capsule(ui: &mut egui::Ui, model: &Model, actions: &UnboundedSender<Action>) {
    if !model.server.status.game_mode_active {
        return;
    }
    ui.add_space(SPACE_2);
    egui::Frame::new()
        .fill(accent_soft())
        .stroke(egui::Stroke::new(1.0_f32, accent()))
        .corner_radius(12)
        .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_1 as i8))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let shortcut = emergency_shortcut_label(&model.server.status);
                ui.label(
                    egui::RichText::new(i18n::format(
                        Key::StatusGameModeActive,
                        &[("shortcut", &shortcut)],
                    ))
                    .family(semibold_family())
                    .size(LABEL_SIZE)
                    .color(ink()),
                );
                if AgentApp::secondary_button_width_enabled(
                    ui,
                    t(Key::StatusGameModeDisable),
                    ControlWidth::Narrow,
                    true,
                )
                .clicked()
                {
                    let _ = actions.send(Action::SetGameMode(false));
                }
            });
        });
}

fn status_controls(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    has_network: bool,
    show_return_local: bool,
    primary_resume: bool,
) {
    if primary_resume && has_network && model.server.status.capture != "on" {
        if AgentApp::primary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Play, t(Key::StatusResumeCapture)),
            ControlWidth::Fill,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::Resume);
        }
        ui.add_space(SPACE_2);
    }
    AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
        if model.server.status.capture == "on" {
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Pause, t(Key::StatusPause)),
                ControlWidth::Regular,
                true,
            )
            .clicked()
            {
                let _ = actions.send(Action::Suspend);
            }
        } else if has_network
            && !primary_resume
            && AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Play, t(Key::StatusResumeCapture)),
                ControlWidth::Regular,
                true,
            )
            .clicked()
        {
            let _ = actions.send(Action::Resume);
        }
        take_focus_button(ui, model, actions);
        if show_return_local && model.server.status.outbound.is_some() {
            let enabled = action_enabled(model, &Action::ReleaseTarget);
            if AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::ArrowRight, t(Key::CommonReturnLocal)),
                ControlWidth::Regular,
                enabled,
            )
            .clicked()
            {
                let _ = actions.send(Action::ReleaseTarget);
            }
            if !enabled {
                pending_indicator(ui);
            }
        }
        if crate::model::service_online(model)
            && has_saved_networks(model)
            && AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(Glyph::Networks, t(Key::StatusSwitchNetwork)),
                ControlWidth::Regular,
                true,
            )
            .clicked()
        {
            model.network_switcher_open = true;
        }
        let suppressed = model.server.status.edge_suppressed;
        let suppress_label = if suppressed {
            t(Key::SettingsEdgeSuppressResume)
        } else {
            t(Key::SettingsEdgeSuppressPause)
        };
        let suppress_icon = if suppressed {
            Glyph::Play
        } else {
            Glyph::Pause
        };
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(suppress_icon, suppress_label),
            ControlWidth::Regular,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::SetEdgeSuppress(!suppressed));
        }
        let game_mode_active = model.server.status.game_mode_active;
        if can_toggle_game_mode(model)
            && AgentApp::secondary_button_width_enabled(
                ui,
                icons::with_text(
                    Glyph::Crosshair,
                    if game_mode_active {
                        t(Key::StatusGameModeDisable)
                    } else {
                        t(Key::StatusGameModeEnable)
                    },
                ),
                ControlWidth::Regular,
                true,
            )
            .clicked()
        {
            let _ = actions.send(Action::SetGameMode(!game_mode_active));
        }
        let enabled = action_enabled(model, &Action::Reconnect);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Refresh, t(Key::CommonReconnect)),
            ControlWidth::Regular,
            enabled,
        )
        .clicked()
        {
            let _ = actions.send(Action::Reconnect);
        }
        if !enabled {
            pending_indicator(ui);
        }
    });
}

pub(crate) fn pending_indicator(ui: &mut egui::Ui) {
    ui.spinner();
    ui.label(secondary(t(Key::CommonWorking)));
}

fn banner_label(icon: Option<(Glyph, egui::Color32)>, text: &str) -> egui::WidgetText {
    let font = egui::FontId::proportional(BODY_SIZE);
    match icon {
        Some((glyph, tone)) => icons::labelled_tone(glyph, tone, text, BODY_SIZE, font, ink()),
        None => egui::RichText::new(text)
            .size(BODY_SIZE)
            .color(ink())
            .into(),
    }
}

fn layout_warning_banner(ui: &mut egui::Ui) {
    egui::Frame::new()
        .fill(warning_soft())
        .stroke(egui::Stroke::new(HAIRLINE, warning()))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let content = banner_label(
                Some((Glyph::Warning, warning())),
                t(Key::StatusLayoutWarning),
            );
            ui.add(egui::Label::new(content).wrap());
        });
}

fn status_notice_banner(ui: &mut egui::Ui, text: &str, urgent: bool) {
    let tone = if urgent { error_tone() } else { warning() };
    let fill = if urgent { error_soft() } else { warning_soft() };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(HAIRLINE, tone))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let icon = Some((Glyph::Warning, tone));
            ui.add(egui::Label::new(banner_label(icon, text)).wrap());
        });
}

fn firewall_guidance_banner(ui: &mut egui::Ui, model: &mut Model) {
    let needed = model
        .server
        .status
        .last_peer_error
        .as_ref()
        .is_some_and(|error| error.code == limina_proto::PeerErrorCode::TlsHandshake)
        || model.server.status.pairing_error.is_some();
    if !needed {
        return;
    }
    if model.ensure_firewall_status() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(50));
    }
    let Some(command) = model.firewall_hint_command() else {
        return;
    };
    let mut copy = false;
    egui::Frame::new()
        .fill(warning_soft())
        .stroke(egui::Stroke::new(HAIRLINE, warning()))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let text_width = (ui.available_width() - 150.0).max(120.0);
                ui.scope(|ui| {
                    ui.set_max_width(text_width);
                    ui.add(
                        egui::Label::new(banner_label(
                            Some((Glyph::Warning, warning())),
                            t(Key::StatusFirewallHint),
                        ))
                        .wrap(),
                    );
                });
                if AgentApp::compact_button(
                    ui,
                    icons::with_text(Glyph::Copy, t(Key::DiagnosticsFirewallCopy)),
                )
                .clicked()
                {
                    copy = true;
                }
            });
        });
    if copy {
        ui.ctx().copy_text(command);
        model.notice = Some(t(Key::DiagnosticsCopied).to_owned());
    }
    ui.add_space(SPACE_3);
}

fn capture_state_banners(ui: &mut egui::Ui, model: &Model) {
    let status = &model.server.status;
    if let Some(reason) = capture_block_status_text(status) {
        status_notice_banner(ui, &reason, true);
        ui.add_space(SPACE_3);
    }
}

/// How long a connection-issue banner stays visible after its error was
/// recorded. The error itself remains in `server.status` and diagnostics; the
/// banner only auto-hides once it is no longer recent.
const CONNECTION_ISSUE_DISPLAY_TTL: Duration = Duration::from_secs(30 * 60);
const CONNECTION_ISSUE_FRESH_REPAINT: Duration = Duration::from_secs(2);
const CONNECTION_ISSUE_STALE_REPAINT: Duration = Duration::from_secs(30);

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

pub(crate) fn connection_issue_fingerprint(
    status: &limina_ipc::Status,
) -> Option<ConnectionIssueFingerprint> {
    let last_peer = status
        .last_peer_error
        .as_ref()
        .map(|error| PeerErrorIdentity {
            timestamp_ms: error.timestamp_ms,
            code: error.code,
            peer_id: error.peer_id.clone(),
            peer_version: error.peer_version.clone(),
            local_version: error.local_version.clone(),
        });
    let network_sync = status
        .network_sync_error
        .as_ref()
        .map(|error| SyncErrorIdentity {
            timestamp_ms: error.timestamp_ms,
            code: error.code.clone(),
            peer_id: error.peer_id.clone(),
            epoch: error.epoch,
            detail: error.detail.clone(),
        });
    (last_peer.is_some() || network_sync.is_some()).then_some(ConnectionIssueFingerprint {
        last_peer,
        network_sync,
    })
}

fn connection_issue_latest_timestamp_ms(status: &limina_ipc::Status) -> Option<u64> {
    status
        .last_peer_error
        .as_ref()
        .map(|error| error.timestamp_ms)
        .into_iter()
        .chain(
            status
                .network_sync_error
                .as_ref()
                .map(|error| error.timestamp_ms),
        )
        .max()
}

fn connection_issue_fresh(timestamp_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(timestamp_ms) < CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64
}

fn connection_issue_has_visible_error(status: &limina_ipc::Status, now_ms: u64) -> bool {
    status
        .last_peer_error
        .as_ref()
        .is_some_and(|error| connection_issue_fresh(error.timestamp_ms, now_ms))
        || status
            .network_sync_error
            .as_ref()
            .is_some_and(|error| connection_issue_fresh(error.timestamp_ms, now_ms))
}

/// True when the banner should be drawn. Expired errors are hidden, and a
/// dismissal suppresses only the fingerprint it was recorded for for the
/// lifetime of the process; a new fingerprint reopens the banner.
pub(crate) fn connection_issue_visible(
    dismissed: Option<&DismissedConnectionIssue>,
    status: &limina_ipc::Status,
    fingerprint: &ConnectionIssueFingerprint,
    now_ms: u64,
) -> bool {
    connection_issue_has_visible_error(status, now_ms)
        && dismissed.is_none_or(|dismissed| dismissed.fingerprint != *fingerprint)
}

/// Refresh cadence for the relative age in the banner: every couple of
/// seconds while the error is fresh, then once every 30 seconds. The interval
/// is capped so the banner repaints promptly when its display window expires.
pub(crate) fn connection_issue_repaint_interval(
    status: &limina_ipc::Status,
    now_ms: u64,
) -> Duration {
    let Some(timestamp) = connection_issue_latest_timestamp_ms(status) else {
        return CONNECTION_ISSUE_STALE_REPAINT;
    };
    let age_ms = now_ms.saturating_sub(timestamp);
    let cadence = if age_ms < 60_000 {
        CONNECTION_ISSUE_FRESH_REPAINT
    } else {
        CONNECTION_ISSUE_STALE_REPAINT
    };
    let ttl_ms = CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64;
    let remaining_ms = ttl_ms - age_ms.min(ttl_ms);
    cadence.min(Duration::from_millis(remaining_ms))
}

fn connection_issue_banner(
    ui: &mut egui::Ui,
    status: &limina_ipc::Status,
    repaint_after: Duration,
    now_ms: u64,
) -> bool {
    let names = DeviceDirectory::from_status(status);
    let mut lines = Vec::new();
    if let Some(error) = status
        .last_peer_error
        .as_ref()
        .filter(|error| connection_issue_fresh(error.timestamp_ms, now_ms))
    {
        lines.push(i18n::format(
            Key::StatusConnectionIssueLine,
            &[
                ("label", t(Key::DiagnosticsLastPeerError)),
                ("detail", &peer_error_label(error)),
            ],
        ));
    }
    if let Some(error) = status
        .network_sync_error
        .as_ref()
        .filter(|error| connection_issue_fresh(error.timestamp_ms, now_ms))
    {
        lines.push(i18n::format(
            Key::StatusConnectionIssueLine,
            &[
                ("label", t(Key::DiagnosticsSyncError)),
                ("detail", &sync_error_label(error, &names)),
            ],
        ));
    }
    if lines.is_empty() {
        return false;
    }
    ui.ctx().request_repaint_after(repaint_after);
    connection_issue_notice_banner(ui, &lines.join("\n"))
}

fn connection_issue_notice_banner(ui: &mut egui::Ui, text: &str) -> bool {
    let tone = error_tone();
    let mut dismissed = false;
    egui::Frame::new()
        .fill(error_soft())
        .stroke(egui::Stroke::new(HAIRLINE, tone))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let text_width = (ui.available_width() - 30.0).max(1.0);
                ui.scope(|ui| {
                    ui.set_max_width(text_width);
                    let content = banner_label(Some((Glyph::Warning, tone)), text);
                    ui.add(egui::Label::new(content).wrap());
                });
                dismissed = AgentApp::icon_button(ui, Glyph::Close, t(Key::CommonClose)).clicked();
            });
        });
    dismissed
}

fn connection_issue_banners(ui: &mut egui::Ui, model: &mut Model) {
    let now_ms = now_unix_ms();
    let Some(fingerprint) = connection_issue_fingerprint(&model.server.status) else {
        return;
    };
    let dismissed = model.dismissed_connection_issue.as_ref();
    if !connection_issue_visible(dismissed, &model.server.status, &fingerprint, now_ms) {
        return;
    }
    model.dismissed_connection_issue = None;
    let repaint_after = connection_issue_repaint_interval(&model.server.status, now_ms);
    if connection_issue_banner(ui, &model.server.status, repaint_after, now_ms) {
        model.dismissed_connection_issue = Some(DismissedConnectionIssue { fingerprint });
    }
    ui.add_space(SPACE_3);
}

fn emergency_footer(ui: &mut egui::Ui, model: &Model) {
    ui.add_space(SPACE_3);
    AgentApp::metadata_row(ui, |ui| {
        if model.server.status.capture != "on" {
            ui.label(label(t(Key::StatusCapturePausedLabel)));
        }
        ui.label(label(t(Key::StatusEmergencyFocus)));
        ui.label(
            egui::RichText::new(emergency_summary_label(&model.server.status))
                .family(semibold_family())
                .size(SECONDARY_SIZE)
                .color(muted_tone()),
        );
    });
}

fn offline_status_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    status_header(
        ui,
        model,
        t(focus_title(model)),
        t(focus_detail(model)),
        actions,
    );
    ui.add_space(SPACE_5);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        AgentApp::aligned_row_wrapped(ui, ControlSize::Standard.height(), |ui| {
            match offline_primary_action(model) {
                OfflinePrimaryAction::StartService => {
                    let label =
                        offline_primary_label_for(cfg!(windows), model.windows_service_installed);
                    if AgentApp::primary_button_width_enabled(
                        ui,
                        icons::with_text(Glyph::Play, t(label)),
                        ControlWidth::Wide,
                        !model.busy,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::Initialize);
                    }
                    if AgentApp::secondary_button_width_enabled(
                        ui,
                        icons::with_text(Glyph::Refresh, t(Key::StatusRetry)),
                        ControlWidth::Regular,
                        true,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::Refresh);
                    }
                }
                OfflinePrimaryAction::StartPortableNode => {
                    if AgentApp::primary_button_width_enabled(
                        ui,
                        icons::with_text(Glyph::Play, t(Key::StatusStartPortable)),
                        ControlWidth::Wide,
                        !model.busy,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::StartPortableNode);
                    }
                    if AgentApp::secondary_button_width_enabled(
                        ui,
                        icons::with_text(Glyph::Refresh, t(Key::StatusRetry)),
                        ControlWidth::Regular,
                        true,
                    )
                    .clicked()
                    {
                        let _ = actions.send(Action::Refresh);
                    }
                }
            }
            if model.busy {
                ui.spinner();
            }
        });
    });
}

fn welcome_status_view(ui: &mut egui::Ui, model: &mut Model, actions: &UnboundedSender<Action>) {
    status_header(
        ui,
        model,
        t(focus_title(model)),
        &status_sentence(model),
        actions,
    );
    ui.add_space(SPACE_5);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        AgentApp::status_row(
            ui,
            t(Key::StatusDevice),
            &local_device_label(&model.server.status),
            StatusTone::Neutral,
        );
        ui.add_space(SPACE_3);
        if AgentApp::primary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Monitor, t(Key::StatusShowCode)),
            ControlWidth::Fill,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::StartPairing);
        }
        ui.add_space(SPACE_2);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Add, t(Key::StatusConnectOther)),
            ControlWidth::Fill,
            true,
        )
        .clicked()
        {
            let _ = actions.send(Action::Discover);
        }
    });
    if crate::model::service_online(model) && has_saved_networks(model) {
        ui.add_space(SPACE_3);
        if AgentApp::secondary_button_width_enabled(
            ui,
            icons::with_text(Glyph::Networks, t(Key::StatusSwitchNetwork)),
            ControlWidth::Wide,
            true,
        )
        .clicked()
        {
            model.network_switcher_open = true;
        }
    }
    if crate::model::service_online(model) {
        ui.add_space(SPACE_3);
        take_focus_button(ui, model, actions);
    }
}

fn single_device_status_view(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let network = active_network_info(model);
    let network_name = network
        .as_ref()
        .map_or_else(|| t(Key::CommonNone).to_owned(), |(_, name)| name.clone());
    status_header(
        ui,
        model,
        t(focus_title(model)),
        &status_sentence(model),
        actions,
    );
    game_mode_capsule(ui, model, actions);
    ui.add_space(SPACE_3);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        AgentApp::status_row(
            ui,
            t(Key::StatusDevice),
            &local_device_label(&model.server.status),
            StatusTone::Neutral,
        );
        ui.add_space(SPACE_1);
        let presence = model.server.status.presence.as_str();
        AgentApp::status_row(
            ui,
            t(Key::StatusParticipation),
            participation_label(presence),
            match presence {
                "active" => StatusTone::Success,
                "away" => StatusTone::Warning,
                _ => StatusTone::Neutral,
            },
        );
        AgentApp::status_row(
            ui,
            t(Key::StatusNetwork),
            &network_name,
            if network.is_some() {
                StatusTone::Success
            } else {
                StatusTone::Neutral
            },
        );
        if let Some(port) = mesh_port_label(&model.server.status) {
            AgentApp::status_row(
                ui,
                t(Key::DiagnosticsListenPort),
                &port,
                if model.server.status.port_fallback_from.is_some() {
                    StatusTone::Warning
                } else {
                    StatusTone::Neutral
                },
            );
        }
        AgentApp::status_row(
            ui,
            t(Key::StatusCapture),
            capture_label(&model.server.status.capture),
            if model.server.status.capture == "on" {
                StatusTone::Success
            } else {
                StatusTone::Neutral
            },
        );
        if model.server.status.capture == "on" {
            AgentApp::status_row(
                ui,
                t(Key::StatusCaptureEffective),
                effective_label(model.server.status.capture_effective),
                if model.server.status.capture_effective {
                    StatusTone::Success
                } else {
                    StatusTone::Warning
                },
            );
        }
        if model.server.status.edge_suppressed {
            AgentApp::status_row(
                ui,
                t(Key::SettingsEdgeSuppressed),
                t(Key::SettingsEdgeSuppressState),
                StatusTone::Warning,
            );
        }
        ui.add_space(SPACE_3);
        if AgentApp::prominent_button(ui, icons::with_text(Glyph::Add, t(Key::CommonAddDevice)))
            .clicked()
        {
            let _ = actions.send(Action::Pair);
        }
    });
    ui.add_space(SPACE_3);
    status_controls(ui, model, actions, network.is_some(), false, false);
    emergency_footer(ui, model);
}

fn multi_device_status_view(
    ui: &mut egui::Ui,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let network = active_network_info(model);
    let network_name = network
        .as_ref()
        .map_or_else(|| t(Key::CommonNone).to_owned(), |(_, name)| name.clone());
    status_header(
        ui,
        model,
        t(focus_title(model)),
        &status_sentence(model),
        actions,
    );
    game_mode_capsule(ui, model, actions);
    ui.add_space(SPACE_3);
    AgentApp::focus_map(ui, model);
    ui.add_space(SPACE_3);
    let count = paired_device_count(&model.server.status).to_string();
    let (online, total) = device_online_counts(&model.server.status);
    AgentApp::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        AgentApp::status_row(
            ui,
            t(Key::StatusDevice),
            &local_device_label(&model.server.status),
            StatusTone::Neutral,
        );
        ui.add_space(SPACE_1);
        let presence = model.server.status.presence.as_str();
        AgentApp::status_row(
            ui,
            t(Key::StatusParticipation),
            participation_label(presence),
            match presence {
                "active" => StatusTone::Success,
                "away" => StatusTone::Warning,
                _ => StatusTone::Neutral,
            },
        );
        AgentApp::status_row(
            ui,
            t(Key::StatusNetwork),
            &network_name,
            if network.is_some() {
                StatusTone::Success
            } else {
                StatusTone::Neutral
            },
        );
        if let Some(port) = mesh_port_label(&model.server.status) {
            AgentApp::status_row(
                ui,
                t(Key::DiagnosticsListenPort),
                &port,
                if model.server.status.port_fallback_from.is_some() {
                    StatusTone::Warning
                } else {
                    StatusTone::Neutral
                },
            );
        }
        AgentApp::status_row(
            ui,
            t(Key::StatusCapture),
            capture_label(&model.server.status.capture),
            if model.server.status.capture == "on" {
                StatusTone::Success
            } else {
                StatusTone::Neutral
            },
        );
        if model.server.status.capture == "on" {
            AgentApp::status_row(
                ui,
                t(Key::StatusCaptureEffective),
                effective_label(model.server.status.capture_effective),
                if model.server.status.capture_effective {
                    StatusTone::Success
                } else {
                    StatusTone::Warning
                },
            );
        }
        AgentApp::status_row(
            ui,
            t(Key::StatusMachines),
            &i18n::format(Key::CommonPaired, &[("count", count.as_str())]),
            StatusTone::Neutral,
        );
        AgentApp::status_row(
            ui,
            t(Key::StatusOnlineDevices),
            &i18n::format(
                Key::StatusOnlineCount,
                &[
                    ("online", &online.to_string()),
                    ("total", &total.to_string()),
                ],
            ),
            if total > 0 && online == total {
                StatusTone::Success
            } else if total > 0 {
                StatusTone::Warning
            } else {
                StatusTone::Neutral
            },
        );
    });
    ui.add_space(SPACE_3);
    status_controls(ui, model, actions, network.is_some(), true, true);
    emergency_footer(ui, model);
}

impl AgentApp {
    pub(crate) fn focus_map(ui: &mut egui::Ui, model: &Model) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 150.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, RECT_RADIUS, canvas());
        painter.rect_stroke(
            rect,
            RECT_RADIUS,
            egui::Stroke::new(1.0_f32, border()),
            egui::StrokeKind::Inside,
        );
        let focus_peer = model.server.status.peer.as_deref();
        let remote_focus = focus_peer.is_some();
        let peer = focus_peer.or_else(|| {
            model
                .server
                .status
                .peers
                .first()
                .map(|peer| peer.peer_id.as_str())
        });
        let inset = if width < 300.0 { 8.0 } else { 24.0 };
        let gap = 24.0;
        let node_w = ((width - inset * 2.0 - gap) / 2.0).clamp(64.0, 176.0);
        let node_h = 58.0;
        let y = rect.center().y - 2.0;
        let local = egui::Rect::from_min_size(
            egui::pos2(rect.left() + inset, y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let remote = egui::Rect::from_min_size(
            egui::pos2(rect.right() - inset - node_w, y - node_h / 2.0),
            egui::vec2(node_w, node_h),
        );
        let start = local.right_center();
        let end = remote.left_center();
        let time = ui.ctx().input(|i| i.time) as f32;
        if remote_focus {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(33));
            painter.line_segment([start, end], egui::Stroke::new(1.5_f32, ink()));
            let t = (time * 0.55).fract();
            let p = start + (end - start) * t;
            painter.circle_filled(p, 4.0, accent());
            let pulse = 2.5 + (time * 3.0).sin().abs() * 2.0;
            painter.circle_stroke(p, pulse, egui::Stroke::new(1.0_f32, accent()));
        } else {
            painter.add(egui::Shape::dashed_line(
                &[start, end],
                egui::Stroke::new(1.0_f32, divider()),
                5.0,
                5.0,
            ));
        }

        let local_label = local_device_label(&model.server.status);
        Self::map_node(
            &painter,
            local,
            !remote_focus,
            t(Key::StatusLocalNode),
            &local_label,
        );
        let names = DeviceDirectory::from_status(&model.server.status);
        let remote_label = peer
            .map(|id| names.label(id))
            .unwrap_or_else(|| t(Key::StatusNotPaired).to_owned());
        Self::map_node(
            &painter,
            remote,
            remote_focus,
            t(if remote_focus {
                Key::StatusPeerFocus
            } else {
                Key::StatusPeerStandby
            }),
            &remote_label,
        );

        let caption = if model.server.status.capture != "on" {
            Key::StatusInputNotForwarded
        } else if remote_focus {
            Key::StatusInputRouted
        } else {
            Key::StatusInputLocal
        };
        let caption_color = muted_tone();
        let caption_font = egui::FontId::new(LABEL_SIZE, semibold_family());
        let caption_max = (width - inset * 2.0).max(0.0);
        let caption_galley = ellipsize_galley(
            &painter,
            t(caption),
            caption_font,
            caption_color,
            caption_max,
        );
        let caption_painter = painter.with_clip_rect(rect.shrink(4.0));
        caption_painter.galley(
            egui::pos2(rect.left() + inset, rect.top() + 14.0),
            caption_galley,
            caption_color,
        );
    }

    pub(crate) fn map_node(
        painter: &egui::Painter,
        rect: egui::Rect,
        active: bool,
        eyebrow: &str,
        value: &str,
    ) {
        let fill = if active { card_bg() } else { canvas() };
        let text = ink();
        painter.rect_filled(rect, RECT_RADIUS, fill);
        painter.rect_stroke(
            rect,
            RECT_RADIUS,
            egui::Stroke::new(
                if active { 1.5_f32 } else { 1.0_f32 },
                if active { accent() } else { border() },
            ),
            egui::StrokeKind::Inside,
        );
        if active {
            painter.rect_filled(
                egui::Rect::from_min_max(
                    rect.left_top(),
                    egui::pos2(rect.left() + 2.0, rect.bottom()),
                ),
                1.0,
                accent(),
            );
        }
        let inner = rect.shrink(6.0);
        let node_painter = painter.with_clip_rect(inner);
        let eyebrow_color = if active { ink() } else { muted_tone() };
        let eyebrow_galley = ellipsize_galley(
            &node_painter,
            eyebrow,
            egui::FontId::new(LABEL_SIZE, semibold_family()),
            eyebrow_color,
            inner.width(),
        );
        let eyebrow_pos = egui::pos2(inner.left(), inner.top() + 1.0);
        let eyebrow_height = eyebrow_galley.size().y;
        node_painter.galley(eyebrow_pos, eyebrow_galley, eyebrow_color);
        let value_galley = ellipsize_galley(
            &node_painter,
            value,
            egui::FontId::new(DEVICE_NAME_SIZE, semibold_family()),
            text,
            inner.width(),
        );
        let value_y = (eyebrow_pos.y + eyebrow_height + 3.0)
            .min(inner.bottom() - value_galley.size().y)
            .max(inner.top());
        node_painter.galley(egui::pos2(inner.left(), value_y), value_galley, text);
    }

    pub(crate) fn status_view(
        ui: &mut egui::Ui,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) {
        let home_state = status_home_state(model);
        if model.public_network {
            AgentApp::public_network_warning(ui, model, actions);
            ui.add_space(SPACE_3);
        }
        if home_state != StatusHomeState::Offline {
            if model
                .server
                .status
                .layout_warning
                .as_deref()
                .is_some_and(|warning| !warning.trim().is_empty())
            {
                layout_warning_banner(ui);
                ui.add_space(SPACE_3);
            }
            capture_state_banners(ui, model);
            firewall_guidance_banner(ui, model);
            if model
                .server
                .status
                .input_conflict_warning
                .as_deref()
                .is_some_and(|warning| !warning.trim().is_empty())
            {
                status_notice_banner(ui, t(Key::StatusInputConflictWarning), true);
                ui.add_space(SPACE_3);
            }
            connection_issue_banners(ui, model);
        }
        match home_state {
            StatusHomeState::Offline => offline_status_view(ui, model, actions),
            StatusHomeState::Welcome => welcome_status_view(ui, model, actions),
            StatusHomeState::SingleDevice => single_device_status_view(ui, model, actions),
            StatusHomeState::MultiDevice => multi_device_status_view(ui, model, actions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_lang};
    use crate::model::ServerState;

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

    fn status_text(output: &egui::FullOutput) -> String {
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut texts);
        }
        texts
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn status_frame(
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
                        AgentApp::status_view(ui, model, actions);
                    });
                });
            },
        )
    }

    fn click_status_control(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        pos: egui::Pos2,
    ) {
        let modifiers = egui::Modifiers::default();
        let _ = status_frame(
            ctx,
            screen,
            model,
            actions,
            vec![egui::Event::PointerMoved(pos)],
        );
        let _ = status_frame(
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
        let _ = status_frame(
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
        );
    }

    #[test]
    fn pending_reconnect_disables_status_reconnect_and_keeps_switch_network_usable() {
        let mut model = online_multi_model();
        model.pending_action = Some(crate::model::PendingAction::Reconnect);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let working = [
            i18n::text(Lang::En, Key::CommonWorking),
            i18n::text(Lang::Zh, Key::CommonWorking),
        ];
        let reconnect = [
            i18n::text(Lang::En, Key::CommonReconnect),
            i18n::text(Lang::Zh, Key::CommonReconnect),
        ];
        let switch_network = [
            i18n::text(Lang::En, Key::StatusSwitchNetwork),
            i18n::text(Lang::Zh, Key::StatusSwitchNetwork),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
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
            .expect("status Reconnect control missing");
        click_status_control(&ctx, screen, &mut model, &actions, reconnect_pos);
        let mut seen = Vec::new();
        while let Ok(action) = received.try_recv() {
            seen.push(action);
        }
        assert!(
            !seen
                .iter()
                .any(|action| matches!(action, Action::Reconnect)),
            "pending Reconnect button dispatched a duplicate"
        );
        let switch_pos = centers
            .iter()
            .filter(|(text, _)| switch_network.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("status Switch network control missing");
        click_status_control(&ctx, screen, &mut model, &actions, switch_pos);
        assert!(
            model.network_switcher_open,
            "unrelated Switch network action was disabled by pending Reconnect"
        );
    }

    #[test]
    fn take_focus_control_is_available_when_blocked_and_offline_network() {
        let mut model = online_multi_model();
        model.server.status.session = "blocked".to_owned();
        model.server.status.active_network = None;
        model.server.status.outbound = None;
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let labels = [
            i18n::text(Lang::En, Key::StatusTakeFocus),
            i18n::text(Lang::Zh, Key::StatusTakeFocus),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
        }
        let pos = centers
            .iter()
            .filter(|(text, _)| labels.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("status TakeFocus control missing");
        click_status_control(&ctx, screen, &mut model, &actions, pos);
        let mut seen = Vec::new();
        while let Ok(action) = received.try_recv() {
            seen.push(action);
        }
        assert!(
            seen.iter()
                .any(|action| matches!(action, Action::TakeFocus)),
            "TakeFocus control did not dispatch Action::TakeFocus: {seen:?}"
        );
    }

    #[test]
    fn welcome_with_saved_networks_opens_network_switcher() {
        let mut model = online_multi_model();
        model.server.status.active_network = None;
        model.server.status.peers.clear();
        model.server.status.networks = vec![limina_ipc::NetworkView {
            id: "net-2".to_owned(),
            name: "Office".to_owned(),
            active: false,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: None,
        }];
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let switch_network = [
            i18n::text(Lang::En, Key::StatusSwitchNetwork),
            i18n::text(Lang::Zh, Key::StatusSwitchNetwork),
        ];
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
        }
        let switch_pos = centers
            .iter()
            .filter(|(text, _)| switch_network.contains(&text.as_str()))
            .map(|(_, center)| *center)
            .next()
            .expect("welcome Switch network control missing");
        click_status_control(&ctx, screen, &mut model, &actions, switch_pos);
        assert!(
            model.network_switcher_open,
            "Switch network did not open the network chooser"
        );
    }

    #[test]
    fn blocked_session_is_labeled_like_the_daemon_state() {
        set_lang(Lang::En);
        assert_eq!(session_label("blocked"), "Sharing paused");
        set_lang(Lang::Zh);
        assert_eq!(session_label("blocked"), "已暂停共享");
        set_lang(Lang::En);
    }

    fn online_multi_model() -> Model {
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        Model {
            server: ServerState {
                status: limina_ipc::Status {
                    local_peer_id: local,
                    local_name: Some("Studio".to_owned()),
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    presence: "active".to_owned(),
                    capture: "on".to_owned(),
                    capture_effective: true,
                    peers: vec![limina_ipc::PeerView {
                        peer_id: remote,
                        name: "Laptop".to_owned(),
                        address: None,
                        pinned_address: None,
                        connected: true,
                        app_version: None,
                        rtt_ms: None,
                        rttvar_ms: None,
                    }],
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn blocked_session_overrides_the_hero_and_surfaces_the_reason() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        model.server.status.session = "blocked".to_owned();
        model.server.status.capture_block_reason =
            Some("foreground window has higher integrity".to_owned());
        assert_eq!(focus_title(&model), Key::StatusTitleBlocked);
        assert_eq!(focus_detail(&model), Key::StatusBlockedDetail);
        let reason = capture_block_message("foreground window has higher integrity");
        assert!(reason.contains("administrator window"));
        assert!(reason.contains("resume"));
        assert!(!reason.contains("integrity"));
    }

    #[test]
    fn capture_block_reasons_map_to_plain_localized_messages() {
        let cases = [
            (
                "foreground window has higher integrity",
                CaptureBlockCode::AdminWindow,
            ),
            ("secure desktop: Winlogon", CaptureBlockCode::SecureDesktop),
            (
                "foreground window is inaccessible or protected",
                CaptureBlockCode::ProtectedWindow,
            ),
            (
                "input desktop unavailable",
                CaptureBlockCode::QueryUnavailable,
            ),
            (
                "helper token integrity unavailable",
                CaptureBlockCode::HelperUnavailable,
            ),
            ("some future internal reason", CaptureBlockCode::Unknown),
        ];
        set_lang(Lang::En);
        for (raw, expected) in cases {
            assert_eq!(CaptureBlockCode::from_reason(raw), expected);
            assert!(!expected.as_code().is_empty());
            let text = expected.message();
            assert!(!text.trim().is_empty());
            assert!(!text.contains(raw));
            assert!(!text.contains("integrity"));
            assert!(!text.contains("desktop unavailable"));
        }
        let zh = i18n::text(Lang::Zh, Key::StatusBlockedAdmin);
        assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)));
        assert!(!zh.contains("integrity"));
        set_lang(Lang::En);
    }

    #[test]
    fn edge_suppressed_reject_label_refers_to_paused_switching() {
        set_lang(Lang::En);
        assert_eq!(
            reject_reason_label("EdgeSuppressed"),
            "edge switching is temporarily paused"
        );
        set_lang(Lang::Zh);
        assert_eq!(reject_reason_label("EdgeSuppressed"), "边缘切换已临时暂停");
        set_lang(Lang::En);
    }

    #[test]
    fn status_rows_resolve_device_names() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let status = limina_ipc::Status {
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: "Laptop".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Default::default()
        };
        let names = DeviceDirectory::from_status(&status);
        let reject = limina_ipc::RejectView {
            peer: remote.clone(),
            epoch: 1,
            reason: "LeaseBusy".to_owned(),
        };
        let text = reject_label(&reject, &names);
        assert!(text.contains("Laptop"));
        assert!(!text.contains("02020202"));
        let lease = limina_ipc::LeaseView {
            target: local.clone(),
            source: remote.clone(),
            epoch: 1,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: "active".to_owned(),
        };
        let status = limina_ipc::Status {
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: "Laptop".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Default::default()
        };
        let names = DeviceDirectory::from_status(&status);
        let reject = limina_ipc::RejectView {
            peer: remote.clone(),
            epoch: 1,
            reason: "LeaseBusy".to_owned(),
        };
        let text = reject_label(&reject, &names);
        assert!(text.contains("Laptop"));
        assert!(!text.contains("02020202"));
        let inbounds = vec![
            limina_ipc::LeaseView {
                source: local.clone(),
                target: remote.clone(),
                epoch: 1,
                remaining_ms: 4_000,
                policy: "local_priority".to_owned(),
                state: "active".to_owned(),
            },
            lease,
        ];
        let text = inbounds_label(&inbounds, &names);
        assert!(text.contains("Studio"));
        assert!(text.contains("Laptop"));
        assert!(!text.contains("01010101"));
        assert!(!text.contains("02020202"));
    }

    #[test]
    fn layout_warning_renders_localized_line() {
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let mut model = Model::default();
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.layout_warning =
            Some("reported display geometry does not match the current topology".to_owned());
        for lang in [Lang::En, Lang::Zh] {
            set_lang(lang);
            let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
            let mut texts = Vec::new();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut texts);
            }
            let expected = i18n::text(lang, Key::StatusLayoutWarning);
            assert!(
                texts.iter().any(|(text, _)| text == expected),
                "layout warning should render localized copy for {lang:?}: {texts:?}"
            );
        }
        set_lang(Lang::En);
    }

    #[test]
    fn offline_windows_service_copy_is_service_specific() {
        let service_detail = offline_detail_key_for(true, true);
        let portable_detail = offline_detail_key_for(true, false);
        let service_label = offline_primary_label_for(true, true);
        assert_ne!(
            service_detail, portable_detail,
            "installed service and portable offline states need distinct copy"
        );
        let en_detail = i18n::text(Lang::En, service_detail);
        let zh_detail = i18n::text(Lang::Zh, service_detail);
        assert!(
            en_detail.contains("service") && !en_detail.to_ascii_lowercase().contains("portable"),
            "service offline detail must not suggest portable: {en_detail}"
        );
        assert!(
            zh_detail.contains("服务") && !zh_detail.contains("便携"),
            "service offline detail must not suggest portable: {zh_detail}"
        );
        assert_eq!(i18n::text(Lang::En, service_label), "Start Limina service");
        assert_eq!(i18n::text(Lang::Zh, service_label), "启动 Limina 服务");
        assert!(
            i18n::text(Lang::En, portable_detail)
                .to_ascii_lowercase()
                .contains("portable")
        );
        assert_eq!(
            offline_primary_label_for(true, false),
            Key::StatusStartPortable
        );
        assert_eq!(
            offline_detail_key_for(false, false),
            Key::StatusDaemonOfflineDetail
        );
        assert_eq!(
            offline_primary_label_for(false, false),
            Key::StatusInitialize
        );
    }

    #[test]
    fn focus_title_tracks_home_states_and_multi_focus() {
        let offline = Model::default();
        assert_eq!(focus_title(&offline), Key::StatusDaemonOfflineTitle);
        assert_eq!(focus_detail(&offline), offline_detail_key(&offline));

        let mut welcome = Model::default();
        welcome.server.status.local_peer_id = "01".repeat(16);
        assert_eq!(focus_title(&welcome), Key::StatusWelcomeTitle);
        assert_eq!(focus_detail(&welcome), Key::StatusWelcomeDetail);

        let mut single = welcome.clone();
        single.server.status.active_network = Some("net-1".to_owned());
        assert_eq!(focus_title(&single), Key::StatusSingleDeviceTitle);
        assert_eq!(focus_detail(&single), Key::StatusSingleDeviceDetail);

        let mut model = online_multi_model();
        assert_eq!(focus_title(&model), Key::StatusTitleThisScreen);
        assert_eq!(focus_detail(&model), Key::StatusDetailThisScreen);
        model.server.status.capture = "off".to_owned();
        assert_eq!(focus_title(&model), Key::StatusTitleCaptureOff);
        assert_eq!(focus_detail(&model), Key::StatusDetailCaptureOff);
        model.server.status.capture = "on".to_owned();
        model.server.status.peer = Some("02".repeat(16));
        assert_eq!(focus_title(&model), Key::StatusTitleRemote);
        assert_eq!(focus_detail(&model), Key::StatusDetailRemote);
    }

    #[test]
    fn status_sentence_uses_real_device_and_network_names() {
        let mut multi = online_multi_model();
        multi.server.status.peer = Some("02".repeat(16));
        let sentence = status_sentence(&multi);
        assert!(sentence.contains("Laptop"));
        assert!(sentence.contains("Studio"));
        assert!(!sentence.contains(&"02".repeat(16)));
        assert!(!sentence.contains(&"01".repeat(16)));

        multi.server.status.peer = None;
        assert!(status_sentence(&multi).contains("Studio"));

        multi.server.status.session = "blocked".to_owned();
        assert!(status_sentence(&multi).contains("Studio"));

        let mut single = Model::default();
        single.server.status.local_peer_id = "01".repeat(16);
        single.server.status.active_network = Some("net-1".to_owned());
        single.server.status.networks = vec![limina_ipc::NetworkView {
            id: "net-1".to_owned(),
            name: "Home".to_owned(),
            active: true,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: None,
        }];
        assert!(status_sentence(&single).contains("Home"));
    }

    #[test]
    fn capture_block_reason_uses_the_actual_reason_on_single_and_multi_views() {
        set_lang(Lang::En);
        let mut multi = online_multi_model();
        multi.server.status.session = "blocked".to_owned();
        multi.server.status.capture_block_reason =
            Some("foreground window is inaccessible or protected".to_owned());
        let reason = capture_block_message("foreground window is inaccessible or protected");
        assert!(reason.contains("protected window"));
        assert!(!reason.contains("administrator window"));
        let sentence = status_sentence(&multi);
        assert!(sentence.contains("Studio"), "sentence: {sentence}");
        assert!(sentence.contains(reason), "sentence: {sentence}");

        let mut single = online_multi_model();
        single.server.status.peers.clear();
        single.server.status.topology = None;
        single.server.status.session = "blocked".to_owned();
        single.server.status.capture_block_reason = Some("secure desktop: Winlogon".to_owned());
        let secure = capture_block_message("secure desktop: Winlogon");
        assert!(secure.contains("lock screen") || secure.contains("secure"));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let output = status_frame(&ctx, screen, &mut single, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        assert!(
            centers.iter().any(|(text, _)| text == secure),
            "single-device status must surface the real block reason: {centers:?}"
        );
        assert!(
            !centers
                .iter()
                .any(|(text, _)| text == t(Key::StatusDetailNotSharing)),
            "blocked capture must not also show the generic not-sharing banner: {centers:?}"
        );
    }

    #[test]
    fn capture_on_while_local_input_is_rendered_as_this_screen() {
        set_lang(Lang::En);
        let mut multi = online_multi_model();
        multi.server.status.capture = "on".to_owned();
        multi.server.status.capture_effective = false;
        assert_eq!(focus_title(&multi), Key::StatusTitleThisScreen);
        assert_eq!(focus_detail(&multi), Key::StatusDetailThisScreen);
        let sentence = status_sentence(&multi);
        let local = local_device_label(&multi.server.status);
        assert_eq!(
            sentence,
            i18n::format(Key::StatusSentenceThisDevice, &[("device", &local)])
        );
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let output = status_frame(&ctx, screen, &mut multi, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        assert!(
            centers.iter().any(|(text, _)| text == &sentence),
            "local-focus sentence missing: {centers:?}"
        );
        assert!(
            !centers
                .iter()
                .any(|(text, _)| text == t(Key::StatusDetailNotSharing)),
            "normal local input must not show not-sharing warning: {centers:?}"
        );
    }

    #[test]
    fn offline_status_hides_stale_warning_and_block_banners() {
        set_lang(Lang::En);
        let mut model = Model::default();
        model.server.status.layout_warning = Some("stale layout warning".to_owned());
        model.server.status.capture = "on".to_owned();
        model.server.status.session = "blocked".to_owned();
        model.server.status.capture_block_reason = Some("admin_window".to_owned());
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        assert!(
            !centers
                .iter()
                .any(|(text, _)| text == t(Key::StatusLayoutWarning)),
            "offline status must not show stale layout warnings: {centers:?}"
        );
        assert!(
            !centers
                .iter()
                .any(|(text, _)| text == capture_block_message("admin_window")),
            "offline status must not show stale capture blockers: {centers:?}"
        );
        assert!(
            !centers
                .iter()
                .any(|(text, _)| text == t(Key::StatusDetailNotSharing)),
            "offline status must not show stale not-sharing copy: {centers:?}"
        );
    }

    #[test]
    fn online_device_count_tracks_connected_remote_devices() {
        let mut model = online_multi_model();
        model.server.status.peers.push(limina_ipc::PeerView {
            peer_id: "03".repeat(16),
            name: "Tablet".to_owned(),
            address: None,
            pinned_address: None,
            connected: false,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        });
        assert_eq!(device_online_counts(&model.server.status), (1, 2));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1000.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let expected = i18n::format(Key::StatusOnlineCount, &[("online", "1"), ("total", "2")]);
        assert!(
            centers.iter().any(|(text, _)| text == &expected),
            "online device count missing: {centers:?}"
        );
    }

    #[test]
    fn peer_and_sync_errors_are_visible_even_without_peer_id() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        model.server.status.last_peer_error = Some(limina_proto::LastPeerError {
            code: limina_proto::PeerErrorCode::VersionMismatch,
            peer_id: None,
            peer_version: Some("0.3.0".to_owned()),
            local_version: "0.4.0".to_owned(),
            timestamp_ms: now_ms,
        });
        model.server.status.network_sync_error = Some(limina_ipc::NetworkSyncError {
            code: "membership".to_owned(),
            peer_id: None,
            epoch: None,
            detail: "raw internal detail".to_owned(),
            timestamp_ms: now_ms,
        });
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            collect_text_centers(&clipped.shape, &mut centers);
        }
        let all_text = centers
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("Connection version mismatch"),
            "{all_text}"
        );
        assert!(all_text.contains("0.3.0"), "{all_text}");
        assert!(
            all_text.contains(sync_error_reason_label("membership")),
            "{all_text}"
        );
        assert!(
            !all_text.contains("raw internal detail"),
            "sync error must use localized copy: {all_text}"
        );
    }

    fn version_error(timestamp_ms: u64) -> limina_proto::LastPeerError {
        limina_proto::LastPeerError {
            code: limina_proto::PeerErrorCode::VersionMismatch,
            peer_id: None,
            peer_version: Some("0.3.0".to_owned()),
            local_version: "0.4.0".to_owned(),
            timestamp_ms,
        }
    }

    #[test]
    fn connection_issue_dismissal_never_expires_and_reopens_for_new_errors() {
        let mut model = online_multi_model();
        model.server.status.last_peer_error = Some(version_error(1_700_000_000_000));
        let fingerprint = connection_issue_fingerprint(&model.server.status).expect("fingerprint");
        let now_ms = 1_700_000_000_000;
        let dismissed = DismissedConnectionIssue {
            fingerprint: fingerprint.clone(),
        };
        assert!(!connection_issue_visible(
            Some(&dismissed),
            &model.server.status,
            &fingerprint,
            now_ms + 1_000
        ));
        assert!(!connection_issue_visible(
            Some(&dismissed),
            &model.server.status,
            &fingerprint,
            now_ms + CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64
        ));
        assert!(!connection_issue_visible(
            Some(&dismissed),
            &model.server.status,
            &fingerprint,
            now_ms + 2 * 60 * 60 * 1_000
        ));

        model
            .server
            .status
            .last_peer_error
            .as_mut()
            .unwrap()
            .timestamp_ms += 1;
        let newer = connection_issue_fingerprint(&model.server.status).expect("newer fingerprint");
        assert!(connection_issue_visible(
            Some(&dismissed),
            &model.server.status,
            &newer,
            now_ms + 1_000
        ));

        model.server.status.last_peer_error.as_mut().unwrap().code =
            limina_proto::PeerErrorCode::Protocol;
        let different_code =
            connection_issue_fingerprint(&model.server.status).expect("changed code fingerprint");
        assert!(connection_issue_visible(
            Some(&dismissed),
            &model.server.status,
            &different_code,
            now_ms + 1_000
        ));
        model
            .server
            .status
            .last_peer_error
            .as_mut()
            .unwrap()
            .timestamp_ms = now_ms;
        assert!(connection_issue_visible(
            None,
            &model.server.status,
            &fingerprint,
            now_ms
        ));
    }

    #[test]
    fn connection_issue_repaint_interval_is_fast_then_slow() {
        let mut status = limina_ipc::Status::default();
        let base = 1_700_000_000_000;
        status.last_peer_error = Some(version_error(base));
        assert_eq!(
            connection_issue_repaint_interval(&status, base + 1_000),
            Duration::from_secs(2)
        );
        assert_eq!(
            connection_issue_repaint_interval(&status, base + 59_999),
            Duration::from_secs(2)
        );
        assert_eq!(
            connection_issue_repaint_interval(&status, base + 60_000),
            Duration::from_secs(30)
        );
        status.network_sync_error = Some(limina_ipc::NetworkSyncError {
            code: "membership".to_owned(),
            peer_id: None,
            epoch: None,
            detail: String::new(),
            timestamp_ms: base + 90_000,
        });
        assert_eq!(
            connection_issue_repaint_interval(&status, base + 100_000),
            Duration::from_secs(2),
            "the newest error controls the refresh cadence"
        );
        assert_eq!(
            connection_issue_repaint_interval(&limina_ipc::Status::default(), base + 100_000),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn connection_issue_repaint_interval_caps_at_expiry() {
        let mut status = limina_ipc::Status::default();
        let base = 1_700_000_000_000;
        let ttl_ms = CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64;
        status.last_peer_error = Some(version_error(base));
        assert_eq!(
            connection_issue_repaint_interval(&status, base + ttl_ms - 5_000),
            Duration::from_secs(5)
        );
        assert_eq!(
            connection_issue_repaint_interval(&status, base + ttl_ms - 1),
            Duration::from_millis(1)
        );
        assert_eq!(
            connection_issue_repaint_interval(&status, base + ttl_ms),
            Duration::ZERO
        );
    }

    #[test]
    fn mixed_expired_and_fresh_errors_only_render_the_fresh_line() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        let now_ms = now_unix_ms();
        model.server.status.last_peer_error = Some(version_error(
            now_ms.saturating_sub(CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64),
        ));
        model.server.status.network_sync_error = Some(limina_ipc::NetworkSyncError {
            code: "membership".to_owned(),
            peer_id: None,
            epoch: None,
            detail: String::new(),
            timestamp_ms: now_ms,
        });
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let text = status_text(&output);
        assert!(!text.contains("Connection version mismatch"), "{text}");
        assert!(
            text.contains(sync_error_reason_label("membership")),
            "the fresh sync error must remain visible: {text}"
        );
    }

    #[test]
    fn stale_connection_issue_auto_hides_without_clearing_status() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        let now_ms = now_unix_ms();
        model.server.status.last_peer_error = Some(version_error(
            now_ms.saturating_sub(CONNECTION_ISSUE_DISPLAY_TTL.as_millis() as u64),
        ));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(!status_text(&output).contains("Connection version mismatch"));
        assert!(
            model.server.status.last_peer_error.is_some(),
            "the diagnostic snapshot must survive auto-hide"
        );

        model.server.status.network_sync_error = Some(limina_ipc::NetworkSyncError {
            code: "membership".to_owned(),
            peer_id: None,
            epoch: None,
            detail: String::new(),
            timestamp_ms: now_ms,
        });
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(
            status_text(&output).contains(sync_error_reason_label("membership")),
            "the newest error keeps the banner visible"
        );
    }

    #[test]
    fn dismissed_connection_issue_stays_hidden_after_status_clears() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        model.server.status.last_peer_error = Some(version_error(now_unix_ms()));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        fn find_close_glyph(shape: &egui::Shape) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text().contains(Glyph::Close.ch()) => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find_close_glyph),
                _ => None,
            }
        }
        let dismiss = output
            .shapes
            .iter()
            .find_map(|clipped| find_close_glyph(&clipped.shape))
            .expect("dismiss control");
        click_status_control(&ctx, screen, &mut model, &actions, dismiss);
        let dismissed = model
            .dismissed_connection_issue
            .clone()
            .expect("dismissal recorded");
        let error = model.server.status.last_peer_error.clone();

        model.server.status.last_peer_error = None;
        let _ = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert_eq!(
            model.dismissed_connection_issue.as_ref(),
            Some(&dismissed),
            "a transiently clear status must not drop the dismissal"
        );

        model.server.status.last_peer_error = error;
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(!status_text(&output).contains("Connection version mismatch"));
        assert_eq!(model.dismissed_connection_issue.as_ref(), Some(&dismissed));
    }

    #[test]
    fn connection_issue_banner_dismisses_until_a_new_error_arrives() {
        set_lang(Lang::En);
        let mut model = online_multi_model();
        model.server.status.last_peer_error = Some(version_error(now_unix_ms()));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1200.0));
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(status_text(&output).contains("Connection version mismatch"));
        fn find_close_glyph(shape: &egui::Shape) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text().contains(Glyph::Close.ch()) => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find_close_glyph),
                _ => None,
            }
        }
        let dismiss = output
            .shapes
            .iter()
            .find_map(|clipped| find_close_glyph(&clipped.shape))
            .expect("dismiss control");
        click_status_control(&ctx, screen, &mut model, &actions, dismiss);
        assert!(
            model.dismissed_connection_issue.is_some(),
            "clicking the close control must record a dismissed fingerprint"
        );
        assert!(
            model.server.status.last_peer_error.is_some(),
            "dismissing the banner must retain the diagnostic snapshot"
        );
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(
            !status_text(&output).contains("Connection version mismatch"),
            "the dismissed error must stay hidden"
        );

        model
            .server
            .status
            .last_peer_error
            .as_mut()
            .unwrap()
            .timestamp_ms += 1_000;
        let output = status_frame(&ctx, screen, &mut model, &actions, Vec::new());
        assert!(
            status_text(&output).contains("Connection version mismatch"),
            "a genuinely new error must reopen the banner"
        );
        assert!(model.dismissed_connection_issue.is_none());
    }

    #[test]
    fn missing_peer_version_explains_incomplete_tls_handshake() {
        set_lang(Lang::Zh);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let label = peer_error_label(&limina_proto::LastPeerError {
            code: limina_proto::PeerErrorCode::CertificateMismatch,
            peer_id: None,
            peer_version: None,
            local_version: "0.4.0".to_owned(),
            timestamp_ms: now_ms,
        });
        assert!(label.contains("TLS 证书不匹配"), "{label}");
        assert!(label.contains("未知（TLS 握手未完成）"), "{label}");
        assert!(!label.contains('?'), "{label}");
    }

    #[test]
    fn narrow_status_header_and_focus_map_stay_within_bounds() {
        set_lang(Lang::En);
        assert!(!status_header_inline_fits(220.0, 180.0, 96.0));
        assert!(status_header_inline_fits(520.0, 180.0, 96.0));
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut title_width = 0.0_f32;
        let mut button_width = 0.0_f32;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                title_width = ui
                    .painter()
                    .layout_no_wrap(
                        t(Key::StatusTitleThisScreen).to_owned(),
                        TypeRole::PageTitle.font_id(),
                        ink(),
                    )
                    .size()
                    .x;
                button_width = diagnostics_button_width(ui);
            });
        });
        assert!(
            !status_header_inline_fits(420.0, title_width, button_width),
            "narrow content width must stack the measured diagnostics button: title={title_width}, button={button_width}"
        );
        assert!(
            status_header_inline_fits(508.0, title_width, button_width),
            "540px content width should keep the measured diagnostics button inline: title={title_width}, button={button_width}"
        );
        let mut model = online_multi_model();
        model.server.status.local_name =
            Some("Studio workstation with an extremely long descriptive name".to_owned());
        model.server.status.peers[0].name =
            "Laptop with another very long descriptive device name".to_owned();
        model.server.status.peer = Some("02".repeat(16));
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(240.0, 600.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(220.0);
                    AgentApp::status_view(ui, &mut model, &actions);
                });
            },
        );
        crate::ui::assert_text_fits_horizontally(&output, "narrow status header and focus map");
    }

    #[test]
    fn all_home_states_render_in_a_narrow_window() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut welcome = Model::default();
        welcome.server.status.local_peer_id = "01".repeat(16);
        let mut single = welcome.clone();
        single.server.status.active_network = Some("net-1".to_owned());
        let mut models = Vec::new();
        models.push(Model::default());
        models.push(welcome);
        models.push(single);
        models.push(online_multi_model());
        for mut model in models {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 560.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        AgentApp::status_view(ui, &mut model, &actions);
                    });
                });
            });
            crate::ui::assert_text_fits_horizontally(&output, "narrow home status");
        }
    }

    #[test]
    fn mesh_port_label_reports_listen_port_and_fallback() {
        let mut status = limina_ipc::Status {
            listen_port: 29384,
            port_fallback_from: Some(29381),
            ..Default::default()
        };
        let fallback = mesh_port_label(&status).expect("fallback port label");
        assert!(fallback.contains("29384"));
        assert!(fallback.contains("29381"));
        status.port_fallback_from = None;
        assert_eq!(mesh_port_label(&status).as_deref(), Some("29384"));
        status.listen_port = 0;
        assert!(mesh_port_label(&status).is_none());
    }

    #[test]
    fn game_mode_capsule_is_visible_and_toggle_action_is_wired() {
        set_lang(Lang::En);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _sent) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model::default();
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.capture = "on".to_owned();
        model.server.status.game_mode_active = true;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(620.0, 760.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    single_device_status_view(ui, &mut model, &actions);
                });
            },
        );
        let text = status_text(&output);
        let active = i18n::format(
            Key::StatusGameModeActive,
            &[("shortcut", "LCtrl + LAlt + LShift + F12")],
        );
        assert!(text.contains(&active), "{text}");
        assert!(text.contains(t(Key::StatusGameModeDisable)), "{text}");
    }
}
