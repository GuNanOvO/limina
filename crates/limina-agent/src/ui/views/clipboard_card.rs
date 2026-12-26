use std::time::{Duration, Instant};

use limina_ipc::Status;

use crate::i18n::Key;
use crate::model::Action;
use crate::ui::AgentApp;
use crate::ui::theme::{self, TypeRole, type_text};

pub(crate) const CARD_WIDTH_U32: u32 = 340;
pub(crate) const CARD_HEIGHT_U32: u32 = 88;
pub(crate) const CARD_WIDTH: f32 = CARD_WIDTH_U32 as f32;
pub(crate) const CARD_HEIGHT: f32 = CARD_HEIGHT_U32 as f32;

const FOCUS_DWELL: Duration = Duration::from_millis(250);
const READY_HOLD: Duration = Duration::from_millis(2500);
const PASSIVE_PROMPT_DELAY: Duration = Duration::from_secs(30);
const OPTIMISTIC_RECEIVE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CardContent {
    Offer {
        offer_id: [u8; 16],
        peer_name: String,
        entries: u32,
        total_bytes: u64,
    },
    Receiving {
        offer_id: [u8; 16],
        transfer_id: Option<[u8; 16]>,
        percent: u8,
        cancellable: bool,
    },
    Ready,
    Failed {
        offer_id: [u8; 16],
        message: String,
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
                });
            }
            self.dismissed_failure = None;
            self.optimistic = None;
            if transfer.completed || transfer.percent >= 100 {
                if self.completed_seen != Some(transfer.offer_id) {
                    self.completed_seen = Some(transfer.offer_id);
                    self.ready_until = Some(now + READY_HOLD);
                    self.ready_dismissed = false;
                }
                if !self.ready_dismissed {
                    return Some(CardContent::Ready);
                }
                return None;
            }
            self.completed_seen = None;
            return Some(CardContent::Receiving {
                offer_id: transfer.offer_id,
                transfer_id: Some(transfer.transfer_id),
                percent: transfer.percent,
                cancellable: transfer.cancellable,
            });
        }

        if let Some(until) = self.ready_until {
            if now < until {
                if self.ready_dismissed {
                    return None;
                }
                return Some(CardContent::Ready);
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
            (
                CardContent::Offer {
                    offer_id,
                    peer_name,
                    entries,
                    total_bytes,
                },
                CardEvent::Accept,
            ) => {
                let _ = (peer_name, entries, total_bytes);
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
            (CardContent::Ready, CardEvent::Close) => {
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
        deadline
    }
}

fn size_label(bytes: u64) -> String {
    crate::model::clipboard_size_label(bytes)
}

pub(crate) fn clipboard_card_ui(ctx: &egui::Context, content: &CardContent) -> Option<CardEvent> {
    let mut event = None;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
        .show(ctx, |ui| {
            let frame = egui::Frame::NONE
                .fill(theme::card_bg())
                .stroke(egui::Stroke::new(1.0_f32, theme::border()))
                .corner_radius(12.0)
                .inner_margin(egui::Margin::symmetric(14, 10))
                .shadow(egui::Shadow {
                    offset: [0, 4],
                    blur: 18,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(48),
                });
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                match content {
                    CardContent::Offer {
                        peer_name,
                        entries,
                        total_bytes,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            let title = crate::i18n::format(
                                Key::CardOffer,
                                &[
                                    ("peer", peer_name),
                                    ("size", &size_label(*total_bytes)),
                                    ("entries", &entries.to_string()),
                                ],
                            );
                            ui.add(
                                egui::Label::new(type_text(TypeRole::SectionTitle, title))
                                    .truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if AgentApp::compact_button(ui, "×").clicked() {
                                        event = Some(CardEvent::Close);
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if AgentApp::compact_button(ui, crate::i18n::t(Key::CardAccept))
                                .clicked()
                            {
                                event = Some(CardEvent::Accept);
                            }
                            if AgentApp::compact_button(ui, crate::i18n::t(Key::CardDecline))
                                .clicked()
                            {
                                event = Some(CardEvent::Decline);
                            }
                        });
                    }
                    CardContent::Receiving {
                        percent,
                        cancellable,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            let label = crate::i18n::format(
                                Key::CardReceiving,
                                &[("percent", &percent.to_string())],
                            );
                            ui.label(type_text(TypeRole::Body, label));
                            if *cancellable {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if AgentApp::compact_button(
                                            ui,
                                            crate::i18n::t(Key::CardCancel),
                                        )
                                        .clicked()
                                        {
                                            event = Some(CardEvent::Cancel);
                                        }
                                    },
                                );
                            }
                        });
                        ui.add_space(8.0);
                        ui.add(
                            egui::ProgressBar::new(f32::from(*percent) / 100.0)
                                .desired_width(f32::INFINITY)
                                .show_percentage(),
                        );
                    }
                    CardContent::Ready => {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("✓").size(18.0).color(theme::success()));
                            ui.label(type_text(TypeRole::Body, crate::i18n::t(Key::CardReady)));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if AgentApp::compact_button(ui, "×").clicked() {
                                        event = Some(CardEvent::Close);
                                    }
                                },
                            );
                        });
                    }
                    CardContent::Failed { message, .. } => {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(type_text(
                                    TypeRole::Body,
                                    crate::i18n::t(Key::CardFailed),
                                ))
                                .truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if AgentApp::compact_button(ui, "×").clicked() {
                                        event = Some(CardEvent::Close);
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(type_text(TypeRole::Caption, message.clone()))
                                .truncate(),
                        );
                    }
                }
            });
        });
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::{ClipboardPendingOfferView, LeaseView};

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
            }),
            ..Status::default()
        }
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
            }),
            ..Status::default()
        };
        let t0 = Instant::now();
        assert_eq!(tracker.update(&progress, t0), Some(CardContent::Ready));
        progress.clipboard_transfer = None;
        assert_eq!(
            tracker.update(&progress, t0 + Duration::from_millis(100)),
            Some(CardContent::Ready)
        );
        assert_eq!(
            tracker.update(&progress, t0 + READY_HOLD + Duration::from_millis(1)),
            None
        );
    }
}
