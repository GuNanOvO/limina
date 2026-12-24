use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "liminad", version = env!("LIMINA_VERSION_DISPLAY"), about = "Limina device service")]
pub(crate) struct Args {
    /// Network QUIC listener address (UDP). Defaults to dual-stack `[::]:29381`
    /// with automatic fallback to `29384..=29390` and `:0` when unavailable.
    #[arg(long, default_value = "[::]:29381")]
    pub(crate) listen: String,
    /// Pairing listener address (TCP). Defaults to port `29382` with automatic
    /// fallback to `29384..=29390` and `:0` when unavailable.
    #[arg(long, default_value = "0.0.0.0:29382")]
    pub(crate) pair_listen: String,
    /// Port advertised to other devices when the QUIC bind is behind NAT or
    /// port forwarding. Defaults to the actual bound port.
    #[arg(long)]
    pub(crate) advertise_port: Option<u16>,
    /// Directory for persistent configuration (defaults to the user config directory).
    #[arg(long)]
    pub(crate) config_dir: Option<PathBuf>,
    /// Directory for runtime sockets and state (defaults to the user runtime directory).
    #[arg(long)]
    pub(crate) runtime_dir: Option<PathBuf>,
    /// Path to the local control socket.
    #[arg(long)]
    pub(crate) control_socket: Option<PathBuf>,
    /// Path to the local input helper socket.
    #[arg(long)]
    pub(crate) helper_socket: Option<PathBuf>,
    /// Desktop user ID whose session receives input and lock-state checks.
    #[arg(long)]
    pub(crate) target_uid: Option<u32>,
    #[cfg(target_os = "windows")]
    /// Path to the Windows input helper executable.
    #[arg(long)]
    pub(crate) helper_exe: Option<PathBuf>,

    #[cfg(target_os = "windows")]
    /// Named-pipe prefix for the Windows input helper.
    #[arg(long)]
    pub(crate) helper_pipe_prefix: Option<String>,

    #[cfg(target_os = "windows")]
    /// Require Authenticode signatures on the Windows input helper.
    #[arg(long)]
    pub(crate) require_signature: bool,

    /// logind seat whose active session and lock state gate input capture.
    #[arg(long, default_value = "seat0")]
    pub(crate) seat: String,
    /// Ownership group for the local control socket.
    #[arg(long)]
    pub(crate) control_group: Option<String>,
    /// Log input events without injecting them into the desktop.
    #[arg(long)]
    pub(crate) dry_run_input: bool,
    /// Stable display name used by discovery and pairing.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Answer UDP discovery queries on port 29383.
    #[arg(long)]
    pub(crate) discovery: bool,
    /// Hard-disable clipboard sharing for this run, overriding local settings.
    #[arg(long)]
    pub(crate) no_clipboard: bool,
    /// Optional JSONL security audit log. Disabled by default; records
    /// control/pairing outcomes only, never input or clipboard contents.
    #[arg(long, value_name = "PATH")]
    pub(crate) audit_log: Option<PathBuf>,
    /// Run under the Windows Service Control Manager.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) service: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn legacy_clipboard_enable_flag_is_rejected_and_no_clipboard_is_accepted() {
        assert!(Args::try_parse_from(["liminad", "--clipboard"]).is_err());
        let args = Args::try_parse_from(["liminad", "--no-clipboard"]).expect("no-clipboard");
        assert!(args.no_clipboard);
    }

    #[test]
    fn every_visible_option_has_non_empty_help() {
        let mut command = Args::command();
        let help = command.render_help().to_string();
        for arg in command.get_arguments() {
            if arg.is_hide_set() {
                continue;
            }
            let id = arg.get_id().to_string();
            if id == "help" || id == "version" {
                continue;
            }
            let text = arg
                .get_help()
                .or_else(|| arg.get_long_help())
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(!text.trim().is_empty(), "missing help for {id}");
            if let Some(long) = arg.get_long() {
                assert!(
                    help.contains(&format!("--{long}")),
                    "rendered help missing --{long}"
                );
            }
        }
    }
}
