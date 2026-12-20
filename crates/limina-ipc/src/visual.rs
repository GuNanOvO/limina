//! Shared visual-positioning cues and pure geometry helpers.
//!
//! Platform renderers consume these cues without touching input routing.
//! Overlay windows/surfaces are deliberately passive: they are created only
//! for an active cue and never take focus or pointer input.

use limina_proto::Side;
use serde::{Deserialize, Serialize};

pub const VISUAL_EDGE_FLASH_MS: u32 = 350;
pub const VISUAL_CALIBRATION_MS: u32 = 1_000;
pub const VISUAL_RING_MS: u32 = 300;
pub const VISUAL_EDGE_THICKNESS: i32 = 6;
pub const VISUAL_RING_RADIUS: i32 = 28;
pub const VISUAL_RING_STROKE: i32 = 4;
/// Single accent cue colour shared by the desktop UI, Windows layered
/// surface, Wayland layer-shell, X11 overlay, and GNOME Shell. Rose stays
/// legible on both light and dark screen content.
pub const VISUAL_CUE_RED: u8 = 255;
pub const VISUAL_CUE_GREEN: u8 = 92;
pub const VISUAL_CUE_BLUE: u8 = 158;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualCueKind {
    EdgeFlash,
    Enter,
    IdentifyScreen,
    Calibration,
}

/// Persistent calibration overlay bounds, normalized 0..=1000 along the edge.
/// The renderer draws the accent range between `start` and `end`, a faint
/// protected zone outside it, and a laser line at `cursor` when present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualCalibration {
    /// Calibration draft session that produced this cue. Zero for passive
    /// renderer fixtures and older producers.
    #[serde(default)]
    pub session: u64,
    pub start: u16,
    pub end: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_start: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_end: Option<u16>,
}

impl VisualCalibration {
    pub fn valid(self) -> bool {
        self.start < self.end
            && self.end <= 1000
            && self.cursor.is_none_or(|cursor| cursor <= 1000)
            && match (self.peer_start, self.peer_end) {
                (Some(start), Some(end)) => start < end && end <= 1000,
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl VisualRect {
    pub fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0 && self.width <= 32_000 && self.height <= 32_000
    }
}

/// A one-shot visual cue carried by the status snapshot. `sequence` lets a
/// renderer ignore the same cue when a status poll repeats it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualCue {
    pub sequence: u64,
    pub kind: VisualCueKind,
    pub output: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<VisualCalibration>,
    pub duration_ms: u32,
}

impl VisualCue {
    pub fn edge_flash(sequence: u64, output: u16, side: Side) -> Self {
        Self {
            sequence,
            kind: VisualCueKind::EdgeFlash,
            output,
            side: Some(side),
            x: None,
            y: None,
            calibration: None,
            duration_ms: VISUAL_EDGE_FLASH_MS,
        }
    }

    pub fn enter(sequence: u64, output: u16, side: Side, x: i32, y: i32) -> Self {
        Self {
            sequence,
            kind: VisualCueKind::Enter,
            output,
            side: Some(side),
            x: Some(x),
            y: Some(y),
            calibration: None,
            duration_ms: VISUAL_RING_MS,
        }
    }

    pub fn identify_screen(sequence: u64, output: u16) -> Self {
        Self {
            sequence,
            kind: VisualCueKind::IdentifyScreen,
            output,
            side: None,
            x: None,
            y: None,
            calibration: None,
            duration_ms: VISUAL_EDGE_FLASH_MS,
        }
    }

    pub fn calibration(
        sequence: u64,
        output: u16,
        side: Side,
        calibration: VisualCalibration,
    ) -> Self {
        Self {
            sequence,
            kind: VisualCueKind::Calibration,
            output,
            side: Some(side),
            x: None,
            y: None,
            calibration: Some(calibration),
            duration_ms: VISUAL_CALIBRATION_MS,
        }
    }

    pub fn valid(&self) -> bool {
        (100..=1_000).contains(&self.duration_ms)
            && match self.kind {
                VisualCueKind::EdgeFlash => {
                    self.side.is_some() && self.x.is_none() && self.y.is_none()
                }
                VisualCueKind::Enter => self.side.is_some() && self.x.is_some() && self.y.is_some(),
                VisualCueKind::IdentifyScreen => {
                    self.side.is_none() && self.x.is_none() && self.y.is_none()
                }
                VisualCueKind::Calibration => {
                    self.side.is_some()
                        && self.x.is_none()
                        && self.y.is_none()
                        && self.calibration.is_some_and(VisualCalibration::valid)
                }
            }
    }
}

/// Convert a normalized edge coordinate (0..=1000) on `side` to output-local
/// coordinates. The target-side edge is the opposite side of the source.
pub fn edge_point(rect: VisualRect, side: Side, along: u16) -> (i32, i32) {
    let along = i32::from(along.min(1000));
    let x = rect.x + along * (rect.width.saturating_sub(1)).max(0) / 1000;
    let y = rect.y + along * (rect.height.saturating_sub(1)).max(0) / 1000;
    match side {
        Side::Left => (rect.x, y),
        Side::Right => (rect.x + rect.width.saturating_sub(1), y),
        Side::Top => (x, rect.y),
        Side::Bottom => (x, rect.y + rect.height.saturating_sub(1)),
    }
}

/// Thin band along one output edge, clipped to the output rectangle.
pub fn edge_flash_rect(rect: VisualRect, side: Side, thickness: i32) -> Option<VisualRect> {
    if !rect.is_valid() || thickness <= 0 {
        return None;
    }
    let thickness = thickness.min(rect.width.min(rect.height));
    Some(match side {
        Side::Left => VisualRect {
            x: rect.x,
            y: rect.y,
            width: thickness,
            height: rect.height,
        },
        Side::Right => VisualRect {
            x: rect.x + rect.width - thickness,
            y: rect.y,
            width: thickness,
            height: rect.height,
        },
        Side::Top => VisualRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: thickness,
        },
        Side::Bottom => VisualRect {
            x: rect.x,
            y: rect.y + rect.height - thickness,
            width: rect.width,
            height: thickness,
        },
    })
}

/// Opacity envelope for a cue: quick fade in, then a smooth fade out.
pub fn cue_alpha(elapsed_ms: u32, duration_ms: u32) -> f32 {
    if duration_ms == 0 || elapsed_ms >= duration_ms {
        return 0.0;
    }
    let t = elapsed_ms as f32 / duration_ms as f32;
    // Snap to full opacity quickly, hold it, then fade over the last 30% of
    // the cue. The previous monotonic decay peaked well below 1.0, which made
    // the six-pixel edge band hard to see against bright desktops.
    let fade_in = (t / 0.08).min(1.0);
    let fade_out = ((1.0 - t) / 0.30).min(1.0);
    (fade_in * fade_out).clamp(0.0, 1.0)
}

/// Expanding ring radius from the entry point; `phase` is 0..=1 over the cue.
pub fn ring_radius(phase: f32) -> i32 {
    let phase = phase.clamp(0.0, 1.0);
    (VISUAL_RING_RADIUS as f32 * (0.55 + 0.65 * phase)).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_geometry_and_identify_cues_are_valid() {
        let rect = VisualRect {
            x: 10,
            y: 20,
            width: 1920,
            height: 1080,
        };
        assert_eq!(edge_point(rect, Side::Right, 500), (1929, 559));
        assert_eq!(
            edge_flash_rect(rect, Side::Bottom, VISUAL_EDGE_THICKNESS),
            Some(VisualRect {
                x: 10,
                y: 1094,
                width: 1920,
                height: 6
            })
        );
        let edge = VisualCue::edge_flash(1, 0, Side::Left);
        let enter = VisualCue::enter(2, 0, Side::Right, 100, 200);
        let identify = VisualCue::identify_screen(3, 0);
        assert!(edge.valid());
        assert!(enter.valid());
        assert!(identify.valid());
        assert_eq!(identify.kind, VisualCueKind::IdentifyScreen);
        assert!(VisualCue::edge_flash(4, 0, Side::Left).valid());
    }

    #[test]
    fn cue_colour_is_the_single_high_recognition_accent() {
        assert_eq!(
            (VISUAL_CUE_RED, VISUAL_CUE_GREEN, VISUAL_CUE_BLUE),
            (255, 92, 158)
        );
    }

    #[test]
    fn cue_serialization_and_field_shape_validation() {
        let cue = VisualCue::identify_screen(7, 2);
        let json = serde_json::to_string(&cue).expect("encode cue");
        assert!(json.contains("\"kind\":\"identify_screen\""), "{json}");
        assert_eq!(
            serde_json::from_str::<VisualCue>(&json).expect("decode cue"),
            cue
        );

        let mut edge = VisualCue::edge_flash(1, 0, Side::Left);
        edge.duration_ms = 50;
        assert!(!edge.valid());
        edge.duration_ms = 350;
        edge.x = Some(1);
        assert!(!edge.valid());

        let mut enter = VisualCue::enter(2, 0, Side::Right, 10, 20);
        enter.y = None;
        assert!(!enter.valid());
        let mut identify = VisualCue::identify_screen(3, 0);
        identify.side = Some(Side::Top);
        assert!(!identify.valid());
    }

    #[test]
    fn calibration_cues_require_ordered_normalized_ranges() {
        let cue = VisualCue::calibration(
            1,
            2,
            Side::Right,
            VisualCalibration {
                session: 1,
                start: 120,
                end: 880,
                cursor: Some(500),
                peer_start: None,
                peer_end: None,
            },
        );
        assert!(cue.valid());
        let json = serde_json::to_string(&cue).expect("serialize");
        assert!(json.contains("\"calibration\""));
        let mut invalid = cue.clone();
        invalid.calibration = Some(VisualCalibration {
            session: 1,
            start: 900,
            end: 100,
            cursor: None,
            peer_start: None,
            peer_end: None,
        });
        assert!(!invalid.valid());
        invalid.calibration = Some(VisualCalibration {
            session: 1,
            start: 100,
            end: 900,
            cursor: Some(1001),
            peer_start: None,
            peer_end: None,
        });
        assert!(!invalid.valid());
    }

    #[test]
    fn cue_motion_envelopes_are_bounded_and_end_clean() {
        assert_eq!(cue_alpha(0, 350), 0.0);
        assert_eq!(cue_alpha(40, 350), 1.0);
        assert!(cue_alpha(300, 350) < 0.5);
        assert_eq!(cue_alpha(350, 350), 0.0);
        assert!(ring_radius(0.0) < ring_radius(1.0));
        assert_eq!(ring_radius(0.0), 15);
        assert_eq!(ring_radius(1.0), 34);
        assert_eq!(cue_alpha(500, 0), 0.0);
    }
}
