//! Optional structured security audit log.
//!
//! The log is deliberately schema-only: callers pass operation names,
//! outcomes, reply codes, and public peer ids. They never pass command
//! payloads, clipboard data, input events, pairing codes, addresses, or error
//! strings, so a user-entered secret cannot reach the file through this path.
//!
//! The log is disabled unless `--audit-log <PATH>` is supplied. Each record is
//! one JSON object per line. Files are opened `O_NOFOLLOW`, mode `0600` on
//! Unix, and rotate once at 4 MiB to `<path>.1`; only one writer exists in the
//! node process. The packaged service is a singleton; sharing one audit path
//! between multiple `liminad` processes is unsupported.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use limina_ipc::{Command, Reply, ReplyCode};
use limina_proto::PeerId;
use serde::Serialize;

pub(crate) const MAX_AUDIT_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const SCHEMA: &str = "limina.audit.v1";

pub(crate) struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
    inner: Mutex<Inner>,
}

struct Inner {
    file: File,
    bytes: u64,
}

#[derive(Serialize)]
struct AuditEvent<'a> {
    schema: &'static str,
    ts_ms: u64,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<&'a str>,
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer: Option<String>,
}

impl AuditLog {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_limit(path, MAX_AUDIT_BYTES)
    }

    fn open_with_limit(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--audit-log must be an absolute path",
            ));
        }
        if let Ok(metadata) = fs::symlink_metadata(path)
            && metadata.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to open an audit log through a symlink",
            ));
        }
        let file = open_private(path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes: max_bytes.max(256),
            inner: Mutex::new(Inner { file, bytes }),
        })
    }

    pub(crate) fn control_start(&self, operation: &str) -> io::Result<()> {
        self.write(AuditEvent {
            schema: SCHEMA,
            ts_ms: now_ms(),
            event: "control.command",
            operation: Some(operation),
            outcome: "started",
            code: None,
            reason: None,
            peer: None,
        })
    }

    pub(crate) fn pairing_start(&self, direction: &str) -> io::Result<()> {
        self.write(AuditEvent {
            schema: SCHEMA,
            ts_ms: now_ms(),
            event: "pairing",
            operation: Some(direction),
            outcome: "started",
            code: None,
            reason: None,
            peer: None,
        })
    }

    pub(crate) fn control_command(
        &self,
        operation: &str,
        outcome: &str,
        code: Option<ReplyCode>,
    ) -> io::Result<()> {
        self.write(AuditEvent {
            schema: SCHEMA,
            ts_ms: now_ms(),
            event: "control.command",
            operation: Some(operation),
            outcome,
            code: code.map(reply_code_name),
            reason: None,
            peer: None,
        })
    }

    pub(crate) fn control_rejected(&self, reason: &str) -> io::Result<()> {
        self.write(AuditEvent {
            schema: SCHEMA,
            ts_ms: now_ms(),
            event: "control.reject",
            operation: None,
            outcome: "rejected",
            code: None,
            reason: Some(reason),
            peer: None,
        })
    }

    pub(crate) fn pairing(
        &self,
        direction: &str,
        outcome: &str,
        peer: Option<PeerId>,
        reason: Option<&str>,
    ) -> io::Result<()> {
        self.write(AuditEvent {
            schema: SCHEMA,
            ts_ms: now_ms(),
            event: "pairing",
            operation: Some(direction),
            outcome,
            code: None,
            reason,
            peer: peer.map(|peer| limina_node::hex(&peer.0)),
        })
    }

    fn write(&self, event: AuditEvent<'_>) -> io::Result<()> {
        let mut line = serde_json::to_vec(&event).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("audit log mutex poisoned"))?;
        if inner.bytes > 0 && inner.bytes + line.len() as u64 > self.max_bytes {
            rotate(&self.path, &mut inner)?;
        }
        inner.file.write_all(&line)?;
        inner.file.flush()?;
        inner.file.sync_data()?;
        inner.bytes = inner.bytes.saturating_add(line.len() as u64);
        Ok(())
    }
}

fn open_private(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        if !parent.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "audit log parent directory does not exist",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(parent)?.permissions().mode();
            if mode & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "audit log parent directory must not be group/world writable (mode {mode:o})"
                    ),
                ));
            }
        }
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn rotate(path: &Path, inner: &mut Inner) -> io::Result<()> {
    let rotated = rotated_path(path);
    inner.file.sync_data()?;
    match fs::remove_file(&rotated) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::rename(path, &rotated)?;
    inner.file = open_private(path)?;
    inner.bytes = 0;
    Ok(())
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

fn reply_code_name(code: ReplyCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Security-relevant control operations. High-frequency status/edge traffic
/// and every clipboard/input payload are intentionally absent.
pub(crate) fn command_kind(command: &Command) -> Option<&'static str> {
    match command {
        Command::PairStart { .. } => Some("pair_start"),
        Command::PairConnect { .. } => Some("pair_connect"),
        Command::PairCancel => Some("pair_cancel"),
        Command::NetworkCreate { .. } => Some("network_create"),
        Command::NetworkActivate { .. } => Some("network_activate"),
        Command::NetworkLeave { .. } => Some("network_leave"),
        Command::NetworkClose { .. } => Some("network_close"),
        Command::NetworkRename { .. } => Some("network_rename"),
        Command::NetworkRemoveMember { .. } => Some("network_remove_member"),
        Command::SetTopology { .. } => Some("set_topology"),
        Command::SetDeviceName { .. } => Some("set_device_name"),
        Command::SetPeerPinnedAddress { .. } => Some("set_peer_pinned_address"),
        Command::SetEdgeSuppress { .. } => Some("set_edge_suppress"),
        Command::SetGameMode { .. } => Some("set_game_mode"),
        Command::ClipboardSubscribe => Some("clipboard_subscribe"),
        Command::DirectFileOfferSubscribe { .. } => Some("direct_file_offer_subscribe"),
        Command::DirectFileReceiveSubscribe => Some("direct_file_receive_subscribe"),
        Command::RespondDirectFileOffer { .. } => Some("respond_direct_file_offer"),
        Command::OpenBulkStream { .. } => Some("open_bulk_stream"),
        Command::CancelTransfer { .. } => Some("cancel_transfer"),
        Command::ReadNodeLog { .. } => Some("read_node_log"),
        Command::Away => Some("away"),
        Command::ResumeNetwork => Some("resume_network"),
        Command::TakeFocus => Some("take_focus"),
        Command::Operate { .. } => Some("operate"),
        Command::ReleaseTarget => Some("release_target"),
        Command::Capture { .. } => Some("capture"),
        Command::UpdateSettings { .. } => Some("update_settings"),
        Command::ReportTouchpadPrefs { .. } => Some("report_touchpad_prefs"),
        Command::Reconnect => Some("reconnect"),
        Command::PrepareQuit => Some("prepare_quit"),
        Command::Shutdown => Some("shutdown"),
        _ => None,
    }
}

pub(crate) fn outcome_of(reply: &Reply) -> &'static str {
    if reply.ok { "ok" } else { "rejected" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("private tempdir");
        dir
    }

    fn read_lines(path: &Path) -> Vec<serde_json::Value> {
        let mut text = String::new();
        File::open(path)
            .expect("open audit")
            .read_to_string(&mut text)
            .expect("read audit");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("audit line is JSON"))
            .collect()
    }

    #[test]
    fn audit_schema_is_jsonl_and_has_no_payload_fields() {
        let dir = private_tempdir();
        let path = dir.path().join("audit.jsonl");
        let audit = AuditLog::open_with_limit(&path, 4096).expect("open audit");
        audit.control_start("pair_connect").expect("command start");
        audit
            .control_command("pair_connect", "ok", None)
            .expect("command audit");
        audit
            .control_command("pair_connect", "rejected", Some(ReplyCode::PairingFailed))
            .expect("command audit");
        audit
            .pairing("inbound", "success", Some(PeerId([0xab; 16])), None)
            .expect("pairing audit");
        audit
            .control_rejected("exe_not_allowed")
            .expect("reject audit");
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["schema"], SCHEMA);
        assert_eq!(lines[0]["event"], "control.command");
        assert_eq!(lines[0]["operation"], "pair_connect");
        assert_eq!(lines[0]["outcome"], "started");
        assert_eq!(lines[2]["code"], "pairing_failed");
        assert_eq!(lines[3]["event"], "pairing");
        assert_eq!(lines[3]["peer"], limina_node::hex(&[0xab; 16]));
        assert_eq!(lines[4]["reason"], "exe_not_allowed");
        let serialized = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<String>();
        assert!(!serialized.contains("clipboard"));
        assert!(!serialized.contains("secret"));
    }

    #[test]
    fn audit_file_is_private_and_rotates_at_the_limit() {
        let dir = private_tempdir();
        let path = dir.path().join("audit.jsonl");
        let audit = AuditLog::open_with_limit(&path, 256).expect("open audit");
        for index in 0..12 {
            audit
                .control_command(
                    "capture",
                    if index % 2 == 0 { "ok" } else { "rejected" },
                    None,
                )
                .expect("write audit");
        }
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path)
                .expect("audit metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(rotated_path(&path).exists());
        assert!(!read_lines(&rotated_path(&path)).is_empty());
        assert!(!read_lines(&path).is_empty());
    }

    #[test]
    fn audit_open_rejects_relative_paths_and_symlinks() {
        assert!(AuditLog::open_with_limit(Path::new("relative.jsonl"), 4096).is_err());
        let _dir = private_tempdir();
        #[cfg(unix)]
        {
            let target = _dir.path().join("target.jsonl");
            fs::write(&target, b"").expect("target");
            let link = _dir.path().join("link.jsonl");
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            assert!(AuditLog::open_with_limit(&link, 4096).is_err());
        }

        #[cfg(unix)]
        {
            let open_dir = _dir.path().join("open");
            fs::create_dir(&open_dir).expect("open dir");
            fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o777)).expect("open mode");
            assert!(AuditLog::open_with_limit(&open_dir.join("audit.jsonl"), 4096).is_err());
        }
    }

    #[test]
    fn command_kind_excludes_input_and_clipboard_payloads() {
        let secret = "super-secret-clipboard";
        assert_eq!(
            command_kind(&Command::PairConnect {
                connect: "127.0.0.1:29382".to_owned(),
                code: secret.to_owned(),
                name: None,
                expected_peer_id: None,
                expected_session_id: None,
                intent: limina_ipc::PairingTarget::Auto,
            }),
            Some("pair_connect")
        );
        assert_eq!(command_kind(&Command::TakeFocus), Some("take_focus"));
        assert_eq!(
            command_kind(&Command::UpdateSettings {
                patch: limina_ipc::SettingsPatch::default()
            }),
            Some("update_settings")
        );
        assert_eq!(
            command_kind(&Command::ReportTouchpadPrefs {
                tap_to_click: true,
                natural_scroll: false,
            }),
            Some("report_touchpad_prefs")
        );
        assert_eq!(
            command_kind(&Command::SetPeerPinnedAddress {
                peer_id: "ab".repeat(16),
                address: Some("203.0.113.10:29381".to_owned()),
            }),
            Some("set_peer_pinned_address")
        );
        assert_eq!(
            command_kind(&Command::DirectFileOfferSubscribe {
                target_peer: "ab".repeat(16),
                offer_id: [1; 16],
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 1,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
            }),
            Some("direct_file_offer_subscribe")
        );
        assert_eq!(
            command_kind(&Command::DirectFileReceiveSubscribe),
            Some("direct_file_receive_subscribe")
        );
        assert_eq!(
            command_kind(&Command::RespondDirectFileOffer {
                offer_id: [1; 16],
                accepted: true,
                reason: None,
            }),
            Some("respond_direct_file_offer")
        );
    }

    #[test]
    fn pinned_address_audit_records_command_kind_without_address_payload() {
        let dir = private_tempdir();
        let path = dir.path().join("audit.jsonl");
        let audit = AuditLog::open_with_limit(&path, 4096).expect("open audit");
        audit
            .control_start("set_peer_pinned_address")
            .expect("start");
        audit
            .control_command("set_peer_pinned_address", "ok", None)
            .expect("finish");
        let text = fs::read_to_string(&path).expect("audit text");
        assert!(text.contains("\"operation\":\"set_peer_pinned_address\""));
        assert!(!text.contains("203.0.113.10:29381"));
    }

    #[test]
    fn reply_code_names_are_stable_snake_case() {
        assert_eq!(reply_code_name(ReplyCode::PairingFailed), "pairing_failed");
        assert_eq!(
            reply_code_name(ReplyCode::CommandTooLarge),
            "command_too_large"
        );
    }
}
