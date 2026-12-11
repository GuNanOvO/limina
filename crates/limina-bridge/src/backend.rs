//! Desktop backend selection.
//! Routing is a pure function of the command line and the session environment
//! so it can be tested without a display server.

use clap::ValueEnum;

/// Backend requested on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    /// Detect the session, then pick X11, KWin, layer-shell, or none.
    Auto,
    /// KWin D-Bus script bridge.
    Kwin,
    /// X11 XRandR pointer bridge.
    X11,
    /// Wayland layer-shell edge bridge.
    LayerShell,
    /// GNOME Shell extension D-Bus bridge.
    Gnome,
    /// Headless wait for SIGTERM/Ctrl-C, without D-Bus or X11.
    None,
}

/// Backend the bridge actually runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveBackend {
    Kwin,
    X11,
    LayerShell,
    Gnome,
    None,
}

/// Why the effective backend was selected; used for the startup log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteReason {
    Explicit,
    X11Flag,
    X11Session,
    KdeDesktop,
    GnomeDesktop,
    LayerShellDesktop,
    UnsupportedDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub backend: EffectiveBackend,
    pub reason: RouteReason,
}

impl Resolution {
    const fn new(backend: EffectiveBackend, reason: RouteReason) -> Self {
        Self { backend, reason }
    }
}

/// Resolve the requested backend. An explicit `--backend` wins over automatic
/// detection, and the legacy `--x11` alias wins over both.
pub fn resolve_backend(
    requested: Backend,
    x11_flag: bool,
    session_type: Option<&str>,
    current_desktop: Option<&str>,
) -> Resolution {
    if x11_flag {
        return Resolution::new(EffectiveBackend::X11, RouteReason::X11Flag);
    }
    match requested {
        Backend::Auto => {
            if is_x11_session(session_type) {
                Resolution::new(EffectiveBackend::X11, RouteReason::X11Session)
            } else if is_kde_desktop(current_desktop) {
                Resolution::new(EffectiveBackend::Kwin, RouteReason::KdeDesktop)
            } else if is_gnome_desktop(current_desktop) {
                Resolution::new(EffectiveBackend::Gnome, RouteReason::GnomeDesktop)
            } else if is_layer_shell_desktop(current_desktop) {
                Resolution::new(EffectiveBackend::LayerShell, RouteReason::LayerShellDesktop)
            } else {
                Resolution::new(EffectiveBackend::None, RouteReason::UnsupportedDesktop)
            }
        }
        Backend::Kwin => Resolution::new(EffectiveBackend::Kwin, RouteReason::Explicit),
        Backend::X11 => Resolution::new(EffectiveBackend::X11, RouteReason::Explicit),
        Backend::LayerShell => Resolution::new(EffectiveBackend::LayerShell, RouteReason::Explicit),
        Backend::Gnome => Resolution::new(EffectiveBackend::Gnome, RouteReason::Explicit),
        Backend::None => Resolution::new(EffectiveBackend::None, RouteReason::Explicit),
    }
}

fn is_x11_session(session_type: Option<&str>) -> bool {
    session_type.is_some_and(|value| value.eq_ignore_ascii_case("x11"))
}

fn is_kde_desktop(current_desktop: Option<&str>) -> bool {
    current_desktop.is_some_and(|value| {
        value.split(':').any(|part| {
            let part = part.trim();
            part.eq_ignore_ascii_case("kde") || part.eq_ignore_ascii_case("plasma")
        })
    })
}

/// GNOME Shell (including Ubuntu and other derived sessions) runs the
/// extension that owns the bridge D-Bus name.
fn is_gnome_desktop(current_desktop: Option<&str>) -> bool {
    current_desktop.is_some_and(|value| {
        value
            .split(':')
            .any(|part| part.trim().eq_ignore_ascii_case("gnome"))
    })
}

/// Desktops whose Wayland compositor implements `zwlr_layer_shell_v1`.
/// Layer-shell is a wlroots protocol, but several independent compositors
/// implement it for panels and overlays. GNOME/Mutter and KWin do not, and are
/// routed to their dedicated D-Bus backends.
fn is_layer_shell_desktop(current_desktop: Option<&str>) -> bool {
    current_desktop.is_some_and(|value| {
        value.split(':').any(|part| {
            let part = part.trim();
            [
                "hyprland",
                "sway",
                "swayfx",
                "wayfire",
                "river",
                "labwc",
                "lxqt",
                "xfce",
                "cosmic",
                "niri",
                "treeland",
                "deepin",
                "dde",
                "gamescope",
            ]
            .iter()
            .any(|known| part.eq_ignore_ascii_case(known))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(
        requested: Backend,
        x11_flag: bool,
        session_type: Option<&str>,
        current_desktop: Option<&str>,
    ) -> Resolution {
        resolve_backend(requested, x11_flag, session_type, current_desktop)
    }

    #[test]
    fn explicit_backend_wins_over_environment() {
        for (requested, backend) in [
            (Backend::Kwin, EffectiveBackend::Kwin),
            (Backend::X11, EffectiveBackend::X11),
            (Backend::LayerShell, EffectiveBackend::LayerShell),
            (Backend::Gnome, EffectiveBackend::Gnome),
            (Backend::None, EffectiveBackend::None),
        ] {
            let resolution = resolve(requested, false, Some("wayland"), Some("GNOME"));
            assert_eq!(resolution.backend, backend, "requested {requested:?}");
            assert_eq!(resolution.reason, RouteReason::Explicit);
        }
    }

    #[test]
    fn explicit_layer_shell_is_selected_on_any_desktop() {
        for desktop in ["GNOME", "KDE", "sway", "unknown"] {
            let resolution = resolve(Backend::LayerShell, false, Some("wayland"), Some(desktop));
            assert_eq!(resolution.backend, EffectiveBackend::LayerShell);
            assert_eq!(resolution.reason, RouteReason::Explicit);
        }
    }

    #[test]
    fn legacy_x11_flag_forces_x11_over_every_backend() {
        for requested in [
            Backend::Auto,
            Backend::Kwin,
            Backend::X11,
            Backend::LayerShell,
            Backend::Gnome,
            Backend::None,
        ] {
            let resolution = resolve(requested, true, Some("wayland"), Some("GNOME"));
            assert_eq!(resolution.backend, EffectiveBackend::X11);
            assert_eq!(resolution.reason, RouteReason::X11Flag);
        }
    }

    #[test]
    fn auto_uses_x11_for_an_x11_session() {
        let resolution = resolve(Backend::Auto, false, Some("x11"), Some("GNOME"));
        assert_eq!(resolution.backend, EffectiveBackend::X11);
        assert_eq!(resolution.reason, RouteReason::X11Session);
    }

    #[test]
    fn auto_prefers_x11_over_kde() {
        let resolution = resolve(Backend::Auto, false, Some("X11"), Some("KDE"));
        assert_eq!(resolution.backend, EffectiveBackend::X11);
        assert_eq!(resolution.reason, RouteReason::X11Session);
    }

    #[test]
    fn auto_prefers_x11_over_layer_shell_desktops() {
        let resolution = resolve(Backend::Auto, false, Some("x11"), Some("sway"));
        assert_eq!(resolution.backend, EffectiveBackend::X11);
        assert_eq!(resolution.reason, RouteReason::X11Session);
    }

    #[test]
    fn auto_uses_kwin_on_kde_desktops() {
        for desktop in ["KDE", "KDE:Plasma", "plasma", "plasma:wayland"] {
            let resolution = resolve(Backend::Auto, false, Some("wayland"), Some(desktop));
            assert_eq!(
                resolution.backend,
                EffectiveBackend::Kwin,
                "desktop {desktop}"
            );
            assert_eq!(resolution.reason, RouteReason::KdeDesktop);
        }
    }

    #[test]
    fn auto_uses_gnome_on_gnome_desktops() {
        for desktop in [
            "GNOME",
            "gnome",
            "ubuntu:GNOME",
            "GNOME-Classic:GNOME",
            "pop:GNOME",
        ] {
            let resolution = resolve(Backend::Auto, false, Some("wayland"), Some(desktop));
            assert_eq!(
                resolution.backend,
                EffectiveBackend::Gnome,
                "desktop {desktop}"
            );
            assert_eq!(resolution.reason, RouteReason::GnomeDesktop);
        }
    }

    #[test]
    fn auto_prefers_x11_over_gnome() {
        let resolution = resolve(Backend::Auto, false, Some("x11"), Some("ubuntu:GNOME"));
        assert_eq!(resolution.backend, EffectiveBackend::X11);
        assert_eq!(resolution.reason, RouteReason::X11Session);
    }

    #[test]
    fn auto_falls_back_to_none_on_unsupported_wayland() {
        let resolution = resolve(Backend::Auto, false, Some("wayland"), Some("MATE"));
        assert_eq!(resolution.backend, EffectiveBackend::None);
        assert_eq!(resolution.reason, RouteReason::UnsupportedDesktop);
    }

    #[test]
    fn auto_falls_back_to_none_without_session_metadata() {
        let resolution = resolve(Backend::Auto, false, None, None);
        assert_eq!(resolution.backend, EffectiveBackend::None);
        assert_eq!(resolution.reason, RouteReason::UnsupportedDesktop);
    }

    #[test]
    fn auto_uses_layer_shell_on_known_compatible_desktops() {
        for desktop in [
            "Hyprland",
            "sway",
            "SwayFX",
            "Wayfire",
            "river",
            "labwc",
            "LXQt",
            "XFCE",
            "COSMIC",
            "niri",
            "Treeland",
            "Deepin",
            "DDE",
            "gamescope",
            "Hyprland:wlroots",
        ] {
            let resolution = resolve(Backend::Auto, false, Some("wayland"), Some(desktop));
            assert_eq!(
                resolution.backend,
                EffectiveBackend::LayerShell,
                "desktop {desktop}"
            );
            assert_eq!(resolution.reason, RouteReason::LayerShellDesktop);
        }
    }

    #[test]
    fn auto_falls_back_to_none_on_other_wayland_desktops() {
        for desktop in ["X-Cinnamon", "MATE", "unknown"] {
            let resolution = resolve(Backend::Auto, false, Some("wayland"), Some(desktop));
            assert_eq!(
                resolution.backend,
                EffectiveBackend::None,
                "desktop {desktop}"
            );
            assert_eq!(resolution.reason, RouteReason::UnsupportedDesktop);
        }
    }
}
