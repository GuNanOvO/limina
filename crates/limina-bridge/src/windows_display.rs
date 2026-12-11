#![allow(dead_code)]
//! Platform-neutral Windows display geometry and mouse-key policy.
//! Win32 enumeration wraps these helpers in `windows.rs`; keeping the math
//! here lets Linux CI exercise seam suppression, DPI conversion, and absolute
//! coordinate normalization without a Windows host.

/// One logical monitor rectangle as reported by Win32 plus its effective DPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u16,
}

/// Outer-edge hit in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEdge {
    pub output: u16,
    pub side: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Sort monitors into the stable output-id order used by every Limina bridge.
pub fn sort_monitors(monitors: &mut [DisplayMonitor]) {
    monitors.sort_by(|a, b| (a.x, a.y, &a.name).cmp(&(b.x, b.y, &b.name)));
}

impl DisplayMonitor {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

fn monitor_at(monitors: &[DisplayMonitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|monitor| {
        x >= monitor.x && x < monitor.right() && y >= monitor.y && y < monitor.bottom()
    })
}

fn on_side(monitor: &DisplayMonitor, side: &str, x: i32, y: i32, tolerance: i32) -> bool {
    match side {
        "left" => x <= monitor.x + tolerance,
        "right" => x >= monitor.right() - 1 - tolerance,
        "top" => y <= monitor.y + tolerance,
        "bottom" => y >= monitor.bottom() - 1 - tolerance,
        _ => false,
    }
}

fn has_neighbour(
    monitors: &[DisplayMonitor],
    index: usize,
    side: &str,
    x: i32,
    y: i32,
    tolerance: i32,
) -> bool {
    let monitor = &monitors[index];
    monitors.iter().enumerate().any(|(other_index, other)| {
        if other_index == index {
            return false;
        }
        match side {
            "left" => {
                (other.right() - monitor.x).abs() <= tolerance
                    && y >= other.y - tolerance
                    && y <= other.bottom() + tolerance
            }
            "right" => {
                (other.x - monitor.right()).abs() <= tolerance
                    && y >= other.y - tolerance
                    && y <= other.bottom() + tolerance
            }
            "top" => {
                (other.bottom() - monitor.y).abs() <= tolerance
                    && x >= other.x - tolerance
                    && x <= other.right() + tolerance
            }
            "bottom" => {
                (other.y - monitor.bottom()).abs() <= tolerance
                    && x >= other.x - tolerance
                    && x <= other.right() + tolerance
            }
            _ => false,
        }
    })
}

/// Find an outer edge, suppressing seams shared with another monitor.
pub fn edge_at(monitors: &[DisplayMonitor], x: i32, y: i32, tolerance: i32) -> Option<DisplayEdge> {
    let index = monitor_at(monitors, x, y)?;
    let monitor = &monitors[index];
    for side in ["left", "right", "top", "bottom"] {
        if !on_side(monitor, side, x, y, tolerance)
            || has_neighbour(monitors, index, side, x, y, tolerance)
        {
            continue;
        }
        return Some(DisplayEdge {
            output: u16::try_from(index).ok()?,
            side,
            x: x - monitor.x,
            y: y - monitor.y,
            width: monitor.width,
            height: monitor.height,
        });
    }
    None
}

/// Convert an effective DPI to the protocol's thousandths scale.
pub fn dpi_to_scale_milli(dpi: u32) -> u16 {
    if dpi == 0 {
        return 1000;
    }
    (dpi.saturating_mul(1000) / 96).clamp(1, u16::MAX as u32) as u16
}

/// Normalize a virtual-desktop point for `MOUSEEVENTF_ABSOLUTE`.
pub fn absolute_normalized(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(u16, u16)> {
    if right - left <= 1 || bottom - top <= 1 {
        return None;
    }
    let width = i64::from(right) - i64::from(left);
    let height = i64::from(bottom) - i64::from(top);
    let nx = (i64::from(x.clamp(left, right - 1)) - i64::from(left)) * 65_535 / (width - 1);
    let ny = (i64::from(y.clamp(top, bottom - 1)) - i64::from(top)) * 65_535 / (height - 1);
    Some((nx.clamp(0, 65_535) as u16, ny.clamp(0, 65_535) as u16))
}

/// Windows only renders a pointer when it believes a mouse exists.
pub fn needs_mouse_keys(mouse_present: bool) -> bool {
    !mouse_present
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> DisplayMonitor {
        DisplayMonitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            scale_milli: 1000,
        }
    }

    #[test]
    fn outer_edges_are_relative_and_seams_are_suppressed() {
        let mut monitors = vec![
            monitor("L", 0, 0, 1920, 1080),
            monitor("R", 1920, 0, 1920, 1080),
        ];
        sort_monitors(&mut monitors);
        assert_eq!(edge_at(&monitors, 0, 500, 1).unwrap().side, "left");
        assert_eq!(edge_at(&monitors, 3839, 500, 1).unwrap().side, "right");
        assert!(edge_at(&monitors, 1919, 500, 1).is_none());
        assert!(edge_at(&monitors, 1920, 500, 1).is_none());
        assert!(edge_at(&monitors, 500, 500, 1).is_none());
    }

    #[test]
    fn dpi_and_absolute_coordinates_are_bounded() {
        assert_eq!(dpi_to_scale_milli(96), 1000);
        assert_eq!(dpi_to_scale_milli(192), 2000);
        assert_eq!(dpi_to_scale_milli(0), 1000);
        assert_eq!(
            absolute_normalized(-100, -100, 0, 0, 1920, 1080),
            Some((0, 0))
        );
        assert_eq!(
            absolute_normalized(5000, 5000, 0, 0, 1920, 1080),
            Some((65_535, 65_535))
        );
        assert_eq!(absolute_normalized(0, 0, 10, 10, 10, 10), None);
    }

    #[test]
    fn mouse_keys_are_needed_only_without_a_pointer_device() {
        assert!(!needs_mouse_keys(true));
        assert!(needs_mouse_keys(false));
    }
}
