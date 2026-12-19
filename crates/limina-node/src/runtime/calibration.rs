//! Live seam-calibration drafts.
//!
//! A draft is deliberately transient: the editor owns the committed
//! `alignment.toml` record, while this coordinator only relays normalized
//! ranges and a cursor over the authenticated mesh. It never writes settings
//! and never grants input or focus.

use super::*;

use limina_ipc::{VisualCalibration, VisualCue};
use limina_layout::{SeamEnd, SeamKey};

#[derive(Debug, Default)]
pub(super) struct CalibrationCoordinator {
    local: Option<LocalPreview>,
    peers: HashMap<PeerId, (u64, u64)>,
    next_seq: u64,
    #[cfg(target_os = "linux")]
    x11: Option<(x11rb::rust_connection::RustConnection, u32)>,
}

pub(super) struct PreviewDraft {
    pub session: u64,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub cursor: Option<u16>,
}

pub(super) struct RemotePreview {
    pub network: String,
    pub session: u64,
    pub seq: u64,
    pub owner: String,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub cursor: Option<u16>,
    pub active: bool,
}

#[derive(Debug, Clone)]
struct LocalPreview {
    session: u64,
    seq: u64,
    seam: SeamKey,
    u0: u16,
    u1: u16,
    v0: u16,
    v1: u16,
    cursor: Option<u16>,
}

impl CalibrationCoordinator {
    pub(super) fn active(&self) -> bool {
        self.local.is_some()
    }
}

fn valid_range(u0: u16, u1: u16, v0: u16, v1: u16) -> bool {
    u0 < u1 && u1 <= 1000 && v0 < v1 && v1 <= 1000
}

fn seam_exists(runtime: &Runtime, seam: &SeamKey) -> bool {
    let state = runtime
        .network
        .network_state
        .lock()
        .expect("network state mutex");
    let Some(topology) = state.topology() else {
        return false;
    };
    topology.edges().iter().any(|edge| {
        (edge.from == seam.first.peer
            && edge.from_output == seam.first.output
            && edge.side == seam.first.side
            && edge.to == seam.second.peer
            && edge.to_output == seam.second.output
            && edge.side.opposite() == seam.second.side)
            || (edge.from == seam.second.peer
                && edge.from_output == seam.second.output
                && edge.side == seam.second.side
                && edge.to == seam.first.peer
                && edge.to_output == seam.first.output
                && edge.side.opposite() == seam.first.side)
    })
}

fn output_extent(runtime: &Runtime, end: SeamEnd) -> Option<u16> {
    let layout = runtime.network.layout.lock().expect("layout mutex");
    let output = layout.outputs().iter().find(|output| {
        output.id == end.output
            && (end.peer == runtime.local
                || runtime
                    .network
                    .peer_outputs
                    .get(&end.peer)
                    .is_some_and(|(_, outputs)| {
                        outputs.iter().any(|candidate| candidate.id == end.output)
                    }))
    })?;
    Some(match end.side {
        Side::Left | Side::Right => output.height,
        Side::Top | Side::Bottom => output.width,
    })
}

fn local_end(runtime: &Runtime, seam: &SeamKey) -> Option<SeamEnd> {
    if seam.first.peer == runtime.local {
        Some(seam.first)
    } else if seam.second.peer == runtime.local {
        Some(seam.second)
    } else {
        None
    }
}

fn peer_end(runtime: &Runtime, seam: &SeamKey) -> Option<SeamEnd> {
    if seam.first.peer == runtime.local {
        Some(seam.second)
    } else if seam.second.peer == runtime.local {
        Some(seam.first)
    } else {
        None
    }
}

fn active_network(runtime: &Runtime) -> String {
    runtime
        .network
        .network_state
        .lock()
        .expect("network state mutex")
        .active()
        .unwrap_or_default()
        .to_owned()
}

fn mapped_cursor(
    seam: &SeamKey,
    owner: PeerId,
    u0: u16,
    u1: u16,
    v0: u16,
    v1: u16,
    cursor: u16,
) -> Option<u16> {
    let (source_start, source_end, target_start, target_end) = if owner == seam.first.peer {
        (f64::from(u0), f64::from(u1), f64::from(v0), f64::from(v1))
    } else if owner == seam.second.peer {
        (f64::from(v0), f64::from(v1), f64::from(u0), f64::from(u1))
    } else {
        return None;
    };
    if source_end <= source_start || cursor > 1000 {
        return None;
    }
    let t = (f64::from(cursor) - source_start) / (source_end - source_start);
    Some(
        (target_start + t * (target_end - target_start))
            .round()
            .clamp(0.0, 1000.0) as u16,
    )
}

fn preview_cursor(
    current: Option<&LocalPreview>,
    session: u64,
    seam: &SeamKey,
    cursor: Option<u16>,
) -> Option<u16> {
    if let Some(cursor) = cursor {
        return Some(cursor.min(1000));
    }
    current
        .filter(|preview| preview.session == session && &preview.seam == seam)
        .and_then(|preview| preview.cursor)
}

fn normalized_cursor(raw: i32, extent: u16) -> (u16, i32) {
    let extent = i32::from(extent.max(1));
    let raw = raw.clamp(0, extent - 1);
    let along = ((i64::from(raw) * 1000) / i64::from(extent)).clamp(0, 1000) as u16;
    (along, raw)
}

#[cfg(target_os = "windows")]
impl CalibrationCoordinator {
    fn cursor_position(&mut self) -> Option<(i32, i32)> {
        limina_input::windows::display::cursor_position()
    }
}

#[cfg(target_os = "linux")]
impl CalibrationCoordinator {
    fn cursor_position(&mut self) -> Option<(i32, i32)> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;

        // Wayland's security model has no global pointer query. KWin/GNOME
        // bridges report the pointer instead, so never trust XWayland here.
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return None;
        }
        if self.x11.is_none() {
            let (connection, screen) = x11rb::connect(None).ok()?;
            let root = connection.setup().roots.get(screen)?.root;
            self.x11 = Some((connection, root));
        }
        let (connection, root) = self.x11.as_ref()?;
        let pointer = connection.query_pointer(*root).ok()?.reply().ok()?;
        if !pointer.same_screen {
            return None;
        }
        Some((i32::from(pointer.root_x), i32::from(pointer.root_y)))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
impl CalibrationCoordinator {
    fn cursor_position(&mut self) -> Option<(i32, i32)> {
        None
    }
}

/// Sample the local desktop cursor while a calibration draft is active.
pub(super) async fn tick(runtime: &mut Runtime) {
    if !runtime.calibration.active() {
        return;
    }
    let Some((x, y)) = runtime.calibration.cursor_position() else {
        return;
    };
    global_pointer(runtime, x, y).await;
}

#[cfg(target_os = "windows")]
async fn global_pointer(runtime: &mut Runtime, x: i32, y: i32) {
    let Some((output, x, y)) = windows_cursor_in_output(runtime, x, y) else {
        return;
    };
    pointer(runtime, output, x, y).await;
}

#[cfg(target_os = "windows")]
fn windows_cursor_in_output(runtime: &Runtime, x: i32, y: i32) -> Option<(u16, i32, i32)> {
    let monitors = limina_input::windows::display::monitors();
    let (id, monitor) = monitors.iter().enumerate().find(|(_, monitor)| {
        x >= monitor.x
            && x < monitor.x + monitor.width
            && y >= monitor.y
            && y < monitor.y + monitor.height
    })?;
    let id = u16::try_from(id).ok()?;
    let output_id = {
        let layout = runtime.network.layout.lock().expect("layout mutex");
        layout
            .outputs()
            .iter()
            .find(|output| output.id == id)
            .map(|output| output.id)
    }?;
    Some((
        output_id,
        limina_proto::physical_to_logical(x - monitor.x, monitor.scale_milli),
        limina_proto::physical_to_logical(y - monitor.y, monitor.scale_milli),
    ))
}

#[cfg(not(target_os = "windows"))]
async fn global_pointer(runtime: &mut Runtime, x: i32, y: i32) {
    let Some(local) = runtime
        .calibration
        .local
        .as_ref()
        .and_then(|preview| local_end(runtime, &preview.seam))
    else {
        return;
    };
    let Some(output) = ({
        let layout = runtime.network.layout.lock().expect("layout mutex");
        layout
            .outputs()
            .iter()
            .find(|output| output.id == local.output)
            .cloned()
    }) else {
        return;
    };
    pointer(
        runtime,
        local.output,
        x.saturating_sub(output.x),
        y.saturating_sub(output.y),
    )
    .await;
}

/// Consume a pointer position reported by a resident desktop bridge.
pub(super) async fn pointer(runtime: &mut Runtime, output: u16, x: i32, y: i32) {
    let Some(local) = runtime
        .calibration
        .local
        .as_ref()
        .and_then(|preview| local_end(runtime, &preview.seam))
    else {
        return;
    };
    if local.output != output {
        return;
    }
    let Some(extent) = output_extent(runtime, local) else {
        return;
    };
    let raw = match local.side {
        Side::Left | Side::Right => y,
        Side::Top | Side::Bottom => x,
    };
    let (along, raw) = normalized_cursor(raw, extent);
    runtime
        .on_calibration_cursor(output, local.side, along, Some(raw))
        .await;
}

impl Runtime {
    fn publish_calibration(&mut self, seam: &SeamKey) -> Option<VisualCue> {
        let local = local_end(self, seam)?;
        let preview = self.calibration.local.as_ref()?;
        let (start, end) = if local.peer == seam.first.peer {
            (preview.u0, preview.u1)
        } else {
            (preview.v0, preview.v1)
        };
        let cue = VisualCue::calibration(
            0,
            local.output,
            local.side,
            VisualCalibration {
                start: start.min(1000),
                end: end.min(1000),
                cursor: preview.cursor,
            },
        );
        visual::publish_calibration(self, cue.clone());
        Some(cue)
    }

    pub(super) async fn on_calibration_preview(&mut self, draft: PreviewDraft) {
        let PreviewDraft {
            session,
            seam,
            u0,
            u1,
            v0,
            v1,
            cursor,
        } = draft;
        if session == 0 || !valid_range(u0, u1, v0, v1) || !seam_exists(self, &seam) {
            return;
        }
        // The daemon owns the preview sequence so a cursor update from the
        // edge path cannot be overwritten by a lower editor sequence.
        let cursor = preview_cursor(self.calibration.local.as_ref(), session, &seam, cursor);
        self.calibration.next_seq = self.calibration.next_seq.saturating_add(1);
        let seq = self.calibration.next_seq;
        self.calibration.local = Some(LocalPreview {
            session,
            seq,
            seam: seam.clone(),
            u0,
            u1,
            v0,
            v1,
            cursor,
        });
        let Some(other) = peer_end(self, &seam) else {
            return;
        };
        self.publish_calibration(&seam);
        let network = active_network(self);
        self.mesh
            .send(
                other.peer,
                MeshMessage::CalibrationPreview {
                    network,
                    session,
                    seq,
                    owner: hex(&self.local.0),
                    seam,
                    u0,
                    u1,
                    v0,
                    v1,
                    cursor,
                    active: true,
                },
            )
            .await;
    }

    pub(super) async fn clear_calibration_drafts(&mut self) {
        let Some(preview) = self.calibration.local.take() else {
            visual::clear_calibration(self);
            return;
        };
        visual::clear_calibration(self);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session: preview.session,
                        seq: preview.seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: None,
                        active: false,
                    },
                )
                .await;
        }
    }

    pub(super) async fn on_calibration_end(&mut self, session: u64) {
        let Some(preview) = self.calibration.local.take() else {
            return;
        };
        if preview.session != session {
            self.calibration.local = Some(preview);
            return;
        }
        visual::clear_calibration(self);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session,
                        seq: preview.seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: None,
                        active: false,
                    },
                )
                .await;
        }
    }

    pub(super) async fn on_remote_calibration(&mut self, peer: PeerId, preview: RemotePreview) {
        let RemotePreview {
            network,
            session,
            seq,
            owner,
            seam,
            u0,
            u1,
            v0,
            v1,
            cursor,
            active,
        } = preview;
        if owner != hex(&peer.0) || session == 0 {
            return;
        }
        if !active {
            if let Some((known_session, _)) = self.calibration.peers.get(&peer)
                && *known_session == session
            {
                self.calibration.peers.remove(&peer);
                visual::clear_calibration(self);
            }
            return;
        }
        if !valid_range(u0, u1, v0, v1) || !seam_exists(self, &seam) {
            return;
        }
        if self
            .calibration
            .peers
            .get(&peer)
            .is_some_and(|(known_session, known_seq)| {
                *known_session == session && seq <= *known_seq
            })
        {
            return;
        }
        let network_id = self
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .unwrap_or_default()
            .to_owned();
        if network_id != network {
            return;
        }
        let Some(local) = local_end(self, &seam) else {
            return;
        };
        let local_cursor =
            cursor.and_then(|cursor| mapped_cursor(&seam, peer, u0, u1, v0, v1, cursor));
        let (start, end) = if local.peer == seam.first.peer {
            (u0, u1)
        } else {
            (v0, v1)
        };
        let cue = VisualCue::calibration(
            0,
            local.output,
            local.side,
            VisualCalibration {
                start,
                end,
                cursor: local_cursor,
            },
        );
        visual::publish_calibration(self, cue);
        self.calibration.peers.insert(peer, (session, seq));
    }

    pub(super) async fn on_calibration_cursor(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    ) {
        let Some(preview) = self.calibration.local.clone() else {
            return;
        };
        let Some(local) = local_end(self, &preview.seam) else {
            return;
        };
        if local.output != output || local.side != side {
            return;
        }
        let Some(extent) = output_extent(self, local) else {
            return;
        };
        let cursor = position
            .and_then(|position| u16::try_from(position.max(0)).ok())
            .map(|position| {
                let extent = i32::from(extent.max(1));
                ((i32::from(position) * 1000) / extent).clamp(0, 1000) as u16
            })
            .unwrap_or(along.min(1000));
        if preview.cursor == Some(cursor) {
            return;
        }
        self.calibration.next_seq = self.calibration.next_seq.saturating_add(1);
        let seq = self.calibration.next_seq;
        self.calibration.local = Some(LocalPreview {
            seq,
            cursor: Some(cursor),
            ..preview.clone()
        });
        self.publish_calibration(&preview.seam);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session: preview.session,
                        seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: Some(cursor),
                        active: true,
                    },
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seam() -> SeamKey {
        SeamKey::new(
            SeamEnd {
                peer: PeerId([1; 16]),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: PeerId([2; 16]),
                output: 1,
                side: Side::Left,
            },
        )
    }

    #[test]
    fn normalized_ranges_are_monotonic_and_bounded() {
        assert!(valid_range(0, 1000, 100, 900));
        assert!(!valid_range(5, 5, 0, 1000));
        assert!(!valid_range(0, 1001, 0, 1000));
        assert!(!valid_range(0, 1000, 900, 100));
    }

    #[test]
    fn heartbeat_keeps_the_last_cursor_until_the_seam_or_session_changes() {
        let seam = seam();
        let current = LocalPreview {
            session: 7,
            seq: 3,
            seam: seam.clone(),
            u0: 0,
            u1: 1000,
            v0: 0,
            v1: 1000,
            cursor: Some(420),
        };
        assert_eq!(preview_cursor(Some(&current), 7, &seam, None), Some(420));
        assert_eq!(preview_cursor(Some(&current), 8, &seam, None), None);
        assert_eq!(
            preview_cursor(Some(&current), 7, &seam, Some(1200)),
            Some(1000)
        );
    }

    #[test]
    fn pointer_coordinates_normalize_and_clamp_to_the_output() {
        assert_eq!(normalized_cursor(0, 1000), (0, 0));
        assert_eq!(normalized_cursor(500, 1000), (500, 500));
        assert_eq!(normalized_cursor(999, 1000), (999, 999));
        assert_eq!(normalized_cursor(1000, 1000), (999, 999));
        assert_eq!(normalized_cursor(-4, 1000), (0, 0));
        assert_eq!(normalized_cursor(50, 0), (0, 0));
    }

    #[test]
    fn cursor_maps_across_both_seam_directions() {
        let seam = seam();
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 200, 800, 0, 1000, 500),
            Some(500)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.second.peer, 200, 800, 0, 1000, 500),
            Some(500)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 0, 1000, 200, 800, 0),
            Some(200)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 0, 1000, 200, 800, 1000),
            Some(800)
        );
        assert_eq!(
            mapped_cursor(&seam, PeerId([3; 16]), 0, 1000, 0, 1000, 500),
            None
        );
    }
}
