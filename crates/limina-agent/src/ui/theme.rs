use std::sync::Arc;

use eframe::egui;

use super::AgentApp;

pub(crate) const CANVAS: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
pub(crate) const INK: egui::Color32 = egui::Color32::from_rgb(17, 17, 17);
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(92, 88, 88);
pub(crate) const ACCENT: egui::Color32 = egui::Color32::from_rgb(199, 90, 107);
pub(crate) const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(166, 66, 82);
pub(crate) const ERROR: egui::Color32 = egui::Color32::from_rgb(157, 38, 44);
pub(crate) const VERSION: &str = env!("LIMINA_VERSION_DISPLAY");

/// Shared type scale for the agent's primary surfaces. Hierarchy comes from
/// weight, tone, and spacing rather than shrinking text below readability.
pub(crate) const LABEL_SIZE: f32 = 12.0;
pub(crate) const SECONDARY_SIZE: f32 = 12.0;
pub(crate) const BODY_SIZE: f32 = 14.0;
pub(crate) const DEVICE_NAME_SIZE: f32 = 16.0;

const _: () = assert!(LABEL_SIZE >= 12.0);
const _: () = assert!(SECONDARY_SIZE >= 11.5);
const _: () = assert!(BODY_SIZE >= 13.5 && BODY_SIZE <= 14.0);
const _: () = assert!(DEVICE_NAME_SIZE > BODY_SIZE);
/// Border drawn around the frameless window on Windows, where the desktop
/// otherwise shows no window edge or shadow against a light background.
#[cfg(windows)]
pub(crate) const WINDOW_BORDER: egui::Color32 = egui::Color32::from_rgb(201, 197, 194);

/// Font files that carry the CJK glyphs the Chinese interface needs. The
/// first readable file is appended to every family so Latin text keeps using
/// Inter.
fn cjk_candidates() -> Vec<std::path::PathBuf> {
    #[cfg(windows)]
    {
        windows_cjk_candidates(
            std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
        .into_iter()
        .map(std::path::PathBuf::from)
        .collect()
    }
}

/// Windows does not ship Noto CJK; Microsoft YaHei and the traditional
/// fallbacks live in the system font directory. `%SystemRoot%` is
/// authoritative, with the default location for stripped environments.
#[cfg(any(windows, test))]
fn windows_cjk_candidates(root: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    const FILES: [&str; 6] = [
        "msyh.ttc",
        "msyhbd.ttc",
        "simhei.ttf",
        "simsun.ttc",
        "YuGothR.ttc",
        "msjh.ttc",
    ];
    let fonts = match root {
        Some(root) => root.join("Fonts"),
        // Keep the default location in path form so it stays platform
        // agnostic for the pure test below.
        None => std::path::PathBuf::from(r"C:\Windows").join("Fonts"),
    };
    FILES.iter().map(|name| fonts.join(name)).collect()
}

pub(crate) fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-semibold"))
}

pub(crate) fn display_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-display"))
}

pub(crate) fn semibold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .family(semibold_family())
        .size(size)
        .color(INK)
}

pub(crate) fn display(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .family(display_family())
        .size(size)
        .color(INK)
}

pub(crate) fn muted(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).size(size).color(MUTED)
}

pub(crate) fn label(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .family(semibold_family())
        .size(LABEL_SIZE)
        .color(MUTED)
}

pub(crate) fn secondary(text: impl Into<String>) -> egui::RichText {
    muted(text, SECONDARY_SIZE)
}

pub(crate) fn body(text: impl Into<String>) -> egui::RichText {
    muted(text, BODY_SIZE)
}

impl AgentApp {
    /// Install the visual system once, before the first frame.
    pub fn install_style(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "inter".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../../assets/Inter-Regular.ttf"
            ))),
        );
        fonts.font_data.insert(
            "inter-semibold".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../../assets/Inter-SemiBold.ttf"
            ))),
        );
        fonts.font_data.insert(
            "inter-display".to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../../assets/Inter-Bold.ttf"
            ))),
        );
        let cjk = cjk_candidates()
            .into_iter()
            .find_map(|path| std::fs::read(path).ok());
        if let Some(bytes) = cjk {
            fonts.font_data.insert(
                "cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
        }
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-semibold")),
            vec!["inter-semibold".to_owned()],
        );
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from("inter-display")),
            vec!["inter-display".to_owned()],
        );
        if fonts.font_data.contains_key("cjk") {
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "inter".to_owned());
                family.push("cjk".to_owned());
            }
            for name in ["inter-semibold", "inter-display"] {
                if let Some(family) = fonts
                    .families
                    .get_mut(&egui::FontFamily::Name(std::sync::Arc::from(name)))
                {
                    family.push("cjk".to_owned());
                }
            }
        } else if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "inter".to_owned());
        }
        ctx.set_fonts(fonts);

        ctx.set_visuals(Self::visuals());
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 10.0);
            style.spacing.button_padding = egui::vec2(14.0, 10.0);
            style.spacing.interact_size.y = 40.0;
            style.spacing.scroll = egui::style::ScrollStyle::solid();
            style.spacing.scroll.bar_width = 3.0;
            style.spacing.scroll.bar_inner_margin = 8.0;
            style.spacing.scroll.bar_outer_margin = 0.0;
            style.text_styles.insert(
                egui::TextStyle::Heading,
                egui::FontId::new(30.0, display_family()),
            );
            style.text_styles.insert(
                egui::TextStyle::Body,
                egui::FontId::new(BODY_SIZE, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(BODY_SIZE, semibold_family()),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::new(SECONDARY_SIZE, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Monospace,
                egui::FontId::new(13.0, egui::FontFamily::Monospace),
            );
        });
    }

    fn visuals() -> egui::Visuals {
        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = CANVAS;
        visuals.window_fill = CANVAS;
        visuals.extreme_bg_color = CANVAS;
        visuals.faint_bg_color = CANVAS;
        visuals.weak_text_color = Some(MUTED);
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.hyperlink_color = ACCENT_DARK;
        visuals.window_corner_radius = egui::CornerRadius::same(0);
        visuals.menu_corner_radius = egui::CornerRadius::same(0);
        visuals.window_shadow = egui::Shadow::NONE;
        visuals.popup_shadow = egui::Shadow::NONE;
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(0);
        }
        visuals.widgets.noninteractive.bg_fill = CANVAS;
        visuals.widgets.noninteractive.weak_bg_fill = CANVAS;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, INK);
        visuals.widgets.inactive.bg_fill = CANVAS;
        visuals.widgets.inactive.weak_bg_fill = CANVAS;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.hovered.bg_fill = INK;
        visuals.widgets.hovered.weak_bg_fill = INK;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        visuals.widgets.active.bg_fill = ACCENT_DARK;
        visuals.widgets.active.weak_bg_fill = ACCENT_DARK;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, ACCENT_DARK);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(2.0_f32, CANVAS);
        visuals.widgets.open.bg_fill = INK;
        visuals.widgets.open.weak_bg_fill = INK;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.5_f32, INK);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.5_f32, CANVAS);
        visuals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn rendered_font_size(rich: egui::RichText) -> f32 {
        fn find_size(shape: &egui::Shape) -> Option<f32> {
            match shape {
                egui::Shape::Text(text) => text
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|section| section.format.font_id.size),
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find_size),
                _ => None,
            }
        }
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label(rich.clone());
            });
        });
        output
            .shapes
            .iter()
            .find_map(|clipped| find_size(&clipped.shape))
            .expect("rendered text shape")
    }

    #[test]
    fn shared_text_helpers_meet_readability_floor() {
        assert_eq!(rendered_font_size(label("Label")), LABEL_SIZE);
        assert_eq!(rendered_font_size(secondary("Helper")), SECONDARY_SIZE);
        assert_eq!(rendered_font_size(body("Description")), BODY_SIZE);
        assert_eq!(
            rendered_font_size(semibold("Device", DEVICE_NAME_SIZE)),
            DEVICE_NAME_SIZE
        );

        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let style = ctx.style();
        assert_eq!(style.text_styles[&egui::TextStyle::Body].size, BODY_SIZE);
        assert_eq!(style.text_styles[&egui::TextStyle::Button].size, BODY_SIZE);
        assert_eq!(
            style.text_styles[&egui::TextStyle::Small].size,
            SECONDARY_SIZE
        );
    }

    #[test]
    fn windows_cjk_fonts_prefer_microsoft_yahei() {
        let root = Path::new("C:\\Windows");
        let paths = windows_cjk_candidates(Some(root));
        assert_eq!(paths[0], root.join("Fonts").join("msyh.ttc"));
        assert_eq!(paths[0].file_name().unwrap(), "msyh.ttc");
        assert!(
            paths
                .iter()
                .any(|path| path.file_name().unwrap() == "simhei.ttf")
        );
    }

    #[test]
    fn windows_cjk_fonts_fall_back_to_the_default_font_directory() {
        let paths = windows_cjk_candidates(None);
        assert_eq!(paths[0].file_name().unwrap(), "msyh.ttc");
        assert_eq!(paths[0].parent().unwrap().file_name().unwrap(), "Fonts");
    }
}
