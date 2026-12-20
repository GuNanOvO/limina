//! Shared mixed-DPI monitor geometry.
//!
//! Windows reports physical pixel rectangles for `EnumDisplayMonitors`, while
//! the mesh carries logical canvas rectangles. Origins are propagated across
//! physical touching seams using each monitor's own scale, matching
//! `limina-input`'s output announcements and the agent's overlay placement.

use std::collections::VecDeque;

use crate::physical_to_logical;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PhysicalMonitor {
    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }
}

impl LogicalMonitor {
    pub fn physical_size(self) -> (i32, i32) {
        (self.width, self.height)
    }
}

fn effective_scale_milli(scale_milli: u16) -> u16 {
    if scale_milli == 0 { 1000 } else { scale_milli }
}

fn uniform_effective_scale(monitors: &[PhysicalMonitor]) -> Option<u16> {
    let first = effective_scale_milli(monitors.first()?.scale_milli);
    monitors
        .iter()
        .all(|monitor| effective_scale_milli(monitor.scale_milli) == first)
        .then_some(first)
}

fn spans_overlap(a_start: i32, a_end: i32, b_start: i32, b_end: i32) -> bool {
    a_start.max(b_start) < a_end.min(b_end)
}

pub fn logical_monitors(monitors: &[PhysicalMonitor]) -> Vec<LogicalMonitor> {
    let logical_widths: Vec<i32> = monitors
        .iter()
        .map(|monitor| physical_to_logical(monitor.width, monitor.scale_milli))
        .collect();
    let logical_heights: Vec<i32> = monitors
        .iter()
        .map(|monitor| physical_to_logical(monitor.height, monitor.scale_milli))
        .collect();
    let origins = match uniform_effective_scale(monitors) {
        Some(scale) => monitors
            .iter()
            .map(|monitor| {
                (
                    physical_to_logical(monitor.x, scale),
                    physical_to_logical(monitor.y, scale),
                )
            })
            .collect::<Vec<_>>(),
        None => mixed_logical_origins(monitors, &logical_widths, &logical_heights),
    };
    monitors
        .iter()
        .enumerate()
        .map(|(index, _)| LogicalMonitor {
            x: origins[index].0,
            y: origins[index].1,
            width: logical_widths[index],
            height: logical_heights[index],
        })
        .collect()
}

fn mixed_logical_origins(
    monitors: &[PhysicalMonitor],
    logical_widths: &[i32],
    logical_heights: &[i32],
) -> Vec<(i32, i32)> {
    let count = monitors.len();
    if count == 0 {
        return Vec::new();
    }
    let primary = monitors
        .iter()
        .position(|monitor| {
            monitor.x <= 0 && 0 < monitor.right() && monitor.y <= 0 && 0 < monitor.bottom()
        })
        .or_else(|| {
            monitors
                .iter()
                .position(|monitor| monitor.x == 0 && monitor.y == 0)
        })
        .unwrap_or(0);
    let mut lx: Vec<Option<i32>> = vec![None; count];
    let mut ly: Vec<Option<i32>> = vec![None; count];
    let mut component_seen = vec![false; count];
    let mut roots = Vec::with_capacity(count);
    roots.push(primary);
    roots.extend((0..count).filter(|&index| index != primary));
    for root in roots {
        if component_seen[root] {
            continue;
        }
        let root_monitor = monitors[root];
        lx[root] = Some(physical_to_logical(
            root_monitor.x,
            root_monitor.scale_milli,
        ));
        ly[root] = Some(physical_to_logical(
            root_monitor.y,
            root_monitor.scale_milli,
        ));
        component_seen[root] = true;
        let mut queue = VecDeque::from([root]);
        while let Some(index) = queue.pop_front() {
            let monitor = monitors[index];
            for other in 0..count {
                if other == index {
                    continue;
                }
                let neighbour = monitors[other];
                let mut placed = false;
                let vertical_overlap =
                    spans_overlap(monitor.y, monitor.bottom(), neighbour.y, neighbour.bottom());
                if vertical_overlap {
                    if monitor.right() == neighbour.x {
                        if let Some(x) = lx[index]
                            && lx[other].is_none()
                        {
                            lx[other] = Some(x + logical_widths[index]);
                            placed = true;
                        }
                    } else if neighbour.right() == monitor.x
                        && let Some(x) = lx[index]
                        && lx[other].is_none()
                    {
                        lx[other] = Some(x - logical_widths[other]);
                        placed = true;
                    }
                }
                let horizontal_overlap =
                    spans_overlap(monitor.x, monitor.right(), neighbour.x, neighbour.right());
                if horizontal_overlap {
                    if monitor.bottom() == neighbour.y {
                        if let Some(y) = ly[index]
                            && ly[other].is_none()
                        {
                            ly[other] = Some(y + logical_heights[index]);
                            placed = true;
                        }
                    } else if neighbour.bottom() == monitor.y
                        && let Some(y) = ly[index]
                        && ly[other].is_none()
                    {
                        ly[other] = Some(y - logical_heights[other]);
                        placed = true;
                    }
                }
                if placed {
                    component_seen[other] = true;
                    queue.push_back(other);
                }
            }
        }
    }
    for _ in 0..count {
        let mut changed = false;
        for index in 0..count {
            if lx[index].is_none()
                && let Some(x) = aligned_x_origin(monitors, index, &lx, logical_widths)
            {
                lx[index] = Some(x);
                changed = true;
            }
            if ly[index].is_none()
                && let Some(y) = aligned_y_origin(monitors, index, &ly, logical_heights)
            {
                ly[index] = Some(y);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    (0..count)
        .map(|index| {
            let monitor = monitors[index];
            (
                lx[index].unwrap_or_else(|| physical_to_logical(monitor.x, monitor.scale_milli)),
                ly[index].unwrap_or_else(|| physical_to_logical(monitor.y, monitor.scale_milli)),
            )
        })
        .collect()
}

fn aligned_x_origin(
    monitors: &[PhysicalMonitor],
    index: usize,
    placed: &[Option<i32>],
    logical_widths: &[i32],
) -> Option<i32> {
    let monitor = monitors[index];
    let mut relative = None;
    for (other_index, other_x) in placed.iter().enumerate() {
        if other_index == index {
            continue;
        }
        let Some(other_x) = *other_x else {
            continue;
        };
        let other = monitors[other_index];
        if monitor.x == other.x {
            return Some(other_x);
        }
        if monitor.right() == other.right() {
            return Some(other_x + logical_widths[other_index] - logical_widths[index]);
        }
        if 2 * i64::from(monitor.x) + i64::from(monitor.width)
            == 2 * i64::from(other.x) + i64::from(other.width)
        {
            return Some(other_x + (logical_widths[other_index] - logical_widths[index]) / 2);
        }
        if relative.is_none()
            && spans_overlap(monitor.x, monitor.right(), other.x, other.right())
            && (spans_overlap(monitor.y, monitor.bottom(), other.y, other.bottom())
                || monitor.bottom() == other.y
                || other.bottom() == monitor.y)
        {
            relative = Some(other_x + physical_to_logical(monitor.x - other.x, other.scale_milli));
        }
    }
    relative
}

fn aligned_y_origin(
    monitors: &[PhysicalMonitor],
    index: usize,
    placed: &[Option<i32>],
    logical_heights: &[i32],
) -> Option<i32> {
    let monitor = monitors[index];
    let mut relative = None;
    for (other_index, other_y) in placed.iter().enumerate() {
        if other_index == index {
            continue;
        }
        let Some(other_y) = *other_y else {
            continue;
        };
        let other = monitors[other_index];
        if monitor.y == other.y {
            return Some(other_y);
        }
        if monitor.bottom() == other.bottom() {
            return Some(other_y + logical_heights[other_index] - logical_heights[index]);
        }
        if 2 * i64::from(monitor.y) + i64::from(monitor.height)
            == 2 * i64::from(other.y) + i64::from(other.height)
        {
            return Some(other_y + (logical_heights[other_index] - logical_heights[index]) / 2);
        }
        if relative.is_none()
            && spans_overlap(monitor.y, monitor.bottom(), other.y, other.bottom())
            && (spans_overlap(monitor.x, monitor.right(), other.x, other.right())
                || monitor.right() == other.x
                || other.right() == monitor.x)
        {
            relative = Some(other_y + physical_to_logical(monitor.y - other.y, other.scale_milli));
        }
    }
    relative
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_dpi_neighbours_inherit_seam_origins() {
        let monitors = [
            PhysicalMonitor {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                scale_milli: 1500,
            },
            PhysicalMonitor {
                x: 3840,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
            },
            PhysicalMonitor {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 2000,
            },
        ];
        let logical = logical_monitors(&monitors);
        assert_eq!(
            logical,
            vec![
                LogicalMonitor {
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                },
                LogicalMonitor {
                    x: 2560,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                LogicalMonitor {
                    x: -960,
                    y: 0,
                    width: 960,
                    height: 540,
                },
            ]
        );
    }
}
