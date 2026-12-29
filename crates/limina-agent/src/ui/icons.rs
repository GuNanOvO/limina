//! Semantic icon set for the desktop UI.
//!
//! Phosphor is the only icon source. Keep glyph choices and sizes here so
//! navigation, status, and actions cannot drift into ad-hoc symbols.

use std::sync::Arc;

pub(crate) const SIZE: f32 = 15.0;
pub(crate) const SMALL: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Glyph {
    Status,
    Layout,
    Networks,
    Settings,
    About,
    Check,
    Close,
    Add,
    Refresh,
    ArrowLeft,
    ArrowRight,
    Copy,
    Warning,
    Play,
    Pause,
    Crosshair,
    Lock,
    Monitor,
    Wrench,
    Trash,
    SignOut,
    CaretDown,
    CaretUp,
    CaretRight,
    Keyboard,
    Mouse,
    Palette,
    Download,
    FolderOpen,
    Info,
    Eye,
    EyeSlash,
}

impl Glyph {
    pub(crate) fn from_ch(ch: char) -> Option<Self> {
        const ALL: [Glyph; 32] = [
            Glyph::Status,
            Glyph::Layout,
            Glyph::Networks,
            Glyph::Settings,
            Glyph::About,
            Glyph::Check,
            Glyph::Close,
            Glyph::Add,
            Glyph::Refresh,
            Glyph::ArrowLeft,
            Glyph::ArrowRight,
            Glyph::Copy,
            Glyph::Warning,
            Glyph::Play,
            Glyph::Pause,
            Glyph::Crosshair,
            Glyph::Lock,
            Glyph::Monitor,
            Glyph::Wrench,
            Glyph::Trash,
            Glyph::SignOut,
            Glyph::CaretDown,
            Glyph::CaretUp,
            Glyph::CaretRight,
            Glyph::Keyboard,
            Glyph::Mouse,
            Glyph::Palette,
            Glyph::Download,
            Glyph::FolderOpen,
            Glyph::Info,
            Glyph::Eye,
            Glyph::EyeSlash,
        ];
        ALL.into_iter().find(|glyph| glyph.ch().starts_with(ch))
    }

    pub(crate) const fn ch(self) -> &'static str {
        use egui_phosphor::regular as p;
        match self {
            Self::Status => p::ACTIVITY,
            Self::Layout => p::SQUARES_FOUR,
            Self::Networks => p::SHARE_NETWORK,
            Self::Settings => p::SLIDERS_HORIZONTAL,
            Self::About => p::INFO,
            Self::Check => p::CHECK,
            Self::Close => p::X,
            Self::Add => p::PLUS,
            Self::Refresh => p::ARROWS_CLOCKWISE,
            Self::ArrowLeft => p::ARROW_LEFT,
            Self::ArrowRight => p::ARROW_RIGHT,
            Self::Copy => p::COPY,
            Self::Warning => p::WARNING,
            Self::Play => p::PLAY,
            Self::Pause => p::PAUSE,
            Self::Crosshair => p::CROSSHAIR,
            Self::Lock => p::LOCK,
            Self::Monitor => p::MONITOR,
            Self::Wrench => p::WRENCH,
            Self::Trash => p::TRASH,
            Self::SignOut => p::SIGN_OUT,
            Self::CaretDown => p::CARET_DOWN,
            Self::CaretUp => p::CARET_UP,
            Self::CaretRight => p::CARET_RIGHT,
            Self::Keyboard => p::KEYBOARD,
            Self::Mouse => p::MOUSE,
            Self::Palette => p::PALETTE,
            Self::Download => p::DOWNLOAD,
            Self::FolderOpen => p::FOLDER_OPEN,
            Self::Info => p::INFO,
            Self::Eye => p::EYE,
            Self::EyeSlash => p::EYE_SLASH,
        }
    }
}

pub(crate) fn family() -> egui::FontFamily {
    egui::FontFamily::Name(Arc::from("phosphor-icons"))
}

/// `"<glyph> <text>"` for buttons and headers whose family carries the icon
/// font as a fallback. Use [`family`] for icon-only painting.
pub(crate) fn with_text(icon: Glyph, text: impl AsRef<str>) -> String {
    format!("{} {}", icon.ch(), text.as_ref())
}

pub(crate) fn font(size: f32) -> egui::FontId {
    egui::FontId::new(size, family())
}

/// Split a leading icon glyph from a label. Buttons paint the icon with the
/// dedicated icon family, so the readable text stays clean for layout and
/// accessibility.
pub(crate) fn split_label(text: &str) -> (Option<Glyph>, &str) {
    let mut chars = text.char_indices();
    match chars.next() {
        Some((_, ch)) if ('\u{e000}'..='\u{f8ff}').contains(&ch) => (
            Glyph::from_ch(ch),
            text[chars.next().map_or(text.len(), |(index, _)| index)..].trim_start(),
        ),
        _ => (None, text),
    }
}

/// Strip a leading icon glyph from rendered test labels.
#[cfg(test)]
pub(crate) fn strip_label(text: &str) -> &str {
    split_label(text).1
}

/// Accessible mixed-font header label; the PUA glyph stays out of the
/// widget's spoken name.
pub(crate) fn label(
    ui: &mut egui::Ui,
    icon: Glyph,
    text: &str,
    size: f32,
    font: egui::FontId,
    color: egui::Color32,
) {
    let response = ui.label(labelled(icon, text, size, font, color));
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), text));
}

/// Mixed-font label for headers: icon in the icon family, text in `font`.
pub(crate) fn labelled(
    icon: Glyph,
    text: &str,
    size: f32,
    font: egui::FontId,
    color: egui::Color32,
) -> egui::WidgetText {
    labelled_tone(icon, color, text, size, font, color)
}

pub(crate) fn labelled_tone(
    icon: Glyph,
    icon_color: egui::Color32,
    text: &str,
    size: f32,
    font: egui::FontId,
    text_color: egui::Color32,
) -> egui::WidgetText {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        icon.ch(),
        0.0,
        egui::TextFormat {
            font_id: self::font(size),
            color: icon_color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job.append(
        " ",
        0.0,
        egui::TextFormat {
            font_id: font.clone(),
            color: text_color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: font,
            color: text_color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job.into()
}

pub(crate) fn paint(
    painter: &egui::Painter,
    center: egui::Pos2,
    icon: Glyph,
    size: f32,
    color: egui::Color32,
) {
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        icon.ch(),
        font(size),
        color,
    );
}
pub(crate) fn collapsing_icon(ui: &mut egui::Ui, openness: f32, response: &egui::Response) {
    let glyph = if openness < 0.5 {
        Glyph::CaretRight
    } else {
        Glyph::CaretDown
    };
    let color = ui.style().interact(response).fg_stroke.color;
    paint(ui.painter(), response.rect.center(), glyph, SMALL, color);
}

pub(crate) fn combo_icon(
    ui: &egui::Ui,
    rect: egui::Rect,
    visuals: &egui::style::WidgetVisuals,
    is_open: bool,
) {
    let glyph = if is_open {
        Glyph::CaretUp
    } else {
        Glyph::CaretDown
    };
    paint(
        ui.painter(),
        rect.center(),
        glyph,
        SMALL,
        visuals.fg_stroke.color,
    );
}
