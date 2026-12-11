//! Windows Service Control Manager entry point.
//! The LocalSystem service owns the mesh and state; it never installs hooks or
//! calls `SendInput`. One helper per active interactive session owns the
//! low-level input backend. Session changes are delivered by the SCM and
//! also guarded by a periodic session scan so a missed notification cannot
//! leave a helper attached to the wrong desktop.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::Parser;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli::Args;

const SERVICE_NAME: &str = "LiminaNode";
const HELPER_PIPE: &str = r"\\.\pipe\limina-helper";
const HELPER_EXE: &str = "limina-helper.exe";

pub(crate) fn run(_args: Args) -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    let _ = run_service(arguments);
}

fn run_service(arguments: Vec<OsString>) -> windows_service::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let reconcile = Arc::new(AtomicBool::new(true));
    let handler_stop = Arc::clone(&stop);
    let handler_reconcile = Arc::clone(&reconcile);
    let event_handler = move |control| -> ServiceControlHandlerResult {
        match control {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                handler_stop.store(true, Ordering::Release);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::SessionChange(_) => {
                handler_reconcile.store(true, Ordering::Release);
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)?;
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StartPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 1,
        wait_hint: Duration::from_secs(10),
        process_id: None,
    })?;

    let mut argv = vec![OsString::from("limina-node")];
    argv.extend(arguments);
    if !argv.iter().any(|arg| arg == "--service") {
        argv.push(OsString::from("--service"));
    }
    let mut args = match Args::try_parse_from(argv) {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            return finish(&status_handle, ServiceExitCode::Win32(2));
        }
    };
    if args.helper_socket.is_none() {
        args.helper_socket = Some(PathBuf::from(HELPER_PIPE));
    }

    let helper_stop = Arc::clone(&stop);
    let helper_reconcile = Arc::clone(&reconcile);
    let helper_exe = args.helper_exe.clone();
    let supervisor = std::thread::Builder::new()
        .name("limina-session-helpers".to_owned())
        .spawn(move || supervise_helpers(helper_stop, helper_reconcile, helper_exe))
        .map_err(windows_service::Error::Winapi)?;

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            stop.store(true, Ordering::Release);
            let _ = supervisor.join();
            tracing::error!(%err, "Windows service runtime failed");
            return finish(&status_handle, ServiceExitCode::ServiceSpecific(1));
        }
    };
    let result = runtime.block_on(crate::runtime::run_with_shutdown(args, Arc::clone(&stop)));
    stop.store(true, Ordering::Release);
    let _ = supervisor.join();
    if let Err(err) = result {
        tracing::error!(%err, "Windows service runtime stopped with an error");
        return finish(&status_handle, ServiceExitCode::ServiceSpecific(1));
    }
    finish(&status_handle, ServiceExitCode::Win32(0))
}

fn finish(
    status_handle: &windows_service::service_control_handler::ServiceStatusHandle,
    exit_code: ServiceExitCode,
) -> windows_service::Result<()> {
    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })
}

fn supervise_helpers(
    stop: Arc<AtomicBool>,
    reconcile: Arc<AtomicBool>,
    helper_exe: Option<PathBuf>,
) {
    let node_exe = std::env::current_exe().ok();
    let Some(node_exe) = node_exe else {
        tracing::error!("service cannot resolve its own executable");
        return;
    };
    let helper_exe = helper_exe.unwrap_or_else(|| {
        node_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(HELPER_EXE)
    });
    let pipe = PathBuf::from(HELPER_PIPE);
    let mut child: Option<u32> = None;
    let mut session = None;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let requested = reconcile.swap(false, Ordering::AcqRel);
        if child.is_some_and(|pid| !limina_ipc::process_alive(pid)) {
            child = None;
            session = None;
        }
        let active = limina_ipc::active_session_id();
        let action = limina_node::windows_session::reconcile(
            session,
            child.is_some_and(limina_ipc::process_alive),
            active,
            requested,
        );
        match action {
            limina_node::windows_session::HelperAction::Keep => {}
            limina_node::windows_session::HelperAction::Stop => {
                if let Some(pid) = child.take() {
                    limina_ipc::terminate_process(pid);
                }
                session = None;
            }
            limina_node::windows_session::HelperAction::Start(session_id)
            | limina_node::windows_session::HelperAction::Restart(session_id) => {
                if let Some(pid) = child.take() {
                    limina_ipc::terminate_process(pid);
                }
                session = Some(session_id);
                match limina_ipc::spawn_session_helper(
                    &helper_exe,
                    &pipe,
                    session_id,
                    Some(&node_exe),
                ) {
                    Ok(pid) => {
                        child = Some(pid);
                        tracing::info!(
                            session = session_id,
                            pid,
                            "started per-session Windows helper"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(%err, session = session_id, "could not start Windows helper");
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Some(pid) = child.take() {
        limina_ipc::terminate_process(pid);
    }
}
