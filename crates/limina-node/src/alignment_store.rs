//! Durable network-scoped seam alignment persistence helper.

use limina_proto::TopologyAnnounce;

pub(crate) fn persist_alignments_for(
    store_path: &std::path::Path,
    network: &str,
    topology: &TopologyAnnounce,
) -> Result<(), String> {
    let Some(path) = store_path
        .parent()
        .map(|parent| parent.join(limina_config::ALIGNMENT_FILE))
    else {
        return Ok(());
    };
    let _config_lock = limina_config::lock_config_state(&path).map_err(|err| err.to_string())?;
    let mut store = limina_config::AlignmentStore::load(&path).map_err(|err| err.to_string())?;
    store
        .replace(network, topology.alignments.clone())
        .map_err(|err| err.to_string())
}
