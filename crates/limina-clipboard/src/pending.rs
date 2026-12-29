use limina_ipc::{ClipboardPendingOfferView, Status};
use limina_proto::{ClipboardAnnounce, parse_peer_id_hex};
use std::collections::{HashMap, VecDeque};

const KNOWN_CONFIRM_CAPACITY: usize = 8;

#[derive(Debug, Default)]
pub struct KnownConfirmOffers {
    entries: HashMap<[u8; 16], ClipboardAnnounce>,
    order: VecDeque<[u8; 16]>,
}

impl KnownConfirmOffers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, announce: ClipboardAnnounce) {
        let offer_id = announce.offer_id;
        if self.entries.insert(offer_id, announce).is_none() {
            while self.order.len() >= KNOWN_CONFIRM_CAPACITY {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(offer_id);
        }
    }

    pub fn get(&self, offer_id: &[u8; 16]) -> Option<&ClipboardAnnounce> {
        self.entries.get(offer_id)
    }

    pub fn remove(&mut self, offer_id: [u8; 16]) -> Option<ClipboardAnnounce> {
        self.order.retain(|existing| existing != &offer_id);
        self.entries.remove(&offer_id)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

pub fn view_for_announce(
    announce: &ClipboardAnnounce,
    status: &Status,
) -> Option<ClipboardPendingOfferView> {
    if !announce.has_files() {
        return None;
    }
    let summary = announce.file_summary.as_ref()?;
    let peer_name = status
        .peers
        .iter()
        .find(|peer| parse_peer_id_hex(&peer.peer_id) == Some(announce.origin))
        .map(|peer| peer.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Device".to_owned());
    Some(ClipboardPendingOfferView {
        offer_id: announce.offer_id,
        peer_id: announce.origin,
        peer_name,
        entries: summary.entries,
        total_bytes: summary.total_bytes,
        skipped_symlinks: summary.skipped_symlinks,
        names: summary.preview_names.clone(),
    })
}

pub fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub fn file_too_large_message(total_bytes: u64, max_file_mib: u32) -> String {
    let limit = u64::from(max_file_mib).saturating_mul(1024 * 1024);
    format!(
        "File is too large to receive: {} exceeds the {} limit",
        format_size(total_bytes),
        format_size(limit)
    )
}

pub fn notice_body(offer: &ClipboardPendingOfferView) -> String {
    let counts = format!(
        "{} items, {}",
        offer.entries,
        format_size(offer.total_bytes)
    );
    if offer.names.is_empty() {
        counts
    } else {
        format!("{}\n{counts}", offer.names.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::PeerView;
    use limina_proto::{CLIPBOARD_HAS_FILES, FileOfferSummary};

    #[test]
    fn view_uses_peer_name_and_file_summary() {
        let origin = limina_proto::PeerId([7u8; 16]);
        let mut status = Status::default();
        status.peers.push(PeerView {
            peer_id: "07".repeat(16),
            name: "Studio".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        });
        let announce = ClipboardAnnounce {
            offer_id: [3u8; 16],
            origin,
            seq: 1,
            content_hash: [9u8; 32],
            total_bytes: 1024,
            kind_flags: CLIPBOARD_HAS_FILES,
            formats: vec![limina_proto::URI_LIST_MIME.to_owned()],
            file_summary: Some(FileOfferSummary {
                entries: 2,
                total_bytes: 1024,
                skipped_symlinks: 0,
                preview_names: vec!["one.bin".to_owned(), "two.bin".to_owned()],
            }),
        };
        let view = view_for_announce(&announce, &status).expect("pending view");
        assert_eq!(view.peer_name, "Studio");
        assert_eq!(view.entries, 2);
        assert_eq!(view.total_bytes, 1024);
        assert_eq!(view.names, ["one.bin", "two.bin"]);
        assert!(notice_body(&view).contains("one.bin"));
        assert!(!announce.has_text());
    }

    #[test]
    fn known_confirm_offers_keep_bounded_order_and_support_removal() {
        let mut known = KnownConfirmOffers::new();
        for index in 1..=9u8 {
            let mut announce = ClipboardAnnounce {
                offer_id: [index; 16],
                origin: limina_proto::PeerId([7u8; 16]),
                seq: u64::from(index),
                content_hash: [9u8; 32],
                total_bytes: 1024,
                kind_flags: CLIPBOARD_HAS_FILES,
                formats: vec![limina_proto::URI_LIST_MIME.to_owned()],
                file_summary: None,
            };
            announce.seq = u64::from(index);
            known.insert(announce);
        }
        assert!(known.get(&[1; 16]).is_none());
        assert!(known.get(&[2; 16]).is_some());
        assert!(known.get(&[9; 16]).is_some());
        assert!(known.remove([2; 16]).is_some());
        assert!(known.get(&[2; 16]).is_none());
        known.clear();
        assert!(known.get(&[9; 16]).is_none());
    }

    #[test]
    fn size_formatting_is_compact() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(64 * 1024 * 1024), "64.0 MB");
    }
}
