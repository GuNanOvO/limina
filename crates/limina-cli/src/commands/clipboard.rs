use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{
    ClipboardPendingOfferView, ClipboardTransferView, Command, SettingsPatch, Status,
};
use limina_proto::ClipboardMode;

use crate::cli::{ClipboardCommand, ClipboardModeArg};
use crate::support::{
    fail_for, fetch_status_detailed, hex, json_or_fail, send_reply, short_id, yes_no,
};

pub(crate) fn clipboard_command(socket: &Path, action: ClipboardCommand) -> ExitCode {
    match action {
        ClipboardCommand::Accept { offer_id, json } => {
            clipboard_offer_reply(socket, true, offer_id.as_deref(), json)
        }
        ClipboardCommand::Decline { offer_id, json } => {
            clipboard_offer_reply(socket, false, offer_id.as_deref(), json)
        }
        ClipboardCommand::Status { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                if json {
                    json_or_fail(&clipboard_status_json(&status))
                } else {
                    for line in clipboard_status_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        ClipboardCommand::Set {
            mode,
            auto_file_mib,
            max_file_mib,
            json,
        } => {
            if mode.is_none() && auto_file_mib.is_none() && max_file_mib.is_none() {
                return fail_for(
                    json,
                    "clipboard set requires --mode, --auto-file-mib, or --max-file-mib",
                );
            }
            let patch = SettingsPatch {
                clipboard_mode: mode.map(ClipboardModeArg::proto),
                clipboard_auto_file_mib: auto_file_mib,
                clipboard_max_file_mib: max_file_mib,
                ..SettingsPatch::default()
            };
            send_reply(socket, &Command::UpdateSettings { patch }, json)
        }
    }
}

fn clipboard_offer_reply(
    socket: &Path,
    accept: bool,
    offer_id: Option<&str>,
    json: bool,
) -> ExitCode {
    let offer_id = match offer_id {
        Some(text) => match parse_offer_id(text) {
            Ok(id) => Some(id),
            Err(err) => return fail_for(json, err),
        },
        None => None,
    };
    let command = if accept {
        Command::ClipboardAcceptOffer { offer_id }
    } else {
        Command::ClipboardDeclineOffer { offer_id }
    };
    send_reply(socket, &command, json)
}

fn clipboard_mode_label(mode: ClipboardMode) -> &'static str {
    match mode {
        ClipboardMode::All => "all",
        ClipboardMode::TextAndImage => "text-and-image",
        ClipboardMode::Off => "off",
    }
}

fn pending_offer_summary(offer: &ClipboardPendingOfferView) -> String {
    let peer_name = offer.peer_name.trim();
    let peer = if peer_name.is_empty() {
        short_id(&hex(&offer.peer_id.0)).to_owned()
    } else {
        peer_name.to_owned()
    };
    let skipped = if offer.skipped_symlinks == 0 {
        String::new()
    } else {
        format!(", {} symlinks skipped", offer.skipped_symlinks)
    };
    format!(
        "{peer}, {} entries, {} bytes{skipped}, offer {}",
        offer.entries,
        offer.total_bytes,
        hex(&offer.offer_id)
    )
}

fn transfer_summary(transfer: &ClipboardTransferView) -> String {
    let direction = if transfer.receiving {
        "receiving"
    } else {
        "sending"
    };
    format!(
        "{direction} {}% (offer {})",
        transfer.percent,
        hex(&transfer.offer_id)
    )
}

fn clipboard_status_lines(status: &Status) -> Vec<String> {
    let mut lines = vec![
        format!(
            "mode:            {}",
            clipboard_mode_label(status.clipboard_mode)
        ),
        format!("enabled:         {}", yes_no(status.clipboard_enabled)),
        format!(
            "hard_disabled:   {}",
            yes_no(status.clipboard_hard_disabled)
        ),
        format!("auto_file_mib:   {}", status.clipboard_auto_file_mib),
        format!("max_file_mib:    {}", status.clipboard_max_file_mib),
    ];
    if let Some(offer) = status.clipboard_pending_offer.as_ref() {
        lines.push(format!("pending_offer:   {}", pending_offer_summary(offer)));
    }
    if let Some(transfer) = status.clipboard_transfer.as_ref() {
        lines.push(format!("active_transfer: {}", transfer_summary(transfer)));
    }
    lines
}

fn clipboard_status_json(status: &Status) -> serde_json::Value {
    serde_json::json!({
        "mode": clipboard_mode_label(status.clipboard_mode),
        "enabled": status.clipboard_enabled,
        "hard_disabled": status.clipboard_hard_disabled,
        "auto_file_mib": status.clipboard_auto_file_mib,
        "max_file_mib": status.clipboard_max_file_mib,
        "pending_offer": status.clipboard_pending_offer,
        "transfer": status.clipboard_transfer,
    })
}

fn parse_offer_id(text: &str) -> Result<[u8; 16], String> {
    let trimmed = text.trim();
    if trimmed.len() != 32 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("offer id must be 32 hexadecimal characters".to_owned());
    }
    let mut id = [0u8; 16];
    let pairs = trimmed.as_bytes().as_chunks::<2>().0;
    for (slot, pair) in id.iter_mut().zip(pairs) {
        let part = std::str::from_utf8(pair).map_err(|_| "offer id is not valid hex".to_owned())?;
        *slot = u8::from_str_radix(part, 16).map_err(|_| "offer id is not valid hex".to_owned())?;
    }
    if id == [0u8; 16] {
        return Err("offer id must not be zero".to_owned());
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::PeerId;

    fn sample_status() -> Status {
        Status {
            clipboard_mode: ClipboardMode::TextAndImage,
            clipboard_enabled: false,
            clipboard_hard_disabled: true,
            clipboard_auto_file_mib: 512,
            clipboard_max_file_mib: 1024,
            clipboard_pending_offer: Some(ClipboardPendingOfferView {
                offer_id: [4; 16],
                peer_id: PeerId([5; 16]),
                peer_name: "desk".to_owned(),
                entries: 3,
                total_bytes: 4096,
                skipped_symlinks: 1,
                names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
            }),
            clipboard_transfer: Some(ClipboardTransferView {
                transfer_id: [6; 16],
                peer_id: PeerId([5; 16]),
                offer_id: [4; 16],
                receiving: true,
                percent: 42,
                cancellable: true,
                error: None,
                completed: false,
                bytes_per_second: None,
                names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
            }),
            ..Status::default()
        }
    }

    #[test]
    fn status_reports_policy_and_active_state() {
        let status = sample_status();
        let value = clipboard_status_json(&status);
        assert_eq!(value["mode"], "text-and-image");
        assert_eq!(value["enabled"], false);
        assert_eq!(value["hard_disabled"], true);
        assert_eq!(value["auto_file_mib"], 512);
        assert_eq!(value["max_file_mib"], 1024);
        assert_eq!(value["pending_offer"]["peer_name"], "desk");
        assert_eq!(value["transfer"]["percent"], 42);

        let lines = clipboard_status_lines(&status).join("\n");
        assert!(lines.contains("mode:            text-and-image"));
        assert!(lines.contains("enabled:         no"));
        assert!(lines.contains("hard_disabled:   yes"));
        assert!(lines.contains("auto_file_mib:   512"));
        assert!(lines.contains("max_file_mib:    1024"));
        assert!(lines.contains(
            "pending_offer:   desk, 3 entries, 4096 bytes, 1 symlinks skipped, offer 040404"
        ));
        assert!(lines.contains("active_transfer: receiving 42% (offer 040404"));
    }

    #[test]
    fn status_omits_absent_offer_and_transfer() {
        let status = Status::default();
        let value = clipboard_status_json(&status);
        assert_eq!(value["mode"], "all");
        assert_eq!(value["enabled"], true);
        assert_eq!(value["hard_disabled"], false);
        assert_eq!(value["auto_file_mib"], 128);
        assert_eq!(value["max_file_mib"], 2048);
        assert!(value["pending_offer"].is_null());
        assert!(value["transfer"].is_null());
        let lines = clipboard_status_lines(&status).join("\n");
        assert!(lines.contains("mode:            all"));
        assert!(lines.contains("enabled:         yes"));
        assert!(lines.contains("hard_disabled:   no"));
        assert!(!lines.contains("pending_offer"));
        assert!(!lines.contains("active_transfer"));
    }
}
