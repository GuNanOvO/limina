use std::time::{Duration, Instant};

use limina_ipc::Status;

use crate::i18n::Key;
use crate::model::Action;
use crate::ui::AgentApp;
use crate::ui::icons::{self, Glyph};
use crate::ui::theme::{
    self, CORNER_RADIUS, HAIRLINE, RECT_RADIUS, SPACE_1, SPACE_2, SPACE_3, SPACE_4, TypeRole,
    type_text,
};

pub(crate) const CARD_WIDTH_U32: u32 = 380;
pub(crate) const CARD_WIDTH: f32 = CARD_WIDTH_U32 as f32;

const FOCUS_DWELL: Duration = Duration::from_millis(250);
const READY_HOLD: Duration = Duration::from_millis(2500);
const PASSIVE_PROMPT_DELAY: Duration = Duration::from_secs(5);
const OPTIMISTIC_RECEIVE_TIMEOUT: Duration = Duration::from_secs(15);
const CARD_BODY_LINE: f32 = 21.0;
const CARD_CAPTION_LINE: f32 = 18.0;
const CARD_TITLE_LINE: f32 = 22.0;
const CARD_ICON_SIZE: f32 = 32.0;
const CARD_META_GAP: f32 = 2.0;
const CARD_BUTTON_HEIGHT: f32 = 26.0;
const CARD_PROGRESS_HEIGHT: f32 = 6.0;
const CARD_VERTICAL_SLACK: f32 = 4.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CardContent {
    Offer {
        offer_id: [u8; 16],
        peer_name: String,
        entries: u32,
        total_bytes: u64,
        names: Vec<String>,
    },
    Receiving {
        offer_id: [u8; 16],
        transfer_id: Option<[u8; 16]>,
        percent: u8,
        cancellable: bool,
        bytes_per_second: Option<u64>,
        names: Vec<String>,
    },
    Ready {
        names: Vec<String>,
    },
    Failed {
        offer_id: [u8; 16],
        message: String,
        names: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CardEvent {
    Accept,
    Decline,
    Cancel,
    Close,
}

#[derive(Clone, Debug)]
struct OptimisticReceive {
    offer_id: [u8; 16],
    started_at: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardCardTracker {
    prev: Option<Status>,
    arrival_deadline: Option<Instant>,
    arrival_ready: bool,
    prompted_offer: Option<[u8; 16]>,
    dismissed_offer: Option<[u8; 16]>,
    dismissed_failure: Option<[u8; 16]>,
    ready_until: Option<Instant>,
    ready_dismissed: bool,
    ready_names: Vec<String>,
    completed_seen: Option<[u8; 16]>,
    pending_first_seen: Option<([u8; 16], Instant)>,
    optimistic: Option<OptimisticReceive>,
}

fn local_holds_focus(status: &Status) -> bool {
    status
        .outbound
        .as_ref()
        .is_none_or(|lease| lease.state != "active")
}

fn active_inbounds(status: &Status) -> Vec<(&str, u64)> {
    status
        .inbounds
        .iter()
        .filter(|lease| lease.state == "active")
        .map(|lease| (lease.source.as_str(), lease.epoch))
        .collect()
}

fn cursor_arrived_local(prev: &Status, curr: &Status) -> bool {
    if !local_holds_focus(curr) {
        return false;
    }
    if prev
        .outbound
        .as_ref()
        .is_some_and(|lease| lease.state == "active")
        && curr.outbound.is_none()
    {
        return true;
    }
    let previous = active_inbounds(prev);
    active_inbounds(curr)
        .into_iter()
        .any(|entry| !previous.contains(&entry))
        || (!local_holds_focus(prev) && local_holds_focus(curr))
}

impl ClipboardCardTracker {
    pub(crate) fn update(&mut self, curr: &Status, now: Instant) -> Option<CardContent> {
        let prev = self.prev.as_ref();
        let inbound_now = !active_inbounds(curr).is_empty();
        let inbound_before = prev.is_some_and(|prev| !active_inbounds(prev).is_empty());
        if prev.is_none() && inbound_now {
            self.arrival_deadline = Some(now + FOCUS_DWELL);
            self.arrival_ready = false;
        } else if let Some(prev) = prev
            && cursor_arrived_local(prev, curr)
        {
            self.arrival_deadline = Some(now + FOCUS_DWELL);
            self.arrival_ready = false;
        } else if inbound_before && !inbound_now {
            self.arrival_deadline = None;
            self.arrival_ready = false;
        }
        if !local_holds_focus(curr) {
            self.arrival_deadline = None;
            self.arrival_ready = false;
        }
        if self
            .arrival_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.arrival_deadline = None;
            self.arrival_ready = true;
        }
        self.prev = Some(curr.clone());

        let pending = curr.clipboard_pending_offer.as_ref();
        match pending {
            Some(offer)
                if self
                    .pending_first_seen
                    .is_none_or(|(id, _)| id != offer.offer_id) =>
            {
                self.pending_first_seen = Some((offer.offer_id, now));
            }
            None => self.pending_first_seen = None,
            _ => {}
        }
        match pending {
            Some(offer) => {
                if self.dismissed_offer.is_some_and(|id| id != offer.offer_id) {
                    self.dismissed_offer = None;
                }
                if self.prompted_offer.is_some_and(|id| id != offer.offer_id) {
                    self.prompted_offer = None;
                }
            }
            None => {
                self.dismissed_offer = None;
                self.prompted_offer = None;
            }
        }

        if let Some(transfer) = curr.clipboard_transfer.as_ref() {
            if let Some(error) = transfer.error.as_ref() {
                self.optimistic = None;
                self.ready_until = None;
                if self.dismissed_failure == Some(transfer.offer_id) {
                    return None;
                }
                return Some(CardContent::Failed {
                    offer_id: transfer.offer_id,
                    message: error.clone(),
                    names: transfer.names.clone(),
                });
            }
            self.dismissed_failure = None;
            self.optimistic = None;
            if transfer.completed || transfer.percent >= 100 {
                if self.completed_seen != Some(transfer.offer_id) {
                    self.completed_seen = Some(transfer.offer_id);
                    self.ready_until = Some(now + READY_HOLD);
                    self.ready_dismissed = false;
                    self.ready_names = transfer.names.clone();
                }
                if !self.ready_dismissed {
                    return Some(CardContent::Ready {
                        names: self.ready_names.clone(),
                    });
                }
                return None;
            }
            self.completed_seen = None;
            return Some(CardContent::Receiving {
                offer_id: transfer.offer_id,
                transfer_id: Some(transfer.transfer_id),
                percent: transfer.percent,
                cancellable: transfer.cancellable,
                bytes_per_second: transfer.bytes_per_second,
                names: transfer.names.clone(),
            });
        }

        if let Some(until) = self.ready_until {
            if now < until {
                if self.ready_dismissed {
                    return None;
                }
                return Some(CardContent::Ready {
                    names: self.ready_names.clone(),
                });
            }
            self.ready_until = None;
            self.ready_dismissed = false;
            self.completed_seen = None;
        }

        if let Some(optimistic) = self.optimistic.as_ref() {
            let same_offer = pending.is_none_or(|offer| offer.offer_id == optimistic.offer_id);
            if same_offer
                && now.saturating_duration_since(optimistic.started_at) < OPTIMISTIC_RECEIVE_TIMEOUT
            {
                return Some(CardContent::Receiving {
                    offer_id: optimistic.offer_id,
                    transfer_id: None,
                    percent: 0,
                    cancellable: false,
                    bytes_per_second: None,
                    names: pending.map(|offer| offer.names.clone()).unwrap_or_default(),
                });
            }
            self.optimistic = None;
        }

        if let Some(offer) = pending {
            if self.dismissed_offer == Some(offer.offer_id) {
                return None;
            }
            let passive_due = self.pending_first_seen.is_some_and(|(id, at)| {
                id == offer.offer_id && now.saturating_duration_since(at) >= PASSIVE_PROMPT_DELAY
            });
            if self.prompted_offer != Some(offer.offer_id) && !self.arrival_ready && !passive_due {
                return None;
            }
            self.prompted_offer = Some(offer.offer_id);
            return Some(CardContent::Offer {
                offer_id: offer.offer_id,
                peer_name: offer.peer_name.clone(),
                entries: offer.entries,
                total_bytes: offer.total_bytes,
                names: offer.names.clone(),
            });
        }
        if curr.clipboard_transfer.is_none() {
            self.dismissed_failure = None;
        }
        None
    }

    pub(crate) fn handle_event(
        &mut self,
        content: &CardContent,
        event: CardEvent,
        status: &Status,
        now: Instant,
    ) -> Option<Action> {
        match (content, event) {
            (CardContent::Offer { offer_id, .. }, CardEvent::Accept) => {
                self.optimistic = Some(OptimisticReceive {
                    offer_id: *offer_id,
                    started_at: now,
                });
                self.prompted_offer = None;
                Some(Action::ClipboardAcceptOffer(*offer_id))
            }
            (CardContent::Offer { offer_id, .. }, CardEvent::Decline) => {
                self.dismissed_offer = Some(*offer_id);
                self.optimistic = None;
                Some(Action::ClipboardDeclineOffer(*offer_id))
            }
            (CardContent::Offer { offer_id, .. }, CardEvent::Close) => {
                self.dismissed_offer = Some(*offer_id);
                None
            }
            (
                CardContent::Receiving {
                    transfer_id: Some(transfer_id),
                    cancellable: true,
                    ..
                },
                CardEvent::Cancel,
            ) => {
                self.optimistic = None;
                self.ready_until = None;
                let _ = status;
                Some(Action::ClipboardCancelTransfer(*transfer_id))
            }
            (CardContent::Receiving { .. }, CardEvent::Close) => None,
            (CardContent::Ready { .. }, CardEvent::Close) => {
                self.ready_dismissed = true;
                None
            }
            (CardContent::Failed { offer_id, .. }, CardEvent::Close) => {
                self.dismissed_failure = Some(*offer_id);
                None
            }
            _ => None,
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let mut deadline = self.arrival_deadline.or(self.ready_until);
        if let Some(optimistic) = self.optimistic.as_ref() {
            let expiry = optimistic.started_at + OPTIMISTIC_RECEIVE_TIMEOUT;
            deadline = Some(deadline.map_or(expiry, |current| current.min(expiry)));
        }
        let transfer_shadowed = self
            .prev
            .as_ref()
            .is_some_and(|status| status.clipboard_transfer.is_some())
            || self.ready_until.is_some()
            || self.optimistic.is_some();
        if let Some((offer_id, seen_at)) = self.pending_first_seen
            && self.prompted_offer != Some(offer_id)
            && self.dismissed_offer != Some(offer_id)
            && !transfer_shadowed
        {
            let passive = seen_at + PASSIVE_PROMPT_DELAY;
            deadline = Some(deadline.map_or(passive, |current| current.min(passive)));
        }
        deadline
    }
}

fn card_header_height(has_meta: bool) -> f32 {
    if has_meta {
        CARD_TITLE_LINE + CARD_META_GAP + CARD_CAPTION_LINE
    } else {
        CARD_ICON_SIZE
    }
}

fn card_file_list_height(names: &[String], max_rows: usize) -> f32 {
    let rows = names
        .iter()
        .filter(|name| !name.trim().is_empty())
        .take(max_rows)
        .count();
    if rows == 0 {
        return 0.0;
    }
    let row_count = rows as f32;
    SPACE_2 + 2.0 * SPACE_1 + row_count * CARD_BODY_LINE + (row_count - 1.0).max(0.0)
}

fn computed_card_height(content: &CardContent) -> f32 {
    let (header, rows_height, controls) = match content {
        CardContent::Offer { names, .. } => (
            card_header_height(true),
            card_file_list_height(names, 2),
            SPACE_2 + CARD_BUTTON_HEIGHT,
        ),
        CardContent::Receiving {
            cancellable,
            bytes_per_second,
            names,
            ..
        } => {
            let meta = bytes_per_second.is_some_and(|rate| rate > 0);
            let actions = if *cancellable {
                SPACE_2 + CARD_BUTTON_HEIGHT
            } else {
                0.0
            };
            (
                card_header_height(meta),
                card_file_list_height(names, 2),
                SPACE_2 + CARD_PROGRESS_HEIGHT + actions,
            )
        }
        CardContent::Ready { names } => (
            card_header_height(true),
            card_file_list_height(names, 3),
            0.0,
        ),
        CardContent::Failed { names, .. } => (
            card_header_height(true),
            card_file_list_height(names, 3),
            0.0,
        ),
    };
    let outer = 2.0 * SPACE_3;
    outer + header + rows_height + controls + CARD_VERTICAL_SLACK
}

pub(crate) fn card_height_u32(content: &CardContent) -> u32 {
    computed_card_height(content).ceil() as u32
}

fn size_label(bytes: u64) -> String {
    crate::model::clipboard_size_label(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoticeAction {
    Accept,
    Decline,
    Cancel,
    Close,
}

fn icon_tile(ui: &mut egui::Ui, glyph: Glyph, tone: egui::Color32, soft: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, RECT_RADIUS, soft);
    painter.rect_stroke(
        rect,
        RECT_RADIUS,
        egui::Stroke::new(HAIRLINE, tone),
        egui::StrokeKind::Inside,
    );
    icons::paint(painter, rect.center(), glyph, 16.0, tone);
}

struct NoticeHeader {
    glyph: Glyph,
    tone: egui::Color32,
    soft: egui::Color32,
    title: String,
    meta: Option<String>,
    trailing: Option<String>,
    show_close: bool,
}

fn notice_header(ui: &mut egui::Ui, header: NoticeHeader) -> Option<NoticeAction> {
    let NoticeHeader {
        glyph,
        tone,
        soft,
        title,
        meta,
        trailing,
        show_close,
    } = header;
    let mut close = None;
    ui.horizontal_top(|ui| {
        icon_tile(ui, glyph, tone, soft);
        ui.add_space(SPACE_2);
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let close_reserve = if show_close { 28.0 } else { 0.0 };
                let trailing_reserve = if trailing.is_some() { 44.0 } else { 0.0 };
                let title_width =
                    (ui.available_width() - close_reserve - trailing_reserve).max(60.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(title_width, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(type_text(TypeRole::SectionTitle, title)).truncate(),
                        );
                    },
                );
                if let Some(trailing) = trailing {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(theme::semibold(trailing, 14.0));
                    });
                }
                if show_close {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if AgentApp::icon_button(ui, Glyph::Close, crate::i18n::t(Key::CommonClose))
                            .clicked()
                        {
                            close = Some(NoticeAction::Close);
                        }
                    });
                }
            });
            if let Some(meta) = meta {
                ui.add_space(2.0);
                ui.add(egui::Label::new(type_text(TypeRole::Caption, meta)).truncate());
            }
        });
    });
    close
}

fn notice_file_list(ui: &mut egui::Ui, names: &[String], max_rows: usize) {
    let visible: Vec<&String> = names
        .iter()
        .filter(|name| !name.trim().is_empty())
        .take(max_rows)
        .collect();
    if visible.is_empty() {
        return;
    }
    ui.add_space(SPACE_2);
    egui::Frame::new()
        .fill(theme::canvas())
        .stroke(egui::Stroke::new(HAIRLINE, theme::border()))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::symmetric(SPACE_2 as i8, SPACE_1 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            for (index, name) in visible.iter().enumerate() {
                if index > 0 {
                    ui.add_space(1.0);
                }
                ui.add(egui::Label::new(type_text(TypeRole::Body, (*name).clone())).truncate());
            }
        });
}

fn notice_progress_bar(ui: &mut egui::Ui, percent: u8) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 6.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, RECT_RADIUS, theme::canvas());
    let fraction = f32::from(percent.min(100)) / 100.0;
    if fraction > 0.0 {
        let filled =
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * fraction, rect.height()));
        painter.rect_filled(filled, RECT_RADIUS, theme::accent());
    }
    painter.rect_stroke(
        rect,
        RECT_RADIUS,
        egui::Stroke::new(HAIRLINE, theme::border()),
        egui::StrokeKind::Inside,
    );
}

fn offer_notice_ui(
    ui: &mut egui::Ui,
    peer_name: &str,
    entries: u32,
    total_bytes: u64,
    names: &[String],
    show_close: bool,
    compact: bool,
) -> Option<NoticeAction> {
    let size = size_label(total_bytes);
    let meta = if entries == 1 {
        crate::i18n::format(Key::CardOfferMetaOne, &[("size", &size)])
    } else {
        crate::i18n::format(
            Key::CardOfferMeta,
            &[("size", &size), ("entries", &entries.to_string())],
        )
    };
    if let Some(action) = notice_header(
        ui,
        NoticeHeader {
            glyph: Glyph::Download,
            tone: theme::accent(),
            soft: theme::accent_soft(),
            title: crate::i18n::format(Key::CardOffer, &[("peer", peer_name)]),
            meta: Some(meta),
            trailing: None,
            show_close,
        },
    ) {
        return Some(action);
    }
    notice_file_list(ui, names, if compact { 2 } else { 3 });
    ui.add_space(SPACE_2);
    let mut chosen = None;
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if AgentApp::compact_primary_button(
            ui,
            icons::with_text(Glyph::Download, crate::i18n::t(Key::CardAccept)),
        )
        .clicked()
        {
            chosen = Some(NoticeAction::Accept);
        }
        if AgentApp::compact_button(ui, crate::i18n::t(Key::CardDecline)).clicked() {
            chosen = Some(NoticeAction::Decline);
        }
    });
    chosen
}

fn transfer_notice_ui(
    ui: &mut egui::Ui,
    percent: u8,
    cancellable: bool,
    bytes_per_second: Option<u64>,
    names: &[String],
    show_close: bool,
) -> Option<NoticeAction> {
    let meta = bytes_per_second
        .filter(|rate| *rate > 0)
        .map(crate::model::clipboard_rate_label);
    if let Some(action) = notice_header(
        ui,
        NoticeHeader {
            glyph: Glyph::Download,
            tone: theme::accent(),
            soft: theme::accent_soft(),
            title: crate::i18n::t(Key::CardReceiving).to_owned(),
            meta,
            trailing: Some(format!("{percent}%")),
            show_close,
        },
    ) {
        return Some(action);
    }
    notice_file_list(ui, names, 2);
    ui.add_space(SPACE_2);
    notice_progress_bar(ui, percent);
    if !cancellable {
        return None;
    }
    ui.add_space(SPACE_2);
    let mut chosen = None;
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if AgentApp::compact_button(ui, crate::i18n::t(Key::CardCancel)).clicked() {
            chosen = Some(NoticeAction::Cancel);
        }
    });
    chosen
}

fn ready_notice_ui(ui: &mut egui::Ui, names: &[String], show_close: bool) -> Option<NoticeAction> {
    if let Some(action) = notice_header(
        ui,
        NoticeHeader {
            glyph: Glyph::Check,
            tone: theme::success(),
            soft: theme::success_soft(),
            title: crate::i18n::t(Key::CardReady).to_owned(),
            meta: Some(crate::i18n::t(Key::CardReadyHint).to_owned()),
            trailing: None,
            show_close,
        },
    ) {
        return Some(action);
    }
    notice_file_list(ui, names, 3);
    None
}

fn failed_notice_ui(
    ui: &mut egui::Ui,
    message: &str,
    names: &[String],
    show_close: bool,
) -> Option<NoticeAction> {
    if let Some(action) = notice_header(
        ui,
        NoticeHeader {
            glyph: Glyph::Warning,
            tone: theme::error_tone(),
            soft: theme::error_soft(),
            title: crate::i18n::t(Key::CardFailed).to_owned(),
            meta: Some(message.to_owned()),
            trailing: None,
            show_close,
        },
    ) {
        return Some(action);
    }
    notice_file_list(ui, names, 3);
    None
}

pub(crate) fn clipboard_offer_banner(
    ui: &mut egui::Ui,
    offer: &limina_ipc::ClipboardPendingOfferView,
) -> Option<NoticeAction> {
    let mut action = None;
    theme::card_frame()
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            action = offer_notice_ui(
                ui,
                &offer.peer_name,
                offer.entries,
                offer.total_bytes,
                &offer.names,
                false,
                false,
            );
        });
    action
}

pub(crate) fn direct_offer_banner(
    ui: &mut egui::Ui,
    offer: &limina_ipc::PendingDirectOffer,
) -> Option<NoticeAction> {
    let mut action = None;
    let peer = if offer.peer_name.trim().is_empty() {
        crate::i18n::t(Key::CommonUnnamedDevice)
    } else {
        offer.peer_name.trim()
    };
    theme::card_frame()
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            action = offer_notice_ui(
                ui,
                peer,
                offer.entries,
                offer.total_bytes,
                &offer.names,
                false,
                false,
            );
        });
    action
}

pub(crate) fn clipboard_transfer_banner(
    ui: &mut egui::Ui,
    transfer: &limina_ipc::ClipboardTransferView,
) -> Option<NoticeAction> {
    let mut action = None;
    theme::card_frame()
        .inner_margin(egui::Margin::symmetric(SPACE_4 as i8, SPACE_3 as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            action = transfer_notice_ui(
                ui,
                transfer.percent,
                transfer.cancellable,
                transfer.bytes_per_second,
                &transfer.names,
                false,
            );
        });
    action
}

pub(crate) fn clipboard_card_ui(ctx: &egui::Context, content: &CardContent) -> Option<CardEvent> {
    let mut event = None;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
        .show(ctx, |ui| {
            let frame = theme::card_frame()
                .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_3 as i8))
                .shadow(egui::Shadow {
                    offset: [0, 2],
                    blur: 8,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(32),
                });
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                ui.spacing_mut().item_spacing.y = 0.0;
                let action = match content {
                    CardContent::Offer {
                        peer_name,
                        entries,
                        total_bytes,
                        names,
                        ..
                    } => offer_notice_ui(ui, peer_name, *entries, *total_bytes, names, true, true),
                    CardContent::Receiving {
                        percent,
                        cancellable,
                        bytes_per_second,
                        names,
                        ..
                    } => transfer_notice_ui(
                        ui,
                        *percent,
                        *cancellable,
                        *bytes_per_second,
                        names,
                        false,
                    ),
                    CardContent::Ready { names } => ready_notice_ui(ui, names, true),
                    CardContent::Failed { message, names, .. } => {
                        failed_notice_ui(ui, message, names, true)
                    }
                };
                event = action.map(|action| match action {
                    NoticeAction::Accept => CardEvent::Accept,
                    NoticeAction::Decline => CardEvent::Decline,
                    NoticeAction::Cancel => CardEvent::Cancel,
                    NoticeAction::Close => CardEvent::Close,
                });
            });
        });
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::assert_text_fits_horizontally;
    use limina_ipc::{ClipboardPendingOfferView, LeaseView};

    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        fn visit(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, texts);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn notification_cards_render_file_names_within_bounds() {
        let contents = [
            CardContent::Offer {
                offer_id: [7; 16],
                peer_name: "Studio".to_owned(),
                entries: 4,
                total_bytes: 443 * 1024 * 1024,
                names: vec![
                    "first.bin".to_owned(),
                    "这是一个非常非常长用于检查截断与边界的文件名.tar.gz".to_owned(),
                    "third.bin".to_owned(),
                ],
            },
            CardContent::Receiving {
                offer_id: [7; 16],
                transfer_id: Some([8; 16]),
                percent: 42,
                cancellable: true,
                bytes_per_second: Some(10 * 1024 * 1024),
                names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
            },
            CardContent::Ready {
                names: vec!["first.bin".to_owned()],
            },
            CardContent::Failed {
                offer_id: [7; 16],
                message: "connection reset".to_owned(),
                names: vec!["first.bin".to_owned()],
            },
        ];
        for content in contents {
            let ctx = egui::Context::default();
            AgentApp::install_style(&ctx);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(CARD_WIDTH, card_height_u32(&content) as f32),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                assert!(clipboard_card_ui(ctx, &content).is_none());
            });
            assert_text_fits_horizontally(&output, "clipboard notification card");
            let texts = rendered_texts(&output);
            assert!(
                texts.iter().any(|text| text == "first.bin"),
                "file name missing from {content:?}: {texts:?}"
            );
            if matches!(content, CardContent::Receiving { .. }) {
                assert!(
                    texts.iter().any(|text| text == "10.0 MB/s"),
                    "transfer rate missing from {content:?}: {texts:?}"
                );
            }
        }
    }

    #[test]
    fn main_window_offer_banner_lists_file_names() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let offer = ClipboardPendingOfferView {
            offer_id: [7; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            peer_name: "Studio".to_owned(),
            entries: 3,
            total_bytes: 443 * 1024 * 1024,
            skipped_symlinks: 0,
            names: vec![
                "first.bin".to_owned(),
                "second.bin".to_owned(),
                "third.bin".to_owned(),
            ],
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert!(clipboard_offer_banner(ui, &offer).is_none());
            });
        });
        assert_text_fits_horizontally(&output, "clipboard offer banner");
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "first.bin"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "third.bin"), "{texts:?}");
    }

    #[test]
    fn main_window_transfer_banner_shows_rate() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let transfer = limina_ipc::ClipboardTransferView {
            transfer_id: [8; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            offer_id: [7; 16],
            receiving: true,
            percent: 42,
            cancellable: true,
            error: None,
            completed: false,
            bytes_per_second: Some(10 * 1024 * 1024),
            names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert!(clipboard_transfer_banner(ui, &transfer).is_none());
            });
        });
        assert_text_fits_horizontally(&output, "clipboard transfer banner");
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "10.0 MB/s"),
            "transfer rate missing: {texts:?}"
        );
    }

    fn lease(state: &str) -> LeaseView {
        LeaseView {
            target: "00".repeat(16),
            source: "22".repeat(16),
            epoch: 1,
            remaining_ms: 1000,
            policy: "local_priority".to_owned(),
            state: state.to_owned(),
        }
    }

    fn offer_status() -> Status {
        Status {
            clipboard_pending_offer: Some(ClipboardPendingOfferView {
                offer_id: [7; 16],
                peer_id: limina_proto::PeerId([2; 16]),
                peer_name: "peer-a".to_owned(),
                entries: 1,
                total_bytes: 443 * 1024 * 1024,
                skipped_symlinks: 0,
                names: vec!["archive.tar".to_owned()],
            }),
            ..Status::default()
        }
    }

    #[test]
    fn passive_prompt_deadline_is_scheduled() {
        let mut tracker = ClipboardCardTracker::default();
        let idle = offer_status();
        let t0 = Instant::now();
        assert!(tracker.update(&idle, t0).is_none());
        assert_eq!(tracker.next_deadline(), Some(t0 + PASSIVE_PROMPT_DELAY));
        let content = tracker
            .update(&idle, t0 + PASSIVE_PROMPT_DELAY)
            .expect("passive offer prompt");
        assert!(matches!(content, CardContent::Offer { .. }));
    }

    #[test]
    fn passive_deadline_is_suppressed_while_transfer_shadows_offer() {
        let mut tracker = ClipboardCardTracker::default();
        let idle = offer_status();
        let t0 = Instant::now();
        assert!(tracker.update(&idle, t0).is_none());
        let mut busy = idle.clone();
        busy.clipboard_transfer = Some(limina_ipc::ClipboardTransferView {
            transfer_id: [8; 16],
            peer_id: limina_proto::PeerId([2; 16]),
            offer_id: [9; 16],
            receiving: true,
            percent: 10,
            cancellable: true,
            error: None,
            completed: false,
            bytes_per_second: Some(1024),
            names: vec!["other.bin".to_owned()],
        });
        assert!(matches!(
            tracker.update(&busy, t0 + Duration::from_millis(100)),
            Some(CardContent::Receiving { .. })
        ));
        assert!(tracker.next_deadline().is_none());
        assert!(matches!(
            tracker.update(&idle, t0 + PASSIVE_PROMPT_DELAY + Duration::from_millis(1)),
            Some(CardContent::Offer { .. })
        ));
    }

    #[test]
    fn passive_idle_target_does_not_show_card_until_arrival_dwell() {
        let mut tracker = ClipboardCardTracker::default();
        let idle = offer_status();
        let t0 = Instant::now();
        assert!(tracker.update(&idle, t0).is_none());
        let away = Status {
            outbound: Some(lease("active")),
            ..idle.clone()
        };
        let t1 = t0 + Duration::from_secs(3);
        assert_eq!(tracker.update(&away, t1), None);
        assert_eq!(tracker.update(&idle, t1 + Duration::from_millis(10)), None);
        assert!(matches!(
            tracker.update(&idle, t1 + Duration::from_millis(260)),
            Some(CardContent::Offer { .. })
        ));
    }

    #[test]
    fn target_arrival_gate_resets_after_inbound_lease_ends() {
        let mut tracker = ClipboardCardTracker::default();
        let idle = Status::default();
        let inbound = Status {
            inbounds: vec![lease("active")],
            ..idle.clone()
        };
        let t0 = Instant::now();
        assert!(tracker.update(&inbound, t0).is_none());
        assert!(
            tracker
                .update(&inbound, t0 + Duration::from_millis(260))
                .is_none()
        );
        assert!(
            tracker
                .update(&idle, t0 + Duration::from_millis(300))
                .is_none()
        );
        let offer = Status {
            inbounds: vec![lease("active")],
            ..offer_status()
        };
        assert!(
            tracker
                .update(&offer, t0 + Duration::from_millis(310))
                .is_none()
        );
        assert!(matches!(
            tracker.update(&offer, t0 + Duration::from_millis(580)),
            Some(CardContent::Offer { .. })
        ));
    }

    #[test]
    fn dismissing_offer_hides_card_but_keeps_pending_flow_until_new_offer() {
        let mut tracker = ClipboardCardTracker::default();
        let away = Status {
            outbound: Some(lease("active")),
            ..offer_status()
        };
        let idle = offer_status();
        let t0 = Instant::now();
        tracker.update(&away, t0);
        tracker.update(&idle, t0 + Duration::from_millis(10));
        let content = tracker
            .update(&idle, t0 + Duration::from_millis(300))
            .expect("offer card");
        assert!(
            tracker
                .handle_event(
                    &content,
                    CardEvent::Close,
                    &idle,
                    t0 + Duration::from_millis(310)
                )
                .is_none()
        );
        assert!(
            tracker
                .update(&idle, t0 + Duration::from_millis(320))
                .is_none()
        );
    }

    #[test]
    fn receiving_card_carries_transfer_rate() {
        let mut tracker = ClipboardCardTracker::default();
        let status = Status {
            clipboard_transfer: Some(limina_ipc::ClipboardTransferView {
                transfer_id: [8; 16],
                peer_id: limina_proto::PeerId([2; 16]),
                offer_id: [7; 16],
                receiving: true,
                percent: 42,
                cancellable: true,
                error: None,
                completed: false,
                bytes_per_second: Some(10 * 1024 * 1024),
                names: vec!["big.bin".to_owned()],
            }),
            ..Status::default()
        };
        assert_eq!(
            tracker.update(&status, Instant::now()),
            Some(CardContent::Receiving {
                offer_id: [7; 16],
                transfer_id: Some([8; 16]),
                percent: 42,
                cancellable: true,
                bytes_per_second: Some(10 * 1024 * 1024),
                names: vec!["big.bin".to_owned()],
            })
        );
    }

    #[test]
    fn transfer_completion_briefly_shows_ready_card() {
        let mut tracker = ClipboardCardTracker::default();
        let mut progress = Status {
            clipboard_transfer: Some(limina_ipc::ClipboardTransferView {
                transfer_id: [8; 16],
                peer_id: limina_proto::PeerId([2; 16]),
                offer_id: [7; 16],
                receiving: true,
                percent: 100,
                cancellable: true,
                error: None,
                completed: false,
                bytes_per_second: None,
                names: vec!["big.bin".to_owned()],
            }),
            ..Status::default()
        };
        let t0 = Instant::now();
        assert_eq!(
            tracker.update(&progress, t0),
            Some(CardContent::Ready {
                names: vec!["big.bin".to_owned()]
            })
        );
        progress.clipboard_transfer = None;
        assert_eq!(
            tracker.update(&progress, t0 + Duration::from_millis(100)),
            Some(CardContent::Ready {
                names: vec!["big.bin".to_owned()]
            })
        );
        assert_eq!(
            tracker.update(&progress, t0 + READY_HOLD + Duration::from_millis(1)),
            None
        );
    }
}
