use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(name = "liminad", version, about = "Limina symmetric node daemon")]
pub(crate) struct Args {
    /// Mesh listener address.
    #[arg(long, default_value = "0.0.0.0:7381")]
    pub(crate) listen: String,
    /// Pairing listener address.
    #[arg(long, default_value = "0.0.0.0:7382")]
    pub(crate) pair_listen: String,
    /// Authenticated pointer-only UDP fast path bind port. 0 disables it.
    #[arg(long, default_value_t = limina_mesh::POINTER_UDP_PORT)]
    pub(crate) udp_port: u16,
    /// Port advertised to peers when the UDP bind is behind NAT/port
    /// forwarding. Defaults to the bound port.
    #[arg(long)]
    pub(crate) udp_advertise_port: Option<u16>,
    #[arg(long)]
    pub(crate) config_dir: Option<PathBuf>,
    #[arg(long)]
    pub(crate) runtime_dir: Option<PathBuf>,
    #[arg(long)]
    pub(crate) control_socket: Option<PathBuf>,
    #[arg(long)]
    pub(crate) helper_socket: Option<PathBuf>,
    #[arg(long)]
    pub(crate) target_uid: Option<u32>,
    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) helper_exe: Option<PathBuf>,

    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) helper_pipe_prefix: Option<String>,

    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) require_signature: bool,

    /// logind seat whose active session and lock state gate input capture.
    #[arg(long, default_value = "seat0")]
    pub(crate) seat: String,
    #[arg(long)]
    pub(crate) control_group: Option<String>,
    #[arg(long)]
    pub(crate) dry_run_input: bool,
    /// Stable display name used by discovery and pairing.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Answer UDP discovery queries on port 7384.
    #[arg(long)]
    pub(crate) discovery: bool,
    /// Enable clipboard sharing with paired peers. Off by default.
    #[arg(long)]
    pub(crate) clipboard: bool,
    /// Run under the Windows Service Control Manager.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) service: bool,
}
