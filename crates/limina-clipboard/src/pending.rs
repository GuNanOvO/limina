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
