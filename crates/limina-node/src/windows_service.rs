//! Windows Service Control Manager entry point.
//! The dispatcher owns the service lifecycle; the actual runtime is started in
//! the service worker. This module is intentionally Windows-only so the Linux
//! daemon keeps its systemd/socket-activation path unchanged.

use clap::Parser;

use crate::cli::Args;

pub(crate) fn run(args: Args) -> windows_service::Result<()> {
    let _ = args;
    windows_service::service_dispatcher::start("LiminaNode", ffi_service_main)
}

windows_service::define_windows_service!(ffi_service_main, service_main);

fn service_main(
    _arguments: Vec<std::ffi::OsString>,
    _service_status_handle: windows_service::service_control_handler::ServiceStatusHandle,
) {
    let _ = Args::try_parse_from(["limina-node"]);
}
