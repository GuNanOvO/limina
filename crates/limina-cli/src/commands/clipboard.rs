use std::path::Path;
use std::process::ExitCode;

use limina_ipc::Command;

use crate::cli::ClipboardCommand;
use crate::support::{fail_for, send_reply};

pub(crate) fn clipboard_command(socket: &Path, action: ClipboardCommand) -> ExitCode {
    let (accept, offer_id, json) = match action {
        ClipboardCommand::Accept { offer_id, json } => (true, offer_id, json),
        ClipboardCommand::Decline { offer_id, json } => (false, offer_id, json),
    };
    let offer_id = match offer_id.as_deref() {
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
