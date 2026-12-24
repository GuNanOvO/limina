use limina_ipc::{ClipboardPendingOfferView, Status};
use limina_proto::{ClipboardAnnounce, parse_peer_id_hex};

pub fn view_for_announce(
    announce: &ClipboardAnnounce,
    status: &Status,
) -> Option<ClipboardPendingOfferView> {
    if !announce.has_files() {
        return None;
    }
    let summary = announce.file_summary?;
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

pub fn notice_body(offer: &ClipboardPendingOfferView) -> String {
    format!(
        "{} items, {}",
        offer.entries,
        format_size(offer.total_bytes)
    )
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
            connected: true,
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
            }),
        };
        let view = view_for_announce(&announce, &status).expect("pending view");
        assert_eq!(view.peer_name, "Studio");
        assert_eq!(view.entries, 2);
        assert_eq!(view.total_bytes, 1024);
        assert!(!announce.has_text());
    }

    #[test]
    fn size_formatting_is_compact() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(64 * 1024 * 1024), "64.0 MB");
    }
}
