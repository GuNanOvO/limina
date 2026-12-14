use eframe::egui;

use crate::i18n::{Key, t};
use crate::ui::theme::*;

fn capability_label(value: limina_ipc::Support) -> &'static str {
    match value {
        limina_ipc::Support::Available => t(Key::CapabilitiesAvailable),
        limina_ipc::Support::Limited => t(Key::CapabilitiesLimited),
        limina_ipc::Support::Unsupported => t(Key::CapabilitiesUnsupported),
        limina_ipc::Support::Unverified => t(Key::CapabilitiesUnverified),
    }
}

fn capability_platform(value: limina_ipc::Platform) -> &'static str {
    match value {
        limina_ipc::Platform::Linux => t(Key::CapabilitiesLinux),
        limina_ipc::Platform::Windows => t(Key::CapabilitiesWindows),
        limina_ipc::Platform::MacOs => t(Key::CapabilitiesMacos),
    }
}

pub(super) fn section(ui: &mut egui::Ui) {
    egui::Frame::new()
        .fill(CANVAS)
        .stroke(egui::Stroke::new(1.5_f32, INK))
        .corner_radius(0)
        .inner_margin(egui::Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(label(t(Key::CapabilitiesTitle)));
            ui.add_space(4.0);
            ui.label(muted(t(Key::CapabilitiesDescription), 10.0));
            ui.add_space(8.0);
            for row in limina_ipc::capability_matrix() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(semibold(capability_platform(row.platform), 11.0));
                    ui.label(muted(
                        format!(
                            "{}: {} | {}: {} | {}: {}",
                            t(Key::CapabilitiesDesktop),
                            capability_label(row.ordinary_desktop),
                            t(Key::CapabilitiesLock),
                            capability_label(row.lock_screen),
                            t(Key::CapabilitiesUac),
                            capability_label(row.uac_secure_desktop)
                        ),
                        10.0,
                    ));
                    let supported = [
                        row.ordinary_desktop,
                        row.lock_screen,
                        row.uac_secure_desktop,
                    ]
                    .iter()
                    .any(|state| *state != limina_ipc::Support::Unsupported);
                    if supported && !row.hardware_verified {
                        ui.label(muted(
                            format!("({})", t(Key::CapabilitiesHardwarePending)),
                            9.0,
                        ));
                    }
                });
            }
            ui.add_space(6.0);
            ui.label(muted(t(Key::CapabilitiesNote), 10.0));
        });
}
