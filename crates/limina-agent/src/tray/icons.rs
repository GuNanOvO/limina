//! Tray and window icon pixels generated from the committed multi-size ICO.

use std::sync::LazyLock;

use crate::model::TrayIconState;

pub(crate) const ICON_SIZE: usize = 32;

const BASE_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray_icon_32.rgba"));
const WINDOW_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/window_icon_64.rgba"));

static VARIANTS: LazyLock<[Vec<u8>; 3]> = LazyLock::new(|| {
    assert_eq!(
        BASE_RGBA.len(),
        ICON_SIZE * ICON_SIZE * 4,
        "extracted tray icon has an unexpected size"
    );
    [
        BASE_RGBA.to_vec(),
        faded_gray(BASE_RGBA),
        with_alert_dot(BASE_RGBA),
    ]
});

static ATTENTION_VARIANTS: LazyLock<[Vec<u8>; 3]> = LazyLock::new(|| {
    let base = &*VARIANTS;
    [
        with_attention_dot(&base[0]),
        with_attention_dot(&base[1]),
        with_attention_dot(&base[2]),
    ]
});

/// Return the 32x32 RGBA pixels for one tray visual state.
pub(crate) fn rgba(state: TrayIconState) -> &'static [u8] {
    &VARIANTS[state.index()]
}

pub(crate) fn rgba_with_attention(state: TrayIconState, attention: bool) -> &'static [u8] {
    if attention {
        &ATTENTION_VARIANTS[state.index()]
    } else {
        rgba(state)
    }
}

/// Return ARGB bytes in network byte order for a Linux StatusNotifierItem.
#[cfg(unix)]
pub(crate) fn ksni_pixmap(state: TrayIconState, attention: bool) -> ksni::Icon {
    let source = rgba_with_attention(state, attention);
    let mut data = Vec::with_capacity(source.len());
    for pixel in source.as_chunks::<4>().0 {
        data.extend_from_slice(&[pixel[3], pixel[0], pixel[1], pixel[2]]);
    }
    ksni::Icon {
        width: ICON_SIZE as i32,
        height: ICON_SIZE as i32,
        data,
    }
}

/// Build the 64x64 window icon used for taskbar and Alt+Tab identity.
pub(crate) fn window_icon() -> egui::IconData {
    assert_eq!(
        WINDOW_RGBA.len(),
        64 * 64 * 4,
        "window icon has an unexpected size"
    );
    egui::IconData {
        rgba: WINDOW_RGBA.to_vec(),
        width: 64,
        height: 64,
    }
}

fn faded_gray(source: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(source.len());
    for pixel in source.as_chunks::<4>().0 {
        let alpha = pixel[3];
        if alpha == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let lum = (30u16 * u16::from(pixel[0])
            + 59u16 * u16::from(pixel[1])
            + 11u16 * u16::from(pixel[2]))
            / 100;
        let gray = (lum + 35).min(210) as u8;
        let faded_alpha = (u16::from(alpha) * 150 / 255) as u8;
        out.extend_from_slice(&[gray, gray, gray, faded_alpha]);
    }
    out
}

fn with_attention_dot(source: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(source.len());
    for pixel in source.as_chunks::<4>().0 {
        out.extend_from_slice(pixel);
    }
    const CENTER_X: f32 = 25.0;
    const CENTER_Y: f32 = 25.0;
    const OUTER_RADIUS: f32 = 6.4;
    const INNER_RADIUS: f32 = 4.9;
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let dx = x as f32 + 0.5 - CENTER_X;
            let dy = y as f32 + 0.5 - CENTER_Y;
            let distance = (dx * dx + dy * dy).sqrt();
            let index = (y * ICON_SIZE + x) * 4;
            let mut dst = [
                out[index] as f32,
                out[index + 1] as f32,
                out[index + 2] as f32,
                out[index + 3] as f32 / 255.0,
            ];
            let outer = (OUTER_RADIUS - distance).clamp(0.0, 1.0);
            let inner = (INNER_RADIUS - distance).clamp(0.0, 1.0);
            if outer > 0.0 {
                blend_over(&mut dst, [255.0, 255.0, 255.0], outer);
            }
            if inner > 0.0 {
                blend_over(&mut dst, [199.0, 90.0, 107.0], inner);
            }
            out[index] = dst[0].round().clamp(0.0, 255.0) as u8;
            out[index + 1] = dst[1].round().clamp(0.0, 255.0) as u8;
            out[index + 2] = dst[2].round().clamp(0.0, 255.0) as u8;
            out[index + 3] = (dst[3] * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn with_alert_dot(source: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(source.len());
    for pixel in source.as_chunks::<4>().0 {
        let faded = u16::from(pixel[3]) * 205 / 255;
        out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], faded as u8]);
    }
    const CENTER_X: f32 = 24.5;
    const CENTER_Y: f32 = 7.0;
    const OUTER_RADIUS: f32 = 6.2;
    const INNER_RADIUS: f32 = 4.7;
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let dx = x as f32 + 0.5 - CENTER_X;
            let dy = y as f32 + 0.5 - CENTER_Y;
            let distance = (dx * dx + dy * dy).sqrt();
            let index = (y * ICON_SIZE + x) * 4;
            let mut dst = [
                out[index] as f32,
                out[index + 1] as f32,
                out[index + 2] as f32,
                out[index + 3] as f32 / 255.0,
            ];
            let outer = (OUTER_RADIUS - distance).clamp(0.0, 1.0);
            let inner = (INNER_RADIUS - distance).clamp(0.0, 1.0);
            if outer > 0.0 {
                blend_over(&mut dst, [255.0, 255.0, 255.0], outer);
            }
            if inner > 0.0 {
                blend_over(&mut dst, [229.0, 72.0, 77.0], inner);
            }
            out[index] = dst[0].round().clamp(0.0, 255.0) as u8;
            out[index + 1] = dst[1].round().clamp(0.0, 255.0) as u8;
            out[index + 2] = dst[2].round().clamp(0.0, 255.0) as u8;
            out[index + 3] = (dst[3] * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn blend_over(dst: &mut [f32; 4], src: [f32; 3], coverage: f32) {
    let source_alpha = coverage.clamp(0.0, 1.0);
    let destination_alpha = dst[3];
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if out_alpha <= f32::EPSILON {
        *dst = [0.0; 4];
        return;
    }
    for channel in 0..3 {
        dst[channel] = (src[channel] * source_alpha
            + dst[channel] * destination_alpha * (1.0 - source_alpha))
            / out_alpha;
    }
    dst[3] = out_alpha;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Model, TrayIconState, tray_icon_state};

    #[test]
    fn tray_variants_have_distinct_visual_roles() {
        let sharing = rgba(TrayIconState::Sharing);
        let paused = rgba(TrayIconState::Paused);
        let offline = rgba(TrayIconState::Offline);
        assert_eq!(sharing.len(), ICON_SIZE * ICON_SIZE * 4);
        assert_eq!(paused.len(), sharing.len());
        assert_eq!(offline.len(), sharing.len());

        let sharing_pink = share_color_count(sharing, [199, 90, 107], 32);
        assert!(sharing_pink > 100, "sharing icon lost its pink frame");
        let paused_pink = share_color_count(paused, [199, 90, 107], 32);
        assert!(
            paused_pink < sharing_pink / 4,
            "paused icon is not faded gray"
        );
        let offline_red = share_color_count(offline, [229, 72, 77], 35);
        assert!(offline_red > 5, "offline icon is missing its alert dot");
        let offline_white = color_count(offline, |r, g, b, a| {
            a >= 180 && r >= 220 && g >= 220 && b >= 220
        });
        assert!(
            offline_white > 2,
            "offline icon alert dot needs its white ring"
        );
    }

    #[test]
    fn attention_badge_changes_the_bottom_right_pixels() {
        let base = rgba(TrayIconState::Sharing);
        let badged = rgba_with_attention(TrayIconState::Sharing, true);
        assert_eq!(base.len(), badged.len());
        assert_ne!(base, badged);
        let index = (25 * ICON_SIZE + 25) * 4;
        assert_ne!(&base[index..index + 4], &badged[index..index + 4]);
        assert_eq!(rgba_with_attention(TrayIconState::Sharing, false), base);
    }

    #[test]
    fn tray_icon_state_tracks_online_paused_and_blocked_conditions() {
        let mut model = Model::default();
        assert_eq!(tray_icon_state(&model), TrayIconState::Offline);
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.capture = "on".to_owned();
        model.server.status.presence = "active".to_owned();
        assert_eq!(tray_icon_state(&model), TrayIconState::Sharing);
        model.server.status.capture = "off".to_owned();
        assert_eq!(tray_icon_state(&model), TrayIconState::Paused);
        model.server.status.capture = "on".to_owned();
        model.server.status.presence = "away".to_owned();
        assert_eq!(tray_icon_state(&model), TrayIconState::Paused);
        model.server.status.presence = "active".to_owned();
        model.server.status.session = "blocked".to_owned();
        assert_eq!(tray_icon_state(&model), TrayIconState::Offline);
        model.server.status.session = "allowed".to_owned();
        model.link_error = Some("offline".to_owned());
        assert_eq!(tray_icon_state(&model), TrayIconState::Offline);
    }

    #[test]
    fn window_icon_uses_the_rendered_64px_bitmap() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        let pink = color_count(&icon.rgba, |r, g, b, a| {
            if a < 128 {
                return false;
            }
            let dr = i32::from(r) - 199;
            let dg = i32::from(g) - 90;
            let db = i32::from(b) - 107;
            dr * dr + dg * dg + db * db < 32 * 32
        });
        let black = color_count(&icon.rgba, |r, g, b, a| {
            a >= 128 && r <= 40 && g <= 40 && b <= 40
        });
        assert!(pink > 100, "window icon lost its pink frame");
        assert!(black > 10, "window icon lost its cursor");
    }

    #[test]
    fn ico_every_size_contains_pink_white_and_black_pixels() {
        let ico = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/limina.ico"
        ));
        assert!(ico.len() >= 6);
        assert_eq!(u16::from_le_bytes([ico[0], ico[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico[2], ico[3]]), 1);
        let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
        assert_eq!(count, 6, "expected 6 icon sizes");
        let mut sizes = Vec::new();
        for entry in 0..count {
            let offset = 6 + entry * 16;
            let width = if ico[offset] == 0 {
                256
            } else {
                usize::from(ico[offset])
            };
            let height = if ico[offset + 1] == 0 {
                256
            } else {
                usize::from(ico[offset + 1])
            };
            assert_eq!(width, height);
            let size =
                u32::from_le_bytes(ico[offset + 8..offset + 12].try_into().unwrap()) as usize;
            let image_offset =
                u32::from_le_bytes(ico[offset + 12..offset + 16].try_into().unwrap()) as usize;
            let data = &ico[image_offset..image_offset + size];
            let pixels = decode_ico_entry(data, width);
            assert_eq!(pixels.len(), width * height * 4);
            let pink = color_count(&pixels, |r, g, b, a| {
                a >= 128 && {
                    let dr = i32::from(r) - 199;
                    let dg = i32::from(g) - 90;
                    let db = i32::from(b) - 107;
                    dr * dr + dg * dg + db * db < 32 * 32
                }
            });
            let white = color_count(&pixels, |r, g, b, a| {
                a >= 20 && r >= 180 && g >= 180 && b >= 180
            });
            let black = color_count(&pixels, |r, g, b, a| {
                a >= 128 && r <= 40 && g <= 40 && b <= 40
            });
            assert!(pink >= 8, "size {width} has only {pink} pink pixels");
            assert!(white >= 1, "size {width} has no white stroke pixels");
            assert!(black >= 1, "size {width} has no black cursor pixels");
            sizes.push(width);
        }
        sizes.sort_unstable();
        assert_eq!(sizes, vec![16, 24, 32, 48, 64, 256]);
    }

    fn share_color_count(pixels: &[u8], target: [u8; 3], radius: i32) -> usize {
        color_count(pixels, |r, g, b, a| {
            if a < 128 {
                return false;
            }
            let dr = i32::from(r) - i32::from(target[0]);
            let dg = i32::from(g) - i32::from(target[1]);
            let db = i32::from(b) - i32::from(target[2]);
            dr * dr + dg * dg + db * db <= radius * radius
        })
    }

    fn color_count(pixels: &[u8], predicate: impl Fn(u8, u8, u8, u8) -> bool) -> usize {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| predicate(pixel[0], pixel[1], pixel[2], pixel[3]))
            .count()
    }

    fn decode_ico_entry(data: &[u8], width: usize) -> Vec<u8> {
        if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
            decoder
                .set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut reader = decoder.read_info().expect("decode PNG icon");
            let info = reader.info().clone();
            assert_eq!(info.width as usize, width);
            assert_eq!(info.height as usize, width);
            let mut buffer = vec![0u8; reader.output_buffer_size().expect("PNG buffer size")];
            let frame = reader.next_frame(&mut buffer).expect("PNG frame");
            assert_eq!(frame.color_type, png::ColorType::Rgba);
            assert_eq!(frame.bit_depth, png::BitDepth::Eight);
            buffer.truncate(frame.buffer_size());
            return buffer;
        }
        let header_size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
        let dib_width = i32::from_le_bytes(data[4..8].try_into().unwrap());
        let dib_height = i32::from_le_bytes(data[8..12].try_into().unwrap());
        let bit_count = u16::from_le_bytes(data[14..16].try_into().unwrap());
        let compression = u32::from_le_bytes(data[16..20].try_into().unwrap());
        assert_eq!(dib_width as usize, width);
        assert_eq!(dib_height, width as i32 * 2);
        assert_eq!(bit_count, 32);
        assert_eq!(compression, 0);
        let row_bytes = width * 4;
        let mut out = Vec::with_capacity(width * width * 4);
        for y in 0..width {
            let source_y = width - 1 - y;
            let row = header_size + source_y * row_bytes;
            for x in 0..width {
                let pixel = row + x * 4;
                out.extend_from_slice(&[
                    data[pixel + 2],
                    data[pixel + 1],
                    data[pixel],
                    data[pixel + 3],
                ]);
            }
        }
        out
    }
}
