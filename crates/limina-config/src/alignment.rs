//! Local seam calibrations, stored separately from membership and topology.
//!
//! The authoritative copies travel in `TopologyAnnounce.alignments`; this
//! file survives a restart and is reloaded before a node starts routing.

use std::fs;
use std::path::{Path, PathBuf};

use limina_proto::SeamCalibration;
use serde::{Deserialize, Serialize};

use crate::identity::write_private;
use crate::{
    CONFIG_SCHEMA_VERSION, ConfigError, encode_config_toml, lock_config_state, parse_config_toml,
};

pub const ALIGNMENT_FILE: &str = "alignment.toml";

#[derive(Debug, Serialize, Deserialize)]
struct AlignmentFile {
    schema_version: u32,
    #[serde(default)]
    network_id: String,
    #[serde(default)]
    seams: Vec<SeamCalibration>,
}

#[derive(Debug)]
pub struct AlignmentStore {
    path: PathBuf,
    network_id: String,
    seams: Vec<SeamCalibration>,
}

impl AlignmentStore {
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let parent_exists = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .is_none_or(Path::exists);
        if !parent_exists {
            return Ok(Self {
                path,
                network_id: String::new(),
                seams: Vec::new(),
            });
        }
        let _lock = lock_config_state(&path)?;
        if !path.exists() {
            return Ok(Self {
                path,
                network_id: String::new(),
                seams: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)?;
        let file: AlignmentFile = parse_config_toml(&path, &text)?;
        Ok(Self {
            path,
            network_id: file.network_id,
            seams: file.seams,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn network_id(&self) -> &str {
        &self.network_id
    }

    pub fn seams(&self) -> &[SeamCalibration] {
        &self.seams
    }

    pub fn get(&self, key: &limina_proto::SeamKey) -> Option<&SeamCalibration> {
        self.seams
            .iter()
            .find(|calibration| &calibration.key == key)
    }

    /// Replace the stored set. Switching networks discards calibrations from
    /// the previous network because their geometry cannot be trusted there.
    pub fn replace(
        &mut self,
        network_id: &str,
        mut seams: Vec<SeamCalibration>,
    ) -> Result<(), ConfigError> {
        if self.network_id != network_id {
            self.seams.clear();
        }
        seams.sort_by(|left, right| {
            (
                left.key.first.peer.0,
                left.key.first.output,
                left.key.second.peer.0,
                left.key.second.output,
            )
                .cmp(&(
                    right.key.first.peer.0,
                    right.key.first.output,
                    right.key.second.peer.0,
                    right.key.second.output,
                ))
        });
        let previous = std::mem::replace(&mut self.seams, seams);
        let previous_network = std::mem::replace(&mut self.network_id, network_id.to_owned());
        if let Err(err) = self.save() {
            self.seams = previous;
            self.network_id = previous_network;
            return Err(err);
        }
        Ok(())
    }

    fn save(&self) -> Result<(), ConfigError> {
        let file = AlignmentFile {
            schema_version: CONFIG_SCHEMA_VERSION,
            network_id: self.network_id.clone(),
            seams: self.seams.clone(),
        };
        let text = encode_config_toml(&self.path, &file)?;
        write_private(&self.path, text.as_bytes())
    }
}
