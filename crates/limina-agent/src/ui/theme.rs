use std::cell::Cell;
use std::sync::Arc;
#[cfg(not(windows))]
use std::sync::LazyLock;

use super::AgentApp;

pub(crate) const VERSION: &str = env!("LIMINA_VERSION_DISPLAY");

/// Semantic typography scale for every primary surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypeRole {
    HeroCode,
    PageTitle,
    ModalTitle,
    SectionTitle,
    Body,
    BodyMuted,
    Label,
    Caption,
    Mono,
    MonoLog,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TypeSpec {
    pub(crate) size: f32,
    pub(crate) family: egui::FontFamily,
    pub(crate) line_height: f32,
    pub(crate) color: egui::Color32,
}

impl TypeRole {
    pub(crate) fn spec(self) -> TypeSpec {
        let (size, family, line_height, color) = match self {
            Self::HeroCode => (36.0, egui::FontFamily::Monospace, 44.0, ink()),
            Self::PageTitle => (26.0, display_family(), 32.0, ink()),
            Self::ModalTitle => (20.0, display_family(), 26.0, ink()),
            Self::SectionTitle => (15.0, semibold_family(), 22.0, ink()),
            Self::Body => (14.0, egui::FontFamily::Proportional, 21.0, ink()),
            Self::BodyMuted => (14.0, egui::FontFamily::Proportional, 21.0, muted_tone()),
            Self::Label => (12.5, semibold_family(), 18.0, muted_tone()),
            Self::Caption => (12.0, egui::FontFamily::Proportional, 18.0, muted_tone()),
            Self::Mono => (13.0, egui::FontFamily::Monospace, 19.0, ink()),
            Self::MonoLog => (12.0, egui::FontFamily::Monospace, 17.5, muted_tone()),
        };
        TypeSpec {
            size,
            family,
            line_height,
            color,
        }
    }

    pub(crate) fn font_family(self) -> egui::FontFamily {
        self.spec().family
    }

    pub(crate) fn font_id(self) -> egui::FontId {
        let spec = self.spec();
        egui::FontId::new(spec.size, self.font_family())
    }

    pub(crate) fn color(self) -> egui::Color32 {
        self.spec().color
    }

    pub(crate) fn paint(self, text: impl Into<String>) -> egui::RichText {
        let spec = self.spec();
        egui::RichText::new(text)
            .family(self.font_family())
            .size(spec.size)
            .line_height(Some(spec.line_height))
            .color(self.color())
    }
}

pub(crate) fn type_text(role: TypeRole, text: impl Into<String>) -> egui::RichText {
    role.paint(text)
}

/// Comfortable measure for Chinese (38–42 characters) and Latin (68–75).
pub(crate) const PROSE_MAX_WIDTH: f32 = 580.0;

/// Render a readable paragraph with an explicit measure and line height.
pub(crate) fn prose(ui: &mut egui::Ui, role: TypeRole, text: impl Into<String>) -> egui::Response {
    let width = PROSE_MAX_WIDTH.min(ui.available_width());
    ui.allocate_ui_with_layout(
        egui::vec2(width, 0.0),
        egui::Layout::top_down(egui::Align::LEFT),
        |ui| {
            ui.set_width(width);
            ui.add(egui::Label::new(type_text(role, text)).wrap())
        },
    )
    .inner
}

/// Shared type scale for the agent's primary surfaces. Hierarchy comes from
/// weight, tone, and spacing rather than shrinking text below readability.
pub(crate) const LABEL_SIZE: f32 = 12.5;
pub(crate) const SECONDARY_SIZE: f32 = 12.0;
pub(crate) const BODY_SIZE: f32 = 14.0;
pub(crate) const DEVICE_NAME_SIZE: f32 = 15.0;
pub(crate) const CONTENT_MAX_WIDTH: f32 = 880.0;

/// 4px spacing lattice. Layout code composes spacing from these tokens only.
pub(crate) const SPACE_1: f32 = 4.0;
pub(crate) const SPACE_2: f32 = 8.0;
pub(crate) const SPACE_3: f32 = 12.0;
pub(crate) const SPACE_4: f32 = 16.0;
pub(crate) const SPACE_5: f32 = 20.0;
pub(crate) const SPACE_6: f32 = 24.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlSize {
    Compact,
    Standard,
    Prominent,
}

impl ControlSize {
    pub(crate) const fn height(self) -> f32 {
        match self {
            Self::Compact => 26.0,
            Self::Standard => 34.0,
            Self::Prominent => 40.0,
        }
    }

    pub(crate) const fn padding(self) -> egui::Vec2 {
        match self {
            Self::Compact => egui::vec2(8.0, 3.0),
            Self::Standard => egui::vec2(12.0, 6.0),
            Self::Prominent => egui::vec2(16.0, 8.0),
        }
    }

    pub(crate) const fn font_size(self) -> f32 {
        match self {
            Self::Compact => 12.5,
            Self::Standard => 13.5,
            Self::Prominent => 14.0,
        }
    }

    pub(crate) const fn icon_size(self) -> f32 {
        match self {
            Self::Compact => 13.0,
            Self::Standard => 14.0,
            Self::Prominent => 15.0,
        }
    }
}

/// Explicit semantic width buckets for side-by-side equal alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlWidth {
    Narrow,
    Regular,
    Wide,
    Fill,
}

impl ControlWidth {
    pub(crate) fn resolve(self, available: f32) -> f32 {
        match self {
            Self::Narrow => 72.0,
            Self::Regular => 112.0,
            Self::Wide => 160.0,
            Self::Fill => available.max(0.0),
        }
    }
}
/// Design token: a 2 px micro-bevel reads as machined, not playful.
pub(crate) const CORNER_RADIUS: u8 = 2;
pub(crate) const RECT_RADIUS: f32 = 2.0;
pub(crate) const HAIRLINE: f32 = 1.0;

const _: () = assert!(LABEL_SIZE >= 12.0);
const _: () = assert!(SECONDARY_SIZE >= 11.5);
const _: () = assert!(BODY_SIZE >= 13.5 && BODY_SIZE <= 14.0);
const _: () = assert!(DEVICE_NAME_SIZE > BODY_SIZE);
const _: () = assert!(CORNER_RADIUS == 2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedTheme {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ThemeTokens {
    pub(crate) canvas: egui::Color32,
    pub(crate) topbar: egui::Color32,
    pub(crate) card: egui::Color32,
    pub(crate) hover: egui::Color32,
    pub(crate) ink: egui::Color32,
    pub(crate) muted: egui::Color32,
    pub(crate) accent: egui::Color32,
    pub(crate) accent_hover: egui::Color32,
    pub(crate) accent_dark: egui::Color32,
    pub(crate) accent_soft: egui::Color32,
    pub(crate) selection_bg: egui::Color32,
    pub(crate) on_accent: egui::Color32,
    pub(crate) error: egui::Color32,
    pub(crate) error_soft: egui::Color32,
    pub(crate) warning: egui::Color32,
    pub(crate) warning_soft: egui::Color32,
    pub(crate) success: egui::Color32,
    pub(crate) success_soft: egui::Color32,
    pub(crate) divider: egui::Color32,
    pub(crate) border: egui::Color32,
    pub(crate) hover_border: egui::Color32,
    pub(crate) dot_grid: egui::Color32,
    pub(crate) scrim: egui::Color32,
    pub(crate) focus_ring: egui::Color32,
    pub(crate) disabled_bg: egui::Color32,
    pub(crate) disabled_text: egui::Color32,
    pub(crate) outline_outer: egui::Color32,
    pub(crate) outline_inner: egui::Color32,
    pub(crate) outline_outer_unfocused: egui::Color32,
    pub(crate) outline_inner_unfocused: egui::Color32,
}

impl ThemeTokens {
    pub(crate) const LIGHT: Self = Self {
        canvas: egui::Color32::from_rgb(250, 251, 253),
        topbar: egui::Color32::from_rgb(255, 255, 255),
        card: egui::Color32::from_rgb(255, 255, 255),
        hover: egui::Color32::from_rgb(240, 242, 245),
        ink: egui::Color32::from_rgb(17, 17, 17),
        muted: egui::Color32::from_rgb(88, 82, 85),
        accent: egui::Color32::from_rgb(199, 90, 107),
        accent_hover: egui::Color32::from_rgb(214, 112, 128),
        accent_dark: egui::Color32::from_rgb(158, 53, 71),
        accent_soft: egui::Color32::from_rgb(251, 240, 242),
        selection_bg: egui::Color32::from_rgb(251, 240, 242),
        on_accent: egui::Color32::from_rgb(17, 17, 17),
        error: egui::Color32::from_rgb(196, 43, 28),
        error_soft: egui::Color32::from_rgb(253, 236, 235),
        warning: egui::Color32::from_rgb(154, 75, 0),
        warning_soft: egui::Color32::from_rgb(254, 244, 226),
        success: egui::Color32::from_rgb(30, 107, 58),
        success_soft: egui::Color32::from_rgb(234, 246, 238),
        divider: egui::Color32::from_rgb(224, 227, 232),
        border: egui::Color32::from_black_alpha(20),
        hover_border: egui::Color32::from_rgb(184, 189, 199),
        dot_grid: egui::Color32::from_black_alpha(20),
        scrim: egui::Color32::from_black_alpha(128),
        focus_ring: egui::Color32::from_rgb(158, 53, 71),
        disabled_bg: egui::Color32::from_rgb(232, 230, 233),
        disabled_text: egui::Color32::from_rgb(102, 97, 100),
        outline_outer: egui::Color32::from_rgb(205, 208, 214),
        outline_inner: egui::Color32::from_rgb(255, 255, 255),
        outline_outer_unfocused: egui::Color32::from_rgb(225, 228, 233),
        outline_inner_unfocused: egui::Color32::from_rgb(250, 251, 253),
    };
    pub(crate) const DARK: Self = Self {
        canvas: egui::Color32::from_rgb(18, 18, 21),
        topbar: egui::Color32::from_rgb(27, 26, 30),
        card: egui::Color32::from_rgb(36, 34, 39),
        hover: egui::Color32::from_rgb(45, 44, 50),
        ink: egui::Color32::from_rgb(245, 242, 244),
        muted: egui::Color32::from_rgb(190, 184, 187),
        accent: egui::Color32::from_rgb(231, 144, 160),
        accent_hover: egui::Color32::from_rgb(242, 169, 182),
        accent_dark: egui::Color32::from_rgb(242, 169, 182),
        accent_soft: egui::Color32::from_rgb(58, 37, 43),
        selection_bg: egui::Color32::from_rgb(58, 37, 43),
        on_accent: egui::Color32::from_rgb(26, 17, 20),
        error: egui::Color32::from_rgb(255, 123, 107),
        error_soft: egui::Color32::from_rgb(64, 33, 30),
        warning: egui::Color32::from_rgb(245, 183, 73),
        warning_soft: egui::Color32::from_rgb(58, 45, 21),
        success: egui::Color32::from_rgb(126, 217, 159),
        success_soft: egui::Color32::from_rgb(29, 51, 38),
        divider: egui::Color32::from_rgb(56, 53, 59),
        border: egui::Color32::from_rgba_premultiplied(26, 26, 26, 26),
        hover_border: egui::Color32::from_rgb(75, 73, 84),
        dot_grid: egui::Color32::from_rgba_premultiplied(22, 22, 22, 22),
        scrim: egui::Color32::from_black_alpha(180),
        focus_ring: egui::Color32::from_rgb(231, 144, 160),
        disabled_bg: egui::Color32::from_rgb(44, 42, 48),
        disabled_text: egui::Color32::from_rgb(154, 148, 152),
        outline_outer: egui::Color32::from_rgb(46, 44, 49),
        outline_inner: egui::Color32::from_rgb(76, 72, 78),
        outline_outer_unfocused: egui::Color32::from_rgb(26, 25, 29),
        outline_inner_unfocused: egui::Color32::from_rgb(56, 53, 59),
    };
}

thread_local! {
    static ACTIVE_THEME: Cell<ResolvedTheme> = const { Cell::new(ResolvedTheme::Light) };
}

pub(crate) fn resolve_theme(
    preference: crate::settings::ThemePreference,
    system_dark: bool,
) -> ResolvedTheme {
    use crate::settings::ThemePreference;
    match preference {
        ThemePreference::Light => ResolvedTheme::Light,
        ThemePreference::Dark => ResolvedTheme::Dark,
        ThemePreference::System if system_dark => ResolvedTheme::Dark,
        ThemePreference::System => ResolvedTheme::Light,
    }
}

pub(crate) fn active_theme() -> ResolvedTheme {
    ACTIVE_THEME.with(Cell::get)
}

pub(crate) fn set_active_theme(theme: ResolvedTheme) -> bool {
    ACTIVE_THEME.with(|active| {
        let changed = active.get() != theme;
        active.set(theme);
        changed
    })
}

pub(crate) fn tokens() -> ThemeTokens {
    match active_theme() {
        ResolvedTheme::Light => ThemeTokens::LIGHT,
        ResolvedTheme::Dark => ThemeTokens::DARK,
    }
}

pub(crate) fn canvas() -> egui::Color32 {
    tokens().canvas
}
pub(crate) fn topbar() -> egui::Color32 {
    tokens().topbar
}
pub(crate) fn card_bg() -> egui::Color32 {
    tokens().card
}
pub(crate) fn ink() -> egui::Color32 {
    tokens().ink
}
pub(crate) fn muted_tone() -> egui::Color32 {
    tokens().muted
}
pub(crate) fn accent() -> egui::Color32 {
    tokens().accent
}
pub(crate) fn accent_hover() -> egui::Color32 {
    tokens().accent_hover
}
pub(crate) fn accent_dark() -> egui::Color32 {
    tokens().accent_dark
}
pub(crate) fn accent_soft() -> egui::Color32 {
    tokens().accent_soft
}
pub(crate) fn on_accent() -> egui::Color32 {
    tokens().on_accent
}
pub(crate) fn error_tone() -> egui::Color32 {
    tokens().error
}
pub(crate) fn error_soft() -> egui::Color32 {
    tokens().error_soft
}
pub(crate) fn warning() -> egui::Color32 {
    tokens().warning
}
pub(crate) fn warning_soft() -> egui::Color32 {
    tokens().warning_soft
}
pub(crate) fn success() -> egui::Color32 {
    tokens().success
}
pub(crate) fn success_soft() -> egui::Color32 {
    tokens().success_soft
}
pub(crate) fn divider() -> egui::Color32 {
    tokens().divider
}
pub(crate) fn border() -> egui::Color32 {
    tokens().border
}
pub(crate) fn hover_border() -> egui::Color32 {
    tokens().hover_border
}
pub(crate) fn scrim() -> egui::Color32 {
    tokens().scrim
}
pub(crate) fn dot_grid() -> egui::Color32 {
    tokens().dot_grid
}
pub(crate) fn hover_bg() -> egui::Color32 {
    tokens().hover
}

/// Title-bar close hover uses a deep vermilion with a white glyph in both
/// themes so the contrast stays above 5.6:1 even on the lighter surface.
pub(crate) fn window_close_hover_bg() -> egui::Color32 {
    egui::Color32::from_rgb(196, 43, 28)
}

pub(crate) fn on_window_close_hover() -> egui::Color32 {
    egui::Color32::from_rgb(255, 255, 255)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CalibrationColors {
    pub(crate) background: egui::Color32,
    pub(crate) protected: egui::Color32,
    pub(crate) band: egui::Color32,
    pub(crate) start: egui::Color32,
    pub(crate) start_hover: egui::Color32,
    pub(crate) end: egui::Color32,
    pub(crate) end_hover: egui::Color32,
    pub(crate) ray_core: egui::Color32,
    pub(crate) ray_glow: egui::Color32,
    pub(crate) grid: egui::Color32,
    pub(crate) label_bg: egui::Color32,
    pub(crate) label_text: egui::Color32,
    pub(crate) selected_fill: egui::Color32,
}

impl CalibrationColors {
    // Low-alpha glow and grid colors store premultiplied bytes because
    // `Color32::from_rgba_unmultiplied` is not a const constructor in egui.
    pub(crate) const LIGHT: Self = Self {
        background: egui::Color32::from_rgb(228, 232, 238),
        protected: egui::Color32::from_rgb(202, 208, 218),
        band: egui::Color32::from_rgb(103, 205, 188),
        start: egui::Color32::from_rgb(3, 105, 161),
        start_hover: egui::Color32::from_rgb(7, 89, 133),
        end: egui::Color32::from_rgb(180, 83, 9),
        end_hover: egui::Color32::from_rgb(146, 64, 14),
        ray_core: egui::Color32::from_rgb(190, 24, 93),
        ray_glow: egui::Color32::from_rgba_premultiplied(54, 7, 26, 72),
        grid: egui::Color32::from_black_alpha(24),
        label_bg: egui::Color32::from_rgb(255, 255, 255),
        label_text: egui::Color32::from_rgb(17, 17, 17),
        selected_fill: egui::Color32::from_rgb(255, 255, 255),
    };
    pub(crate) const DARK: Self = Self {
        background: egui::Color32::from_rgb(26, 28, 33),
        protected: egui::Color32::from_rgb(52, 56, 64),
        band: egui::Color32::from_rgb(50, 137, 126),
        start: egui::Color32::from_rgb(56, 189, 248),
        start_hover: egui::Color32::from_rgb(125, 211, 252),
        end: egui::Color32::from_rgb(251, 191, 36),
        end_hover: egui::Color32::from_rgb(253, 224, 71),
        ray_core: egui::Color32::from_rgb(240, 70, 140),
        ray_glow: egui::Color32::from_rgba_premultiplied(75, 22, 44, 80),
        grid: egui::Color32::from_rgba_premultiplied(22, 22, 22, 22),
        label_bg: egui::Color32::from_rgb(36, 34, 39),
        label_text: egui::Color32::from_rgb(245, 242, 244),
        selected_fill: egui::Color32::from_rgb(52, 56, 66),
    };
}

pub(crate) fn calibration_colors() -> CalibrationColors {
    match active_theme() {
        ResolvedTheme::Light => CalibrationColors::LIGHT,
        ResolvedTheme::Dark => CalibrationColors::DARK,
    }
}
pub(crate) fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(HAIRLINE, border()))
        .corner_radius(CORNER_RADIUS)
}
pub(crate) fn modal_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(card_bg())
        .stroke(egui::Stroke::new(HAIRLINE, border()))
        .corner_radius(CORNER_RADIUS)
        .inner_margin(egui::Margin::same(SPACE_5 as i8))
}
/// Lay out one line of text and truncate with a real galley-measured ellipsis
/// when it exceeds `max_width`. Never returns a galley wider than the budget
/// unless even the ellipsis itself cannot fit.
pub(crate) fn ellipsize_galley(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    if text.is_empty() || !max_width.is_finite() {
        return painter.layout_no_wrap(text.to_owned(), font, color);
    }
    if max_width <= 0.0 {
        return painter.layout_no_wrap(String::new(), font, color);
    }
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if full.size().x <= max_width {
        return full;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    let mut best: Option<Arc<egui::Galley>> = None;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        let galley = painter.layout_no_wrap(candidate, font.clone(), color);
        if galley.size().x <= max_width {
            best = Some(galley);
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if let Some(best) = best {
        return best;
    }
    let ellipsis = painter.layout_no_wrap("…".to_owned(), font, color);
    if ellipsis.size().x <= max_width {
        ellipsis
    } else {
        painter.layout_no_wrap(String::new(), egui::FontId::proportional(BODY_SIZE), color)
    }
}
pub(crate) fn focus_ring() -> egui::Color32 {
    tokens().focus_ring
}
pub(crate) fn disabled_bg() -> egui::Color32 {
    tokens().disabled_bg
}
pub(crate) fn disabled_text() -> egui::Color32 {
    tokens().disabled_text
}
pub(crate) fn outline_outer() -> egui::Color32 {
    tokens().outline_outer
}
pub(crate) fn outline_inner() -> egui::Color32 {
    tokens().outline_inner
}
pub(crate) fn outline_outer_unfocused() -> egui::Color32 {
    tokens().outline_outer_unfocused
}
pub(crate) fn outline_inner_unfocused() -> egui::Color32 {
    tokens().outline_inner_unfocused
}

/// One face inside a font file. TTC collections expose several localized
/// faces, so the face index is part of the font identity, not an afterthought.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CjkCandidate {
    path: std::path::PathBuf,
    index: u32,
}

impl CjkCandidate {
    fn new(path: impl Into<std::path::PathBuf>, index: u32) -> Self {
        Self {
            path: path.into(),
            index,
        }
    }
}

// Font files that carry the CJK glyphs the Chinese interface needs. The
// first readable file is appended to every family so Latin text keeps using
// Inter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontWeight {
    Regular,
    Bold,
}

fn cjk_candidates(weight: FontWeight) -> Vec<CjkCandidate> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from);
        let paths = match weight {
            FontWeight::Regular => windows_cjk_candidates(root.as_deref()),
            FontWeight::Bold => windows_cjk_bold_candidates(root.as_deref()),
        };
        paths
            .into_iter()
            .map(|path| CjkCandidate::new(path, 0))
            .collect()
    }
    #[cfg(not(windows))]
    {
        static REGULAR: LazyLock<Vec<CjkCandidate>> = LazyLock::new(|| {
            let mut candidates = Vec::new();
            if let Some(candidate) = fontconfig_cjk_candidate(FontWeight::Regular) {
                candidates.push(candidate);
            }
            candidates.extend(fallback_cjk_candidates());
            candidates
        });
        static BOLD: LazyLock<Vec<CjkCandidate>> = LazyLock::new(|| {
            let mut candidates = Vec::new();
            if let Some(candidate) = fontconfig_cjk_candidate(FontWeight::Bold) {
                candidates.push(candidate);
            }
            candidates.extend(fallback_cjk_bold_candidates());
            candidates.extend(fallback_cjk_candidates());
            candidates
        });
        match weight {
            FontWeight::Regular => REGULAR.clone(),
            FontWeight::Bold => BOLD.clone(),
        }
    }
}

/// Noto Sans CJK is a TTC ordered JP, KR, SC, TC, HK (verified with
/// `fc-scan`; `fc-match -f '%{file}\t%{index}'` reports index 2 for
/// `lang=zh-cn`). Its Simplified Chinese face is index 2, while the
/// WenQuanYi collections expose Simplified Chinese at index 0.
#[cfg(any(not(windows), test))]
fn fallback_cjk_candidates() -> Vec<CjkCandidate> {
    const NOTO_SC_INDEX: u32 = 2;
    [
        (
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            NOTO_SC_INDEX,
        ),
        (
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            NOTO_SC_INDEX,
        ),
        (
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            NOTO_SC_INDEX,
        ),
        ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
        ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
    ]
    .into_iter()
    .map(|(path, index)| CjkCandidate::new(path, index))
    .collect()
}

#[cfg(not(windows))]
fn fallback_cjk_bold_candidates() -> Vec<CjkCandidate> {
    const NOTO_SC_INDEX: u32 = 2;
    [
        (
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            NOTO_SC_INDEX,
        ),
        (
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc",
            NOTO_SC_INDEX,
        ),
        (
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc",
            NOTO_SC_INDEX,
        ),
    ]
    .into_iter()
    .map(|(path, index)| CjkCandidate::new(path, index))
    .collect()
}

#[cfg(not(windows))]
fn fontconfig_cjk_candidate(weight: FontWeight) -> Option<CjkCandidate> {
    let pattern = match weight {
        FontWeight::Regular => "sans-serif:charset=4e2d:scalable=true:lang=zh-cn:weight=regular",
        FontWeight::Bold => "sans-serif:charset=4e2d:scalable=true:lang=zh-cn:weight=bold",
    };
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}\n", pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_fontconfig_match(&stdout).filter(|candidate| candidate.path.is_file())
}

/// Parse the first complete `fc-match -f '%{file}\t%{index}'` line. A line
/// without both fields is rejected instead of silently guessing face zero.
#[cfg(any(not(windows), test))]
fn parse_fontconfig_match(stdout: &str) -> Option<CjkCandidate> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .find_map(|line| {
            let (file, index) = line.split_once('\t')?;
            let path = std::path::PathBuf::from(file.trim());
            if path.as_os_str().is_empty() {
                return None;
            }
            let index = index.trim().parse::<u32>().ok()?;
            Some(CjkCandidate { path, index })
        })
}

fn cjk_font_data(candidate: &CjkCandidate, bytes: Vec<u8>) -> Option<egui::FontData> {
    if !is_sfnt_font(&bytes) {
        return None;
    }
    let mut data = egui::FontData::from_owned(bytes);
    data.index = candidate.index;
    Some(data)
}

fn is_sfnt_font(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..4) else {
        return false;
    };
    header == b"\x00\x01\x00\x00" || header == b"OTTO" || header == b"true" || header == b"ttcf"
}

/// Windows does not ship Noto CJK; Microsoft YaHei and the traditional
/// sans-serif fallbacks live in the system font directory. SimSun remains a
/// last-resort serif fallback. `%SystemRoot%` is authoritative, with the
/// default location for stripped environments.
#[cfg(any(windows, test))]
fn windows_cjk_candidates(root: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    const FILES: [&str; 6] = [
        "msyh.ttc",
        "msyhbd.ttc",
        "simhei.ttf",
        "msjh.ttc",
        "YuGothR.ttc",
        "simsun.ttc",
    ];
    let fonts = match root {
        Some(root) => root.join("Fonts"),
        // Keep the default location in path form so it stays platform
        // agnostic for the pure test below.
        None => std::path::PathBuf::from(r"C:\Windows").join("Fonts"),
    };
    FILES.iter().map(|name| fonts.join(name)).collect()
}

/// Windows bold CJK face: Microsoft YaHei Bold, then SimHei. Callers fall
/// back to the regular face when no bold file is present.
#[cfg(any(windows, test))]
fn windows_cjk_bold_candidates(root: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let fonts = match root {
        Some(root) => root.join("Fonts"),
        None => std::path::PathBuf::from(r"C:\Windows").join("Fonts"),
    };
    ["msyhbd.ttc", "simhei.ttf"]
        .into_iter()
        .map(|name| fonts.join(name))
        .collect()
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
        .color(ink())
}

pub(crate) fn muted(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).size(size).color(muted_tone())
}

pub(crate) fn label(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .family(semibold_family())
        .size(LABEL_SIZE)
        .color(muted_tone())
}

pub(crate) fn secondary(text: impl Into<String>) -> egui::RichText {
    muted(text, SECONDARY_SIZE)
}

pub(crate) fn body(text: impl Into<String>) -> egui::RichText {
    type_text(TypeRole::Body, text)
}

pub(crate) fn paint_focus_ring(ui: &egui::Ui, response: &egui::Response) {
    if response.has_focus() {
        let rect = response.rect.expand(2.0);
        ui.painter().rect_stroke(
            rect,
            RECT_RADIUS,
            egui::Stroke::new(2.0_f32, focus_ring()),
            egui::StrokeKind::Inside,
        );
    }
}

pub(crate) fn modal_content_width(ctx: &egui::Context, desired: f32) -> f32 {
    // Reserve the modal frame's 20 px horizontal padding on both sides plus
    // a 16 px viewport gutter so the outer dialog never touches the edge.
    let available = (ctx.screen_rect().width() - 72.0).max(200.0);
    desired.min(available)
}

pub(crate) fn request_initial_focus(
    ctx: &egui::Context,
    modal_id: &str,
    response: &egui::Response,
) {
    let key = egui::Id::new((modal_id, "initial-focus"));
    let seen = ctx.data(|data| data.get_temp::<bool>(key).unwrap_or(false));
    if !seen {
        response.request_focus();
        ctx.data_mut(|data| data.insert_temp(key, true));
        ctx.request_repaint();
    }
}

pub(crate) fn reset_initial_focus(ctx: &egui::Context, modal_id: &str) {
    let key = egui::Id::new((modal_id, "initial-focus"));
    ctx.data_mut(|data| data.remove_temp::<bool>(key));
}

const MODAL_FOCUS_TRAP_KEY: &str = "limina-modal-focus-trap";

pub(crate) fn begin_modal_frame(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.remove_temp::<Option<(egui::LayerId, egui::Id, egui::Id)>>(egui::Id::new(
            MODAL_FOCUS_TRAP_KEY,
        ))
    });
}

pub(crate) fn set_modal_focus_trap(
    ctx: &egui::Context,
    layer: egui::LayerId,
    first: egui::Id,
    last: egui::Id,
) {
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::new(MODAL_FOCUS_TRAP_KEY),
            Some((layer, first, last)),
        )
    });
}

/// Keep Tab/Shift+Tab inside the top modal. egui moves focus through widgets
/// in creation order; when traversal escapes the modal layer, wrap to its
/// first or last control instead of reaching the dimmed page underneath.
pub(crate) fn enforce_modal_focus_trap(ctx: &egui::Context) {
    let Some(Some((layer, first, last))) = ctx.data(|data| {
        data.get_temp::<Option<(egui::LayerId, egui::Id, egui::Id)>>(egui::Id::new(
            MODAL_FOCUS_TRAP_KEY,
        ))
    }) else {
        return;
    };
    let focused = ctx.memory(|memory| memory.focused());
    let inside = focused
        .and_then(|id| ctx.read_response(id))
        .is_some_and(|response| response.layer_id == layer);
    if inside {
        return;
    }
    let shift = ctx.input(|input| input.modifiers.shift);
    let target = if shift { last } else { first };
    ctx.memory_mut(|memory| memory.request_focus(target));
}

fn configure_font_families(fonts: &mut egui::FontDefinitions, has_cjk: bool, has_cjk_bold: bool) {
    fonts.families.insert(
        egui::FontFamily::Name(std::sync::Arc::from("phosphor-icons")),
        vec!["phosphor".to_owned()],
    );
    let default_proportional = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut proportional = vec!["inter".to_owned(), "phosphor".to_owned()];
    if has_cjk {
        proportional.push("cjk".to_owned());
    }
    for fallback in default_proportional {
        if !fallback.starts_with("cjk") && !proportional.contains(&fallback) {
            proportional.push(fallback);
        }
    }
    fonts
        .families
        .insert(egui::FontFamily::Proportional, proportional);

    let default_mono = fonts
        .families
        .get(&egui::FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();
    let mut monospace = vec!["Hack".to_owned()];
    if has_cjk {
        monospace.push("cjk".to_owned());
    }
    for fallback in default_mono {
        if fallback != "Hack" && !fallback.starts_with("cjk") && !monospace.contains(&fallback) {
            monospace.push(fallback);
        }
    }
    fonts
        .families
        .insert(egui::FontFamily::Monospace, monospace);

    for primary in ["inter-semibold", "inter-display"] {
        let mut family = vec![primary.to_owned(), "phosphor".to_owned()];
        if has_cjk_bold {
            family.push("cjk-bold".to_owned());
        }
        if has_cjk {
            family.push("cjk".to_owned());
        }
        fonts.families.insert(
            egui::FontFamily::Name(std::sync::Arc::from(primary)),
            family,
        );
    }
}

impl AgentApp {
    /// Install the visual system once, before the first frame.
    pub fn install_style(ctx: &egui::Context) {
        set_active_theme(ResolvedTheme::Light);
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
        let load_cjk = |weight: FontWeight| {
            cjk_candidates(weight).into_iter().find_map(|candidate| {
                let bytes = std::fs::read(&candidate.path).ok()?;
                cjk_font_data(&candidate, bytes).map(Arc::new)
            })
        };
        let cjk = load_cjk(FontWeight::Regular);
        let cjk_bold = load_cjk(FontWeight::Bold);
        if let Some(data) = cjk.clone() {
            fonts.font_data.insert("cjk".to_owned(), data);
        }
        if let Some(data) = cjk_bold.clone() {
            fonts.font_data.insert("cjk-bold".to_owned(), data);
        }
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        if let Some(data) = fonts.font_data.get_mut("phosphor") {
            Arc::make_mut(data).tweak.y_offset_factor = 0.1;
        }
        configure_font_families(&mut fonts, cjk.is_some(), cjk_bold.is_some());
        ctx.set_fonts(fonts);

        ctx.set_visuals(Self::visuals());
        ctx.style_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 8.0);
            style.spacing.interact_size.y = 24.0;
            style.interaction.selectable_labels = false;
            style.spacing.scroll = egui::style::ScrollStyle::solid();
            style.spacing.scroll.bar_width = 3.0;
            style.spacing.scroll.bar_inner_margin = 8.0;
            style.spacing.scroll.bar_outer_margin = 0.0;
            style
                .text_styles
                .insert(egui::TextStyle::Heading, TypeRole::PageTitle.font_id());
            style
                .text_styles
                .insert(egui::TextStyle::Body, TypeRole::Body.font_id());
            style.text_styles.insert(
                egui::TextStyle::Button,
                egui::FontId::new(TypeRole::Body.spec().size, semibold_family()),
            );
            style
                .text_styles
                .insert(egui::TextStyle::Small, TypeRole::Caption.font_id());
            style
                .text_styles
                .insert(egui::TextStyle::Monospace, TypeRole::Mono.font_id());
        });
    }

    pub(crate) fn apply_theme(
        ctx: &egui::Context,
        preference: crate::settings::ThemePreference,
        system_dark: bool,
    ) -> bool {
        Self::apply_resolved_theme(ctx, resolve_theme(preference, system_dark))
    }

    pub(crate) fn apply_resolved_theme(ctx: &egui::Context, resolved: ResolvedTheme) -> bool {
        let changed = set_active_theme(resolved);
        if changed {
            ctx.set_visuals(Self::visuals());
            ctx.request_repaint();
        }
        changed
    }

    fn visuals() -> egui::Visuals {
        let tok = tokens();
        let dark = matches!(active_theme(), ResolvedTheme::Dark);
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.dark_mode = dark;
        visuals.panel_fill = tok.canvas;
        visuals.window_fill = tok.card;
        visuals.extreme_bg_color = tok.card;
        visuals.text_edit_bg_color = Some(tok.card);
        visuals.faint_bg_color = tok.topbar;
        visuals.code_bg_color = tok.disabled_bg;
        visuals.weak_text_color = Some(tok.muted);
        visuals.selection.bg_fill = tok.selection_bg;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, tok.ink);
        visuals.hyperlink_color = tok.accent_dark;
        visuals.warn_fg_color = tok.warning;
        visuals.error_fg_color = tok.error;
        visuals.window_corner_radius = egui::CornerRadius::same(CORNER_RADIUS);
        visuals.menu_corner_radius = egui::CornerRadius::same(CORNER_RADIUS);
        visuals.window_shadow = egui::Shadow::NONE;
        visuals.popup_shadow = egui::Shadow::NONE;
        visuals.window_stroke = egui::Stroke::new(HAIRLINE, tok.border);
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(CORNER_RADIUS);
        }
        visuals.widgets.noninteractive.bg_fill = tok.canvas;
        visuals.widgets.noninteractive.weak_bg_fill = tok.canvas;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(HAIRLINE, tok.border);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(HAIRLINE, tok.ink);
        visuals.widgets.inactive.bg_fill = tok.card;
        visuals.widgets.inactive.weak_bg_fill = tok.card;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(HAIRLINE, tok.border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(HAIRLINE, tok.ink);
        visuals.widgets.hovered.bg_fill = tok.hover;
        visuals.widgets.hovered.weak_bg_fill = tok.hover;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(HAIRLINE, tok.hover_border);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(HAIRLINE, tok.ink);
        visuals.widgets.active.bg_fill = tok.hover;
        visuals.widgets.active.weak_bg_fill = tok.hover;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(2.0_f32, tok.focus_ring);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(HAIRLINE, tok.ink);
        visuals.widgets.open.bg_fill = tok.hover;
        visuals.widgets.open.weak_bg_fill = tok.hover;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(HAIRLINE, tok.border);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(HAIRLINE, tok.ink);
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
    fn font_candidates_reject_unsupported_container_formats() {
        assert!(is_sfnt_font(b"\x00\x01\x00\x00rest"));
        assert!(is_sfnt_font(b"OTTOrest"));
        assert!(is_sfnt_font(b"true"));
        assert!(is_sfnt_font(b"ttcfrest"));
        assert!(!is_sfnt_font(b"pcf"));
        assert!(!is_sfnt_font(b"%!PS"));
        assert!(!is_sfnt_font(b""));
    }

    #[test]
    fn fontconfig_match_requires_file_and_face_index_fields() {
        let parsed =
            parse_fontconfig_match("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc\t2\n")
                .expect("tab-separated fontconfig match");
        assert_eq!(
            parsed.path,
            Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc")
        );
        assert_eq!(parsed.index, 2);

        let later_line =
            parse_fontconfig_match("\nnot a match\nC:\\Windows\\Fonts\\msyh.ttc\t0\r\n")
                .expect("later valid line");
        assert_eq!(later_line.path, Path::new("C:\\Windows\\Fonts\\msyh.ttc"));
        assert_eq!(later_line.index, 0);

        assert!(
            parse_fontconfig_match("/usr/share/fonts/just-a-path.ttc\n").is_none(),
            "a missing face index must not silently default to zero"
        );
        assert!(parse_fontconfig_match("font.ttc\tnot-a-number\n").is_none());
        assert!(parse_fontconfig_match("\n\n").is_none());
    }

    #[test]
    fn cjk_font_data_uses_the_selected_ttc_face() {
        let candidate = CjkCandidate::new("NotoSansCJK-Regular.ttc", 2);
        let data =
            cjk_font_data(&candidate, b"ttcf-rest-of-collection".to_vec()).expect("TTC font data");
        assert_eq!(data.index, 2);
        assert_eq!(data.font.as_ref(), b"ttcf-rest-of-collection");
        assert!(cjk_font_data(&candidate, b"pcf-data".to_vec()).is_none());
    }

    #[test]
    fn fallback_cjk_candidates_prefer_simplified_chinese_faces() {
        let candidates = fallback_cjk_candidates();
        let noto: Vec<_> = candidates
            .iter()
            .filter(|candidate| {
                candidate
                    .path
                    .to_string_lossy()
                    .contains("NotoSansCJK-Regular.ttc")
            })
            .collect();
        assert!(!noto.is_empty(), "Noto Sans CJK must remain a fallback");
        for candidate in noto {
            assert_eq!(
                candidate.index, 2,
                "Noto Sans CJK TTC index 2 is the Simplified Chinese face"
            );
        }
        let wqy: Vec<_> = candidates
            .iter()
            .filter(|candidate| candidate.path.to_string_lossy().contains("wqy-"))
            .collect();
        assert!(!wqy.is_empty(), "WenQuanYi must remain a fallback");
        for candidate in wqy {
            assert_eq!(candidate.index, 0);
        }
    }

    fn relative_luminance(color: egui::Color32) -> f32 {
        let channel = |value: u8| {
            let value = f32::from(value) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
    }

    fn contrast_ratio(first: egui::Color32, second: egui::Color32) -> f32 {
        let a = relative_luminance(first);
        let b = relative_luminance(second);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn color_hue(color: egui::Color32) -> f32 {
        let r = f32::from(color.r()) / 255.0;
        let g = f32::from(color.g()) / 255.0;
        let b = f32::from(color.b()) / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        if delta <= f32::EPSILON {
            return 0.0;
        }
        let hue = if max == r {
            60.0 * (((g - b) / delta) % 6.0)
        } else if max == g {
            60.0 * ((b - r) / delta + 2.0)
        } else {
            60.0 * ((r - g) / delta + 4.0)
        };
        if hue < 0.0 { hue + 360.0 } else { hue }
    }

    fn color_distance(first: egui::Color32, second: egui::Color32) -> f32 {
        let dr = f32::from(first.r()) - f32::from(second.r());
        let dg = f32::from(first.g()) - f32::from(second.g());
        let db = f32::from(first.b()) - f32::from(second.b());
        (dr * dr + dg * dg + db * db).sqrt()
    }

    #[test]
    fn light_and_dark_tokens_meet_wcag_aa_contrast() {
        for tokens in [ThemeTokens::LIGHT, ThemeTokens::DARK] {
            for surface in [tokens.canvas, tokens.card, tokens.topbar] {
                for text in [
                    tokens.ink,
                    tokens.muted,
                    tokens.accent_dark,
                    tokens.error,
                    tokens.warning,
                    tokens.success,
                ] {
                    assert!(
                        contrast_ratio(text, surface) >= 4.5,
                        "body text {text:?} on surface {surface:?} is {:.2}:1",
                        contrast_ratio(text, surface)
                    );
                }
                for interactive in [tokens.focus_ring, tokens.accent] {
                    assert!(
                        contrast_ratio(interactive, surface) >= 3.0,
                        "interactive {interactive:?} on surface {surface:?} is {:.2}:1",
                        contrast_ratio(interactive, surface)
                    );
                }
            }
            assert!(
                contrast_ratio(tokens.on_accent, tokens.accent) >= 4.5,
                "on-accent label is {:.2}:1",
                contrast_ratio(tokens.on_accent, tokens.accent)
            );
            assert!(
                contrast_ratio(tokens.on_accent, tokens.accent_hover) >= 4.5,
                "on-accent hover label is {:.2}:1",
                contrast_ratio(tokens.on_accent, tokens.accent_hover)
            );
            assert!(
                contrast_ratio(tokens.disabled_text, tokens.disabled_bg) >= 4.5,
                "disabled label is {:.2}:1",
                contrast_ratio(tokens.disabled_text, tokens.disabled_bg)
            );
            assert!(
                contrast_ratio(tokens.warning, tokens.warning_soft) >= 4.5,
                "warning text on warning surface is {:.2}:1",
                contrast_ratio(tokens.warning, tokens.warning_soft)
            );
            assert!(
                contrast_ratio(tokens.success, tokens.success_soft) >= 4.5,
                "success text on success surface is {:.2}:1",
                contrast_ratio(tokens.success, tokens.success_soft)
            );
            for (accent_tone, error_tone) in [
                (tokens.accent, tokens.error),
                (tokens.accent_dark, tokens.error),
            ] {
                let distance = color_distance(accent_tone, error_tone);
                assert!(
                    distance >= 40.0,
                    "accent {accent_tone:?} and danger {error_tone:?} are too close: {distance:.1}"
                );
                let mut hue_delta = (color_hue(accent_tone) - color_hue(error_tone)).abs();
                if hue_delta > 180.0 {
                    hue_delta = 360.0 - hue_delta;
                }
                assert!(
                    hue_delta >= 10.0,
                    "accent hue {} and danger hue {} collide: {hue_delta:.1} degrees",
                    color_hue(accent_tone),
                    color_hue(error_tone)
                );
            }
            assert!(
                contrast_ratio(tokens.focus_ring, tokens.accent_soft) >= 3.0,
                "focus ring on selected surface is {:.2}:1",
                contrast_ratio(tokens.focus_ring, tokens.accent_soft)
            );
            assert!(
                contrast_ratio(tokens.ink, tokens.selection_bg) >= 4.5,
                "selected text is {:.2}:1",
                contrast_ratio(tokens.ink, tokens.selection_bg)
            );
            assert!(
                contrast_ratio(tokens.error, tokens.error_soft) >= 4.5,
                "danger text on danger hover is {:.2}:1",
                contrast_ratio(tokens.error, tokens.error_soft)
            );
            assert!(
                contrast_ratio(tokens.focus_ring, tokens.error_soft) >= 3.0,
                "focus ring on danger hover is {:.2}:1",
                contrast_ratio(tokens.focus_ring, tokens.error_soft)
            );
        }
    }

    #[test]
    fn calibration_semantic_colors_are_distinct_and_high_contrast() {
        for colors in [CalibrationColors::LIGHT, CalibrationColors::DARK] {
            assert_ne!(colors.start, colors.end);
            assert_ne!(colors.start, colors.ray_core);
            assert_ne!(colors.end, colors.ray_core);
            assert_ne!(colors.start, colors.band);
            assert_ne!(colors.end, colors.band);
            for foreground in [
                colors.start,
                colors.start_hover,
                colors.end,
                colors.end_hover,
                colors.ray_core,
            ] {
                assert!(
                    contrast_ratio(foreground, colors.background) >= 3.0,
                    "calibration foreground {foreground:?} on background is {:.2}:1",
                    contrast_ratio(foreground, colors.background)
                );
                assert!(
                    contrast_ratio(foreground, colors.protected) >= 3.0,
                    "calibration foreground {foreground:?} on protected band is {:.2}:1",
                    contrast_ratio(foreground, colors.protected)
                );
            }
            for wallpaper in [egui::Color32::WHITE, egui::Color32::BLACK] {
                assert!(
                    contrast_ratio(colors.ray_core, wallpaper) >= 3.0,
                    "laser core {colors:?} on wallpaper {wallpaper:?} is {:.2}:1",
                    contrast_ratio(colors.ray_core, wallpaper)
                );
            }
            assert_ne!(colors.ray_core, colors.ray_glow);
            let [_, _, _, glow_alpha] = colors.ray_glow.to_srgba_unmultiplied();
            assert!(
                (1..=160).contains(&glow_alpha),
                "laser glow alpha must stay translucent: {glow_alpha}"
            );
            let [grid_r, grid_g, grid_b, grid_a] = colors.grid.to_array();
            assert!(
                grid_r <= grid_a && grid_g <= grid_a && grid_b <= grid_a,
                "grid must remain valid unmultiplied color: {grid_r}/{grid_g}/{grid_b}/{grid_a}"
            );
        }
    }

    #[test]
    fn bold_cjk_families_and_proportional_cjk_precede_ubuntu() {
        let mut fonts = egui::FontDefinitions::default();
        configure_font_families(&mut fonts, true, true);
        for family in [semibold_family(), display_family()] {
            let chain = fonts
                .families
                .get(&family)
                .unwrap_or_else(|| panic!("missing family {family:?}"));
            let bold = chain
                .iter()
                .position(|name| name == "cjk-bold")
                .expect("bold CJK fallback");
            let regular = chain
                .iter()
                .position(|name| name == "cjk")
                .expect("regular CJK fallback");
            assert!(
                bold < regular,
                "{family:?} should prefer the bold CJK face: {chain:?}"
            );
        }
        let proportional = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .expect("proportional family");
        let cjk = proportional
            .iter()
            .position(|name| name == "cjk")
            .expect("proportional CJK fallback");
        let ubuntu = proportional
            .iter()
            .position(|name| name == "Ubuntu-Light")
            .expect("Ubuntu fallback remains last-resort");
        assert!(
            cjk < ubuntu,
            "CJK must win over Ubuntu-Light for Chinese glyphs: {proportional:?}"
        );
        let monospace = fonts
            .families
            .get(&egui::FontFamily::Monospace)
            .expect("monospace family");
        assert!(
            monospace.iter().any(|name| name == "cjk"),
            "monospace needs a CJK fallback: {monospace:?}"
        );
    }

    #[test]
    fn theme_tokens_use_micro_bevels_hairlines_and_a_single_accent() {
        assert_eq!(CORNER_RADIUS, 2);
        assert_eq!(RECT_RADIUS, 2.0);
        assert_eq!(HAIRLINE, 1.0);
        for tokens in [ThemeTokens::LIGHT, ThemeTokens::DARK] {
            assert!(tokens.dot_grid.a() > 0);
            assert_ne!(tokens.dot_grid, tokens.canvas);
            assert_ne!(tokens.accent, tokens.accent_dark);
            assert!(tokens.focus_ring == tokens.accent || tokens.focus_ring == tokens.accent_dark);
            assert!(tokens.border.a() > 0);
        }
        let visuals = AgentApp::visuals();
        assert_eq!(visuals.warn_fg_color, ThemeTokens::LIGHT.warning);
        assert_eq!(visuals.selection.bg_fill, ThemeTokens::LIGHT.selection_bg);
        assert_eq!(visuals.selection.stroke.color, ThemeTokens::LIGHT.ink);
        assert_eq!(visuals.window_shadow, egui::Shadow::NONE);
        assert_eq!(visuals.popup_shadow, egui::Shadow::NONE);
        assert_eq!(visuals.window_corner_radius, egui::CornerRadius::same(2));
    }

    #[test]
    fn every_semantic_icon_has_a_glyph_in_the_installed_fonts() {
        use crate::ui::icons::Glyph;
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label("icon font warmup");
            });
        });
        let variants = [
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
        ];
        for glyph in variants {
            let ch = glyph.ch().chars().next().expect("glyph char");
            assert!(
                ctx.fonts(
                    |fonts| fonts.has_glyph(&crate::ui::icons::font(crate::ui::icons::SIZE), ch)
                ),
                "icon font is missing a glyph for {glyph:?}"
            );
            assert!(
                ctx.fonts(
                    |fonts| fonts.has_glyph(&egui::FontId::new(BODY_SIZE, semibold_family()), ch)
                ),
                "semibold text fallback is missing {glyph:?}"
            );
        }
    }

    #[test]
    fn theme_preference_resolves_light_dark_and_system() {
        use crate::settings::ThemePreference;
        assert_eq!(
            resolve_theme(ThemePreference::System, false),
            ResolvedTheme::Light
        );
        assert_eq!(
            resolve_theme(ThemePreference::System, true),
            ResolvedTheme::Dark
        );
        assert_eq!(
            resolve_theme(ThemePreference::Light, true),
            ResolvedTheme::Light
        );
        assert_eq!(
            resolve_theme(ThemePreference::Dark, false),
            ResolvedTheme::Dark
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
        assert_eq!(
            paths.last().unwrap().file_name().unwrap(),
            "simsun.ttc",
            "serif SimSun should stay a last-resort fallback"
        );
    }

    #[test]
    fn windows_cjk_fonts_fall_back_to_the_default_font_directory() {
        let paths = windows_cjk_candidates(None);
        assert_eq!(paths[0].file_name().unwrap(), "msyh.ttc");
        assert_eq!(paths[0].parent().unwrap().file_name().unwrap(), "Fonts");
    }

    #[test]
    fn windows_bold_cjk_prefers_yahei_bold_then_simhei() {
        let root = Path::new("C:\\Windows");
        let paths = windows_cjk_bold_candidates(Some(root));
        assert_eq!(paths[0].file_name().unwrap(), "msyhbd.ttc");
        assert_eq!(paths[1].file_name().unwrap(), "simhei.ttf");
        let fallback = windows_cjk_bold_candidates(None);
        assert_eq!(fallback[0].parent().unwrap().file_name().unwrap(), "Fonts");
    }

    #[test]
    fn semantic_type_roles_match_the_shared_scale() {
        let expectations = [
            (TypeRole::HeroCode, 36.0, 44.0),
            (TypeRole::PageTitle, 26.0, 32.0),
            (TypeRole::ModalTitle, 20.0, 26.0),
            (TypeRole::SectionTitle, 15.0, 22.0),
            (TypeRole::Body, 14.0, 21.0),
            (TypeRole::BodyMuted, 14.0, 21.0),
            (TypeRole::Label, 12.5, 18.0),
            (TypeRole::Caption, 12.0, 18.0),
            (TypeRole::Mono, 13.0, 19.0),
            (TypeRole::MonoLog, 12.0, 17.5),
        ];
        for (role, size, line_height) in expectations {
            let spec = role.spec();
            assert_eq!(spec.size, size, "{role:?}");
            assert_eq!(spec.line_height, line_height, "{role:?}");
            assert!(spec.size >= 11.5, "{role:?} below readability floor");
        }
        assert_eq!(PROSE_MAX_WIDTH, 580.0);
        assert_eq!(TypeRole::Body.spec().color, ink());
        assert_eq!(TypeRole::BodyMuted.spec().color, muted_tone());
        assert_eq!(
            [SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_6],
            [4.0, 8.0, 12.0, 16.0, 20.0, 24.0]
        );
        assert_eq!(ControlSize::Compact.height(), 26.0);
        assert_eq!(ControlSize::Standard.height(), 34.0);
        assert_eq!(ControlSize::Prominent.height(), 40.0);
        assert_eq!(ControlSize::Compact.font_size(), 12.5);
        assert_eq!(ControlSize::Standard.font_size(), 13.5);
        assert_eq!(ControlSize::Prominent.font_size(), 14.0);
    }

    #[test]
    fn body_helper_uses_body_ink_role() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.label(body("body ink"));
            });
        });
        fn find_color(shape: &egui::Shape) -> Option<egui::Color32> {
            match shape {
                egui::Shape::Text(text) if text.galley.text() == "body ink" => text
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|section| section.format.color),
                egui::Shape::Vec(shapes) => shapes.iter().find_map(find_color),
                _ => None,
            }
        }
        let color = output
            .shapes
            .iter()
            .find_map(|clipped| find_color(&clipped.shape))
            .expect("body text shape");
        assert_eq!(color, ink());
    }

    #[test]
    fn install_style_disables_global_text_selection() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        assert!(!ctx.style().interaction.selectable_labels);
        assert_eq!(ctx.style().spacing.interact_size.y, 24.0);
    }

    #[test]
    fn ellipsized_galleys_fit_real_pixel_budget() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for (text, max_width) in [
                    ("这是一个非常非常长的中文设备名称", 90.0_f32),
                    (
                        "Portrait workstation with a very long descriptive name",
                        120.0,
                    ),
                ] {
                    let galley = ellipsize_galley(
                        ui.painter(),
                        text,
                        egui::FontId::proportional(BODY_SIZE),
                        ink(),
                        max_width,
                    );
                    assert!(
                        galley.size().x <= max_width + 0.5,
                        "{text:?} rendered at {} > {max_width}",
                        galley.size().x
                    );
                    assert!(galley.text().ends_with('…'), "{:?}", galley.text());
                }
                let full = ellipsize_galley(
                    ui.painter(),
                    "Short",
                    egui::FontId::proportional(BODY_SIZE),
                    ink(),
                    500.0,
                );
                assert_eq!(full.text(), "Short");
                assert!(
                    ellipsize_galley(
                        ui.painter(),
                        "Hidden",
                        egui::FontId::proportional(BODY_SIZE),
                        ink(),
                        0.0,
                    )
                    .text()
                    .is_empty()
                );
            });
        });
    }
}
