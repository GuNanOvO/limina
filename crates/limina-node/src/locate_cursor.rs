//! Pure target cursor-point resolution for peer cursor-locate requests.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use limina_proto::{OutputAnnounce, PeerId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorPoint {
    pub(crate) output: u16,
    pub(crate) x: i32,
    pub(crate) y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocateDestination {
    Peer(PeerId),
    Local,
    Skip,
}

/// Neutral default cursor point when no usable output is known.
const NEUTRAL_FALLBACK: CursorPoint = CursorPoint {
    output: 0,
    x: 960,
    y: 540,
};

pub(crate) fn resolve_point(
    outputs: &[OutputAnnounce],
    queried_global: Option<(i32, i32)>,
    last: Option<CursorPoint>,
) -> CursorPoint {
    if outputs.is_empty() {
        return NEUTRAL_FALLBACK;
    }
    if let Some((global_x, global_y)) = queried_global
        && let Some(output) = outputs
            .iter()
            .find(|output| contains(output, global_x, global_y))
    {
        return local_point(output, global_x, global_y);
    }
    if let Some(last) = last
        && outputs.iter().any(|output| {
            output.id == last.output
                && output.width > 0
                && output.height > 0
                && i32::from(output.width) > last.x
                && i32::from(output.height) > last.y
                && last.x >= 0
                && last.y >= 0
        })
    {
        return last;
    }
    primary_output(outputs)
        .map(center_point)
        .unwrap_or(NEUTRAL_FALLBACK)
}

pub(crate) fn destination_for(
    active_network: bool,
    connected: bool,
    outbound_active: Option<PeerId>,
    focus_local: bool,
    pending_lease: bool,
) -> LocateDestination {
    if active_network
        && connected
        && let Some(peer) = outbound_active
    {
        LocateDestination::Peer(peer)
    } else if focus_local && !pending_lease {
        LocateDestination::Local
    } else {
        LocateDestination::Skip
    }
}

fn contains(output: &OutputAnnounce, global_x: i32, global_y: i32) -> bool {
    if output.width == 0 || output.height == 0 {
        return false;
    }
    let left = i64::from(output.x);
    let top = i64::from(output.y);
    let right = left + i64::from(output.width);
    let bottom = top + i64::from(output.height);
    let x = i64::from(global_x);
    let y = i64::from(global_y);
    x >= left && x < right && y >= top && y < bottom
}

fn local_point(output: &OutputAnnounce, global_x: i32, global_y: i32) -> CursorPoint {
    let width = i64::from(output.width);
    let height = i64::from(output.height);
    let local_x = (i64::from(global_x) - i64::from(output.x)).clamp(0, width.saturating_sub(1));
    let local_y = (i64::from(global_y) - i64::from(output.y)).clamp(0, height.saturating_sub(1));
    CursorPoint {
        output: output.id,
        x: i32::try_from(local_x).unwrap_or(0),
        y: i32::try_from(local_y).unwrap_or(0),
    }
}

fn center_point(output: &OutputAnnounce) -> CursorPoint {
    let max_x = i32::from(output.width).saturating_sub(1);
    let max_y = i32::from(output.height).saturating_sub(1);
    CursorPoint {
        output: output.id,
        x: (i32::from(output.width) / 2).clamp(0, max_x),
        y: (i32::from(output.height) / 2).clamp(0, max_y),
    }
}

fn primary_output(outputs: &[OutputAnnounce]) -> Option<&OutputAnnounce> {
    let valid = || {
        outputs
            .iter()
            .filter(|output| output.width > 0 && output.height > 0)
    };
    valid()
        .filter(|output| contains(output, 0, 0))
        .min_by_key(|output| output.id)
        .or_else(|| valid().min_by_key(|output| output.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(id: u16, x: i32, y: i32, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    #[test]
    fn queried_global_maps_inside_output_rect() {
        let outputs = [output(7, 100, 200, 800, 600)];
        assert_eq!(
            resolve_point(&outputs, Some((100, 200)), None),
            CursorPoint {
                output: 7,
                x: 0,
                y: 0,
            }
        );
        assert_eq!(
            resolve_point(&outputs, Some((899, 799)), None),
            CursorPoint {
                output: 7,
                x: 799,
                y: 599,
            }
        );
        assert_eq!(
            resolve_point(&outputs, Some((450, 500)), None),
            CursorPoint {
                output: 7,
                x: 350,
                y: 300,
            }
        );
    }

    #[test]
    fn multi_output_global_coords_select_containing_output() {
        let outputs = [output(2, 0, 0, 1920, 1080), output(3, 1920, 0, 2560, 1440)];
        assert_eq!(
            resolve_point(&outputs, Some((2020, 50)), None),
            CursorPoint {
                output: 3,
                x: 100,
                y: 50,
            }
        );
        assert_eq!(
            resolve_point(&outputs, Some((100, 500)), None),
            CursorPoint {
                output: 2,
                x: 100,
                y: 500,
            }
        );
    }

    #[test]
    fn outside_query_keeps_valid_last_point() {
        let outputs = [output(7, 100, 200, 800, 600)];
        let last = CursorPoint {
            output: 7,
            x: 42,
            y: 99,
        };
        assert_eq!(
            resolve_point(&outputs, Some((5000, 5000)), Some(last)),
            last
        );
        assert_eq!(resolve_point(&outputs, None, Some(last)), last);
    }

    #[test]
    fn invalid_last_falls_back_to_primary_center() {
        let outputs = [output(9, 100, 100, 800, 600)];
        let missing_output = CursorPoint {
            output: 99,
            x: 10,
            y: 10,
        };
        let out_of_bounds = CursorPoint {
            output: 9,
            x: 800,
            y: 10,
        };
        let negative = CursorPoint {
            output: 9,
            x: -1,
            y: 10,
        };
        let expected = CursorPoint {
            output: 9,
            x: 400,
            y: 300,
        };
        assert_eq!(
            resolve_point(&outputs, Some((0, 0)), Some(missing_output)),
            expected
        );
        assert_eq!(
            resolve_point(&outputs, Some((0, 0)), Some(out_of_bounds)),
            expected
        );
        assert_eq!(
            resolve_point(&outputs, Some((0, 0)), Some(negative)),
            expected
        );
    }

    #[test]
    fn primary_output_prefers_origin_then_lowest_id() {
        let outputs = [output(1, 1920, 0, 1920, 1080), output(8, 0, 0, 800, 600)];
        assert_eq!(
            resolve_point(&outputs, None, None),
            CursorPoint {
                output: 8,
                x: 400,
                y: 300,
            }
        );
        let no_origin = [output(9, 1920, 0, 800, 600), output(4, 100, 0, 800, 600)];
        assert_eq!(
            resolve_point(&no_origin, None, None),
            CursorPoint {
                output: 4,
                x: 400,
                y: 300,
            }
        );
    }

    #[test]
    fn empty_or_unusable_outputs_use_neutral_fallback() {
        assert_eq!(
            resolve_point(&[], Some((10, 20)), None),
            CursorPoint {
                output: 0,
                x: 960,
                y: 540,
            }
        );
        assert_eq!(
            resolve_point(
                &[],
                None,
                Some(CursorPoint {
                    output: 1,
                    x: 2,
                    y: 3,
                })
            ),
            CursorPoint {
                output: 0,
                x: 960,
                y: 540,
            }
        );
        assert_eq!(
            resolve_point(&[output(1, 0, 0, 0, 0)], None, None),
            CursorPoint {
                output: 0,
                x: 960,
                y: 540,
            }
        );
    }

    #[test]
    fn negative_output_coordinates_map_and_clamp_safely() {
        let outputs = [output(3, -1920, -1080, 1920, 1080)];
        assert_eq!(
            resolve_point(&outputs, Some((-1920, -1080)), None),
            CursorPoint {
                output: 3,
                x: 0,
                y: 0,
            }
        );
        assert_eq!(
            resolve_point(&outputs, Some((-100, -50)), None),
            CursorPoint {
                output: 3,
                x: 1820,
                y: 1030,
            }
        );
        assert_eq!(
            resolve_point(&outputs, Some((-5000, -5000)), None),
            CursorPoint {
                output: 3,
                x: 960,
                y: 540,
            }
        );
        let single_pixel = [output(5, 100, 100, 1, 1)];
        assert_eq!(
            resolve_point(&single_pixel, Some((100, 100)), None),
            CursorPoint {
                output: 5,
                x: 0,
                y: 0,
            }
        );
    }

    #[test]
    fn destination_rules_cover_all_permutations() {
        let peer = PeerId([0x33; 16]);
        for active in [false, true] {
            for connected in [false, true] {
                for outbound in [None, Some(peer)] {
                    for focus_local in [false, true] {
                        for pending_lease in [false, true] {
                            let expected = if active && connected {
                                match outbound {
                                    Some(peer) => LocateDestination::Peer(peer),
                                    None if focus_local && !pending_lease => {
                                        LocateDestination::Local
                                    }
                                    None => LocateDestination::Skip,
                                }
                            } else if focus_local && !pending_lease {
                                LocateDestination::Local
                            } else {
                                LocateDestination::Skip
                            };
                            assert_eq!(
                                destination_for(
                                    active,
                                    connected,
                                    outbound,
                                    focus_local,
                                    pending_lease
                                ),
                                expected
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(
            destination_for(true, true, Some(peer), true, true),
            LocateDestination::Peer(peer)
        );
        assert_eq!(
            destination_for(false, true, Some(peer), true, false),
            LocateDestination::Local
        );
        assert_eq!(
            destination_for(true, true, None, true, true),
            LocateDestination::Skip
        );
    }
}
