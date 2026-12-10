use std::sync::Arc;

use eframe::egui;

use crate::i18n::t;

use super::AgentApp;

pub(crate) const CANVAS: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
pub(crate) const INK: egui::Color32 = egui::Color32::from_rgb(17, 17, 17);
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(92, 88, 88);
pub(crate) const ACCENT: egui::Color32 = egui::Color32::from_rgb(199, 90, 107);
pub(crate) const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(166, 66, 82);
pub(crate) const ERROR: egui::Color32 = egui::Color32::from_rgb(157, 38, 44);
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-semibold"))
}

pub(crate) fn display_family() -> egui::FontFamily {
    egui::FontFamily::Name(std::sync::Arc::from("inter-display"))
}

pub(crate) fn semibold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into()))
        .family(semibold_family())
        .size(size)
        .color(INK)
}

pub(crate) fn display(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into()))
        .family(display_family())
        .size(size)
        .color(INK)
}

pub(crate) fn muted(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(t(text.into())).size(size).color(MUTED)
}

pub(crate) fn label(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(t(text.into()))
        .family(semibold_family())
        .size(10.0)
        .color(MUTED)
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
        let cjk_paths = [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ];
        let cjk = cjk_paths.iter().find_map(|path| std::fs::read(path).ok());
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
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            );
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(14.0, semibold_family()),
            );
            style.text_styles.insert(
                egui::TextStyle::Small,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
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
