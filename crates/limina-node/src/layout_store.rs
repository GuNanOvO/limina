//! Durable layout projection shared by the runtime and control service.

use crate::status_feed::StatusFeed;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use limina_layout::Layout;
use limina_node::network::NetworkState;
use limina_proto::{LayoutAnnounce, OutputAnnounce, PeerId};

pub(crate) fn sync_layout_from_topology(
    networks: &Arc<Mutex<NetworkState>>,
    layout: &Arc<Mutex<Layout>>,
    layout_path: &Path,
    status: &Arc<StatusFeed>,
    local: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    let outputs = if graph.outputs().is_empty() {
        vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }]
    } else {
        graph.outputs().to_vec()
    };
    let announcement = {
        let state = networks.lock().expect("network state mutex");
        state
            .topology()
            .map(|topology| topology.local_layout_with_outputs(local, &outputs))
    };
    let Some(announcement) = announcement else {
        return;
    };
    if graph.set(outputs, announcement.edges).is_ok() {
        let announcement = graph.announcement();
        if let Err(err) = persist_layout(layout_path, &announcement) {
            tracing::warn!(%err, "layout projection not persisted");
        }
        if let Ok(mut status) = status.lock() {
            status.layout_revision = Some(announcement.revision);
            status.layout = Some(announcement);
        }
    }
}

pub(crate) fn load_layout(path: &std::path::Path) -> Layout {
    let mut layout = Layout::new();
    let Ok(text) = fs::read_to_string(path) else {
        return layout;
    };
    if let Ok(announce) = serde_json::from_str::<LayoutAnnounce>(&text) {
        if let Err(err) = layout.apply(announce) {
            tracing::warn!(?err, "persisted layout rejected");
        }
    }
    layout
}

pub(crate) fn persist_layout(path: &std::path::Path, announce: &LayoutAnnounce) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(announce).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, data)?;
    fs::rename(temporary, path)
}
