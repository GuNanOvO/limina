//! Windows Service Control Manager entry point.
//! The LocalSystem service owns the mesh and state; it never installs hooks or
//! calls `SendInput`. One helper per active interactive session owns the
//! low-level input backend. Session changes are delivered by the SCM and
//! also guarded by a periodic session scan so a missed notification cannot
//! leave a helper attached to the wrong desktop.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use clap::Parser;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli::Args;

const SERVICE_NAME: &str = "LiminaNode";
const HELPER_PIPE_PREFIX: &str = r"\\.\pipe\limina-helper-";
const HELPER_EXE: &str = "limina-helper.exe";

/// The command line is parsed by `main` before the SCM dispatcher starts.
/// `ServiceMain` does not receive the ImagePath arguments, so retain the parsed
/// args and hand them to the service entry point instead of reparsing an empty
/// argument list.
static SERVICE_ARGS: OnceLock<Mutex<Option<Args>>> = OnceLock::new();

pub(crate) fn run(args: Args) -> windows_service::Result<()> {
    let slot = SERVICE_ARGS.get_or_init(|| Mutex::new(None));
    *slot.lock().expect("service args mutex") = Some(args);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    let initial_args = SERVICE_ARGS.get().and_then(|slot| slot.lock().ok()?.take());
    let _ = run_service(initial_args, arguments);
}

fn run_service(
    initial_args: Option<Args>,
    arguments: Vec<OsString>,
) -> windows_service::Result<()> {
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

    let mut args = if let Some(mut args) = initial_args {
        args.service = true;
        args
    } else {
        let mut argv = vec![OsString::from("limina-node")];
        argv.extend(arguments);
        if !argv.iter().any(|arg| arg == "--service") {
            argv.push(OsString::from("--service"));
        }
        match Args::try_parse_from(argv) {
            Ok(args) => args,
            Err(err) => {
                let _ = err.print();
                return finish(&status_handle, ServiceExitCode::Win32(2));
            }
        }
    };
    if args.helper_socket.is_none() {
        args.helper_socket = Some(PathBuf::from(HELPER_PIPE_PREFIX));
    }
    if args.helper_pipe_prefix.is_none() {
        args.helper_pipe_prefix = Some(HELPER_PIPE_PREFIX.to_owned());
    }

    let helper_stop = Arc::clone(&stop);
    let helper_reconcile = Arc::clone(&reconcile);
    let helper_exe = args.helper_exe.clone();
    let require_signature = args.require_signature;
    let supervisor = std::thread::Builder::new()
        .name("limina-session-helpers".to_owned())
        .spawn(move || {
            supervise_helpers(helper_stop, helper_reconcile, helper_exe, require_signature)
        })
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
    require_signature: bool,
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
    let pipe_prefix = HELPER_PIPE_PREFIX;
    let mut helpers: BTreeMap<u32, u32> = BTreeMap::new();
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let requested = reconcile.swap(false, Ordering::AcqRel);
        helpers.retain(|_, pid| limina_ipc::process_alive(*pid));
        let active = limina_ipc::active_sessions();
        let actions =
            limina_node::windows_session::reconcile_sessions(&helpers, &active, requested);
        for action in actions {
            match action {
                limina_node::windows_session::SessionAction::Stop(session) => {
                    if let Some(pid) = helpers.remove(&session) {
                        limina_ipc::terminate_process(pid);
                        tracing::info!(session, pid, "stopped per-session Windows helper");
                    }
                }
                limina_node::windows_session::SessionAction::Restart(session) => {
                    if let Some(pid) = helpers.remove(&session) {
                        limina_ipc::terminate_process(pid);
                    }
                    start_helper(
                        &helper_exe,
                        pipe_prefix,
                        session,
                        &node_exe,
                        require_signature,
                        &mut helpers,
                    );
                }
                limina_node::windows_session::SessionAction::Start(session) => {
                    start_helper(
                        &helper_exe,
                        pipe_prefix,
                        session,
                        &node_exe,
                        require_signature,
                        &mut helpers,
                    );
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    for (session, pid) in helpers {
        limina_ipc::terminate_process(pid);
        tracing::info!(
            session,
            pid,
            "stopped per-session Windows helper on service stop"
        );
    }
}

fn start_helper(
    helper_exe: &Path,
    pipe_prefix: &str,
    session: u32,
    node_exe: &Path,
    require_signature: bool,
    helpers: &mut BTreeMap<u32, u32>,
) {
    let pipe = PathBuf::from(format!("{pipe_prefix}{session}"));
    match limina_ipc::spawn_session_helper(
        helper_exe,
        &pipe,
        session,
        Some(node_exe),
        Some(std::process::id()),
        require_signature,
    ) {
        Ok(pid) => {
            helpers.insert(session, pid);
            tracing::info!(session, pid, "started per-session Windows helper");
        }
        Err(err) => {
            tracing::warn!(%err, session, "could not start Windows helper");
        }
    }
}
