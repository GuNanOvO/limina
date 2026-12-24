//! Windows Service Control Manager entry point.
//! The LocalSystem service owns the mesh and state; it never installs hooks or
//! calls `SendInput`. One helper per active interactive session owns the
//! low-level input backend. Session changes are delivered by the SCM and
//! also guarded by a periodic session scan so a missed notification cannot
//! leave a helper attached to the wrong desktop.
//! Every helper is assigned to one kill-on-close Job Object owned by this
//! service, so a crashed service cannot leave orphaned hooks behind.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use clap::Parser;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType, SessionChangeReason,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli::Args;
use limina_ipc::{HelperJob, SessionHelper};
use limina_node::windows_session::{
    SessionAction, SessionChangeAction, SessionChangeKind, reconcile_sessions,
};

/// Acquire the service mutex without propagating poisoning so startup can
/// still recover the parsed arguments after an unrelated panic.
fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("recovering a poisoned Windows service mutex");
        poisoned.into_inner()
    })
}

const SERVICE_NAME: &str = "LiminaNode";
const HELPER_PIPE_PREFIX: &str = r"\\.\pipe\limina-helper-";
const HELPER_EXE: &str = "limina-helper.exe";
const CLIPBOARD_WORKER_EXE: &str = "limina-agent.exe";
const CLIPBOARD_WORKER_ARG: &str = "--clipboard-worker";
const CLIPBOARD_CONTROL_SOCKET_ARG: &str = "--control-socket";
const CLIPBOARD_SHUTDOWN_PIPE_ARG: &str = "--shutdown-pipe";
const CLIPBOARD_SHUTDOWN_PIPE_PREFIX: &str = r"\\.\pipe\limina-clipboard-shutdown-";
const CLIPBOARD_SCAN_INTERVAL: Duration = Duration::from_millis(500);
const CLIPBOARD_SLEEP_STEP: Duration = Duration::from_millis(50);
const CLIPBOARD_BACKOFF_MIN: Duration = Duration::from_millis(500);
const CLIPBOARD_BACKOFF_MAX: Duration = Duration::from_secs(5);
/// Cooldown before retrying a session whose worker exited because another
/// process already owned the session clipboard mutex.
const CLIPBOARD_DUPLICATE_RETRY: Duration = Duration::from_secs(30);
/// Total graceful-exit budget for a stopped clipboard worker, including the
/// targeted shutdown-pipe notification.
const CLIPBOARD_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// Bound for the direct shutdown-pipe notification before the remaining
/// graceful-exit budget is spent waiting for the worker process.
const CLIPBOARD_SHUTDOWN_NOTIFY_TIMEOUT: Duration = Duration::from_millis(300);
const CLIPBOARD_KILL_WAIT: Duration = Duration::from_secs(1);
const HELPER_SCAN_INTERVAL: Duration = Duration::from_millis(500);
const HELPER_SLEEP_STEP: Duration = Duration::from_millis(50);
/// Bound for waiting on the runtime to finish releasing leases and sending
/// `Shutdown` before the supervisor starts its helper-exit grace.
const HELPER_DRAIN_WAIT: Duration = Duration::from_secs(2);
/// How long helpers get to restore cursor/MouseKeys and exit after a
/// `Shutdown` request before termination is the fallback.
const HELPER_EXIT_GRACE: Duration = Duration::from_millis(500);
/// Bound for one direct graceful-shutdown pipe attempt.
const HELPER_SHUTDOWN_NOTIFY_TIMEOUT: Duration = Duration::from_millis(150);
/// Bound for waiting on a terminated helper, and for the old process in a
/// restart, before moving on.
const HELPER_KILL_WAIT: Duration = Duration::from_secs(1);
/// Bound the SCM power-control callback wait for the runtime to finish its
/// suspend cleanup before Windows is allowed to enter sleep.
const POWER_EVENT_ACK_WAIT: Duration = Duration::from_secs(2);
/// Power controls are rare and serialized by the SCM. The bounded queue gives
/// the synchronous handler a non-blocking path; if it ever fills, the newest
/// event is dropped with a warning instead of growing memory.
const POWER_EVENT_CAPACITY: usize = 4;
/// Only one pending helper-mode restart is needed. Additional notifications
/// coalesce onto the already queued request.
const HELPER_RESTART_CAPACITY: usize = 1;

/// The command line is parsed by `main` before the SCM dispatcher starts.
/// `ServiceMain` does not receive the ImagePath arguments, so retain the parsed
/// args and hand them to the service entry point instead of reparsing an empty
/// argument list.
static SERVICE_ARGS: OnceLock<Mutex<Option<Args>>> = OnceLock::new();

pub(crate) fn run(args: Args) -> windows_service::Result<()> {
    let slot = SERVICE_ARGS.get_or_init(|| Mutex::new(None));
    *lock_recover(slot) = Some(args);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    let initial_args = SERVICE_ARGS
        .get()
        .and_then(|slot| lock_recover(slot).take());
    let _ = run_service(initial_args, arguments);
}

/// Session changes that only lock, unlock, or remote-control the desktop must
/// leave a healthy helper alone; restarting it would drop held keys and local
/// capture for no reason. Membership changes only ask for a rescan.
fn session_change_action(reason: SessionChangeReason) -> SessionChangeAction {
    let kind = match reason {
        SessionChangeReason::ConsoleConnect => SessionChangeKind::ConsoleConnect,
        SessionChangeReason::ConsoleDisconnect => SessionChangeKind::ConsoleDisconnect,
        SessionChangeReason::RemoteConnect => SessionChangeKind::RemoteConnect,
        SessionChangeReason::RemoteDisconnect => SessionChangeKind::RemoteDisconnect,
        SessionChangeReason::SessionLogon => SessionChangeKind::Logon,
        SessionChangeReason::SessionLogoff => SessionChangeKind::Logoff,
        SessionChangeReason::SessionLock => SessionChangeKind::Lock,
        SessionChangeReason::SessionUnlock => SessionChangeKind::Unlock,
        SessionChangeReason::SessionRemoteControl => SessionChangeKind::RemoteControl,
        SessionChangeReason::SessionCreate => SessionChangeKind::Create,
        SessionChangeReason::SessionTerminate => SessionChangeKind::Terminate,
    };
    kind.action()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerAction {
    Suspend,
    Resume,
}

fn power_event_action(param: PowerEventParam) -> Option<PowerAction> {
    match param {
        PowerEventParam::Suspend => Some(PowerAction::Suspend),
        PowerEventParam::ResumeSuspend | PowerEventParam::ResumeAutomatic => {
            Some(PowerAction::Resume)
        }
        _ => None,
    }
}

fn run_service(
    initial_args: Option<Args>,
    arguments: Vec<OsString>,
) -> windows_service::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let reconcile = Arc::new(AtomicBool::new(true));
    let clipboard_wake = Arc::new(AtomicBool::new(false));
    let clipboard_reset_backoff = Arc::new(AtomicBool::new(false));
    let (power_tx, power_rx) =
        tokio::sync::mpsc::channel::<(bool, std::sync::mpsc::SyncSender<()>)>(POWER_EVENT_CAPACITY);
    let handler_power = power_tx.clone();
    let handler_stop = Arc::clone(&stop);
    let handler_reconcile = Arc::clone(&reconcile);
    let handler_clipboard_wake = Arc::clone(&clipboard_wake);
    let handler_clipboard_reset = Arc::clone(&clipboard_reset_backoff);
    let event_handler = move |control| -> ServiceControlHandlerResult {
        match control {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                handler_stop.store(true, Ordering::Release);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::SessionChange(change) => {
                if session_change_action(change.reason) == SessionChangeAction::Reconcile {
                    handler_reconcile.store(true, Ordering::Release);
                    handler_clipboard_wake.store(true, Ordering::Release);
                }
                if matches!(
                    change.reason,
                    SessionChangeReason::SessionLogon
                        | SessionChangeReason::ConsoleConnect
                        | SessionChangeReason::RemoteConnect
                ) {
                    handler_clipboard_reset.store(true, Ordering::Release);
                }
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::PowerEvent(param) => {
                if let Some(action) = power_event_action(param) {
                    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
                    let payload = (action == PowerAction::Suspend, done_tx);
                    match handler_power.try_send(payload) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            tracing::error!(
                                action = ?action,
                                "Windows power event queue full; refusing silent suspend"
                            );
                            return ServiceControlHandlerResult::Other(1);
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            tracing::error!(
                                action = ?action,
                                "Windows power event receiver unavailable; refusing silent suspend"
                            );
                            return ServiceControlHandlerResult::Other(1);
                        }
                    }
                    if done_rx.recv_timeout(POWER_EVENT_ACK_WAIT).is_err() {
                        tracing::error!(
                            action = ?action,
                            "Windows power event cleanup acknowledgement timed out"
                        );
                        return ServiceControlHandlerResult::Other(1);
                    }
                }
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

    // Secure the dedicated data root before the log file or identity is
    // created. Never take ownership of an arbitrary `--config-dir` parent.
    let (Some(config_dir), Some(runtime_dir)) =
        (args.config_dir.as_deref(), args.runtime_dir.as_deref())
    else {
        report_startup_error("--config-dir and --runtime-dir are required in service mode");
        return finish(&status_handle, ServiceExitCode::Win32(3));
    };
    let Some(root) = service_data_root(config_dir, runtime_dir) else {
        report_startup_error(
            "service data directories must share a dedicated `Limina` parent directory",
        );
        return finish(&status_handle, ServiceExitCode::Win32(3));
    };
    if let Err(err) = limina_config::secure_directory(&root) {
        report_startup_error(&format!(
            "cannot secure Limina data directory {}: {err}",
            root.display()
        ));
        return finish(&status_handle, ServiceExitCode::Win32(3));
    }
    crate::init_tracing();

    let drained = Arc::new(AtomicBool::new(false));
    let helper_stop = Arc::clone(&stop);
    let helper_reconcile = Arc::clone(&reconcile);
    let helper_drained = Arc::clone(&drained);
    let helper_exe = args.helper_exe.clone();
    let helper_pipe_prefix = args
        .helper_pipe_prefix
        .clone()
        .unwrap_or_else(|| HELPER_PIPE_PREFIX.to_owned());
    let require_signature = args.require_signature;
    let helper_settings_path = config_dir.join("settings.toml");
    let clipboard_control_pipe = args
        .control_socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(limina_ipc::windows_control_pipe_path(true)));
    let job = match HelperJob::new() {
        Ok(job) => Some(Arc::new(job)),
        Err(err) => {
            tracing::error!(%err, "cannot create the Windows session job object");
            None
        }
    };
    let (helper_restart_tx, helper_restart_rx) =
        tokio::sync::mpsc::channel::<()>(HELPER_RESTART_CAPACITY);
    let helper_job = job.clone();
    let supervisor = spawn_supervised(
        "limina-session-helpers",
        job.clone(),
        Arc::clone(&stop),
        move || {
            supervise_helpers(SuperviseHelpers {
                stop: helper_stop,
                reconcile: helper_reconcile,
                helper_exe,
                helper_pipe_prefix,
                drained: helper_drained,
                require_signature,
                settings_path: helper_settings_path,
                helper_restart_tx,
                job: helper_job,
            })
        },
    )
    .map_err(windows_service::Error::Winapi)?;
    let clipboard_supervisor = if args.no_clipboard {
        None
    } else {
        let clipboard_stop = Arc::clone(&stop);
        let clipboard_wake_flag = Arc::clone(&clipboard_wake);
        let clipboard_reset_flag = Arc::clone(&clipboard_reset_backoff);
        let clipboard_job = job.clone();
        Some(
            spawn_supervised(
                "limina-clipboard-worker",
                job.clone(),
                Arc::clone(&stop),
                move || {
                    supervise_clipboard_workers(SuperviseClipboardWorkers {
                        stop: clipboard_stop,
                        wake: clipboard_wake_flag,
                        reset_backoff: clipboard_reset_flag,
                        job: clipboard_job,
                        control_pipe: clipboard_control_pipe,
                    })
                },
            )
            .map_err(windows_service::Error::Winapi)?,
        )
    };

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::SESSION_CHANGE
            | ServiceControlAccept::POWER_EVENT,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    // The SCM handler cannot touch the status handle (it is registered with
    // the handler), and the main thread is blocked in `block_on` while the
    // runtime drains. Report StopPending from a tiny watcher so the SCM sees
    // Pending during lease release and helper shutdown instead of Running.
    let stop_watch = Arc::clone(&stop);
    let stop_status = status_handle;
    let stop_reporter = std::thread::Builder::new()
        .name("limina-stop-status".to_owned())
        .spawn(move || {
            while !stop_watch.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = stop_status.set_service_status(stop_pending_status());
        })
        .map_err(windows_service::Error::Winapi)?;

    // The service owns exactly one Tokio runtime and builds it here; `main`
    // must not create an unused `#[tokio::main]` runtime first.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            stop.store(true, Ordering::Release);
            let _ = stop_reporter.join();
            let _ = supervisor.join();
            if let Some(clipboard_supervisor) = clipboard_supervisor {
                let _ = clipboard_supervisor.join();
            }
            tracing::error!(%err, "Windows service runtime failed");
            return finish(&status_handle, ServiceExitCode::ServiceSpecific(1));
        }
    };
    let result = runtime.block_on(crate::runtime::run_with_shutdown(
        args,
        Arc::clone(&stop),
        Arc::clone(&drained),
        Some(power_rx),
        Some(crate::runtime::HelperRestart {
            request: helper_restart_rx,
        }),
    ));
    stop.store(true, Ordering::Release);
    // The supervisor waits for this flag before starting its helper-exit
    // grace, so lease release and `Shutdown` are not raced by termination.
    let _ = stop_reporter.join();
    let _ = supervisor.join();
    if let Some(clipboard_supervisor) = clipboard_supervisor {
        let _ = clipboard_supervisor.join();
    }
    if let Err(err) = result {
        tracing::error!(%err, "Windows service runtime stopped with an error");
        return finish(&status_handle, ServiceExitCode::ServiceSpecific(1));
    }
    finish(&status_handle, ServiceExitCode::Win32(0))
}

/// Run one supervisor thread and terminate the shared job if it panics so a
/// crashed supervisor cannot leave helpers or clipboard workers attached.
fn spawn_supervised(
    name: &str,
    job: Option<Arc<HelperJob>>,
    stop: Arc<AtomicBool>,
    work: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
                stop.store(true, Ordering::Release);
                if let Some(job) = job
                    && let Err(err) = job.terminate_processes()
                {
                    tracing::warn!(%err, "failed to terminate session job after supervisor panic");
                }
                std::panic::resume_unwind(payload);
            }
        })
}

fn stop_pending_status() -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StopPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 2,
        wait_hint: Duration::from_secs(10),
        process_id: None,
    }
}

/// The service only hardens a dedicated `...\Limina\{config,runtime}` tree;
/// an arbitrary `--config-dir` parent must never be taken over as SYSTEM.
fn service_data_root(config_dir: &Path, runtime_dir: &Path) -> Option<PathBuf> {
    let config_root = config_dir.parent()?;
    let runtime_root = runtime_dir.parent()?;
    if config_root != runtime_root {
        return None;
    }
    let name = config_root.file_name()?.to_str()?;
    name.eq_ignore_ascii_case("Limina")
        .then(|| config_root.to_path_buf())
}

/// The service has no console and tracing is not initialised yet when the
/// data-root check fails. Leave a best-effort diagnostic for the administrator
/// alongside the SCM error instead of silently exiting.
fn report_startup_error(message: &str) {
    eprintln!("{message}");
    let path = std::env::temp_dir().join("limina-service-startup-error.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{message}");
    }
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

use limina_node::helper_mode::{HelperMode, HelperModeTracker};

struct SuperviseHelpers {
    stop: Arc<AtomicBool>,
    reconcile: Arc<AtomicBool>,
    helper_exe: Option<PathBuf>,
    helper_pipe_prefix: String,
    drained: Arc<AtomicBool>,
    require_signature: bool,
    settings_path: PathBuf,
    helper_restart_tx: tokio::sync::mpsc::Sender<()>,
    job: Option<Arc<HelperJob>>,
}

fn supervise_helpers(args: SuperviseHelpers) {
    let SuperviseHelpers {
        stop,
        reconcile,
        helper_exe,
        helper_pipe_prefix,
        drained,
        require_signature,
        settings_path,
        helper_restart_tx,
        job,
    } = args;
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
    // Dropping the shared job (normal stop or panic unwinding) kills every
    // helper and clipboard worker still assigned to it.
    let Some(job) = job else {
        tracing::error!("cannot create the helper job object; per-session helpers disabled");
        return;
    };
    let pipe_prefix = helper_pipe_prefix.as_str();
    let mut helpers: BTreeMap<u32, SessionHelper> = BTreeMap::new();
    let mut retiring: Vec<SessionHelper> = Vec::new();
    let mut mode_tracker = HelperModeTracker::new();
    let mut mode = mode_tracker.mode();
    let mut mode_shutdown_deadline: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        mode_tracker.poll(&settings_path);
        let next_mode = mode_tracker.mode();
        if next_mode != mode {
            if !retiring.is_empty() {
                for old in &retiring {
                    old.terminate();
                }
                retiring.retain(|old| !old.wait_for_exit(HELPER_KILL_WAIT));
                std::thread::sleep(HELPER_SLEEP_STEP);
                continue;
            }
            if !helpers.is_empty() {
                if mode_shutdown_deadline.is_none() {
                    let delivered = match helper_restart_tx.try_send(()) {
                        Ok(()) => true,
                        Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {
                            tracing::debug!("helper restart notification coalesced");
                            true
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {
                            tracing::debug!("helper restart receiver is closed");
                            false
                        }
                    };
                    if delivered {
                        mode_shutdown_deadline =
                            Some(Instant::now() + HELPER_DRAIN_WAIT + HELPER_EXIT_GRACE);
                    } else {
                        mode_shutdown_deadline = Some(Instant::now());
                    }
                }
                helpers.retain(|_, helper| helper.is_alive());
                if !helpers.is_empty() {
                    if mode_shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        retiring.extend(std::mem::take(&mut helpers).into_values());
                        for old in &retiring {
                            old.terminate();
                        }
                    }
                    std::thread::sleep(HELPER_SLEEP_STEP);
                    continue;
                }
                mode_shutdown_deadline = None;
            }
            limina_ipc::set_privileged_helper_enabled(false);
            mode = next_mode;
            limina_ipc::set_privileged_helper_enabled(mode.privileged);
            tracing::info!(
                privileged = mode.privileged,
                allow_secure_desktop = mode.allow_secure_desktop,
                "Windows helper mode changed"
            );
        }
        if next_mode == mode {
            mode_shutdown_deadline = None;
        }
        // A session change only requests an immediate rescan; it never forces
        // a healthy helper to restart.
        reconcile.store(false, Ordering::Release);
        helpers.retain(|_, helper| helper.is_alive());
        // The node connects only to the preferred active session. Maintaining
        // helpers for inactive/other sessions leaves orphan processes that
        // never receive Shutdown and stall service stop for the exit grace.
        let active: Vec<u32> = limina_ipc::active_session_id().into_iter().collect();
        let actions = reconcile_sessions(&helpers, &active, false);
        for action in actions {
            match action {
                SessionAction::Stop(session) => {
                    if let Some(helper) = helpers.remove(&session) {
                        stop_helper(session, helper, &helper_exe);
                    }
                }
                SessionAction::Restart(session) => {
                    if let Some(old) = helpers.remove(&session) {
                        // Never overlap two helpers on the same desktop: wait
                        // for the old process to exit before starting the new.
                        let exited = stop_helper(session, old, &helper_exe);
                        tracing::info!(session, exited, "restarting per-session Windows helper");
                        if !exited {
                            continue;
                        }
                    }
                    start_helper(
                        &job,
                        &helper_exe,
                        pipe_prefix,
                        session,
                        &node_exe,
                        require_signature,
                        mode,
                        &mut helpers,
                    );
                }
                SessionAction::Start(session) => {
                    start_helper(
                        &job,
                        &helper_exe,
                        pipe_prefix,
                        session,
                        &node_exe,
                        require_signature,
                        mode,
                        &mut helpers,
                    );
                }
            }
        }
        // Sleep in short slices so a stop or session change is handled
        // promptly instead of after the whole scan interval.
        let mut slept = Duration::ZERO;
        while slept < HELPER_SCAN_INTERVAL
            && !stop.load(Ordering::Acquire)
            && !reconcile.load(Ordering::Acquire)
        {
            std::thread::sleep(HELPER_SLEEP_STEP);
            slept += HELPER_SLEEP_STEP;
        }
    }
    limina_ipc::set_privileged_helper_enabled(false);
    stop_helpers(&mut helpers, &helper_exe, &drained);
}

/// Best-effort direct helper `Shutdown` over its existing control pipe. This
/// lets the helper restore cursor/MouseKeys even when the node's own
/// connection is not active (for example after a session switch).
fn notify_helper_shutdown(helper: &SessionHelper, helper_exe: &Path) -> bool {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::debug!(%err, "cannot build runtime for helper shutdown notify");
            return false;
        }
    };
    runtime.block_on(async {
        let result = tokio::time::timeout(HELPER_SHUTDOWN_NOTIFY_TIMEOUT, async {
            let mut client = if helper.privileged() {
                limina_helper::HelperClient::connect_privileged_with_expected(
                    helper.pipe(),
                    Some(helper_exe),
                    None,
                    false,
                )
                .await?
            } else {
                limina_helper::HelperClient::connect_with_expected(
                    helper.pipe(),
                    Some(helper_exe),
                    None,
                )
                .await?
            };
            client.shutdown().await
        })
        .await;
        match result {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                tracing::debug!(%err, "helper shutdown notify rejected");
                false
            }
            Err(_) => {
                tracing::debug!("helper shutdown notify timed out");
                false
            }
        }
    })
}

/// Give a helper a short bounded chance to process `Shutdown` and restore
/// cursor/MouseKeys before terminating it.
fn shutdown_helper_gracefully(session: u32, helper: &SessionHelper, helper_exe: &Path) -> bool {
    let deadline = Instant::now() + HELPER_EXIT_GRACE;
    let mut next_notify = Instant::now();
    loop {
        if !helper.is_alive() {
            tracing::info!(
                session,
                pid = helper.pid(),
                "per-session Windows helper exited cleanly"
            );
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if now >= next_notify {
            let _ = notify_helper_shutdown(helper, helper_exe);
            next_notify = now + Duration::from_millis(100);
        }
        if helper.wait_for_exit(Duration::from_millis(25)) {
            tracing::info!(
                session,
                pid = helper.pid(),
                "per-session Windows helper exited after Shutdown"
            );
            return true;
        }
    }
    helper.terminate();
    let exited = helper.wait_for_exit(HELPER_KILL_WAIT);
    tracing::warn!(
        session,
        pid = helper.pid(),
        exited,
        "terminated lingering per-session Windows helper"
    );
    exited
}

fn stop_helper(session: u32, helper: SessionHelper, helper_exe: &Path) -> bool {
    let pid = helper.pid();
    let exited = shutdown_helper_gracefully(session, &helper, helper_exe);
    tracing::info!(session, pid, exited, "stopped per-session Windows helper");
    exited
}

/// Stop path: the runtime already asked helpers to release devices and exit,
/// so wait a bounded time for them before gracefully notifying and terminating
/// any leftovers.
fn stop_helpers(
    helpers: &mut BTreeMap<u32, SessionHelper>,
    helper_exe: &Path,
    drained: &AtomicBool,
) {
    // Wait for the runtime's lease release and `Shutdown` commands before
    // starting the helper-exit grace; both sides poll the same stop flag.
    let drain_deadline = Instant::now() + HELPER_DRAIN_WAIT;
    while !drained.load(Ordering::Acquire) && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (session, helper) in std::mem::take(helpers) {
        if shutdown_helper_gracefully(session, &helper, helper_exe) {
            tracing::info!(
                session,
                pid = helper.pid(),
                "per-session Windows helper exited on service stop"
            );
        }
    }
}

/// Errors returned by `WTSQueryUserToken` before the interactive user has
/// finished logging on. These are expected during boot and trigger a quiet,
/// exponential retry instead of an error log.
fn clipboard_pre_login_error(error: &std::io::Error) -> bool {
    // ERROR_NO_TOKEN (1008), ERROR_NOT_LOGGED_ON (1245), and
    // ERROR_BAD_IMPERSONATION_LEVEL (1346) are all transient during pre-logon.
    matches!(error.raw_os_error(), Some(1008 | 1245 | 1346))
}

/// Per-session named pipe the clipboard worker listens on for a direct
/// `ClipboardEvent::Shutdown` request.
fn clipboard_shutdown_pipe(session: u32) -> PathBuf {
    PathBuf::from(format!("{CLIPBOARD_SHUTDOWN_PIPE_PREFIX}{session}"))
}

fn clipboard_worker_args(control_pipe: &Path, session: u32) -> Vec<OsString> {
    vec![
        OsString::from(CLIPBOARD_WORKER_ARG),
        OsString::from(CLIPBOARD_CONTROL_SOCKET_ARG),
        control_pipe.as_os_str().to_owned(),
        OsString::from(CLIPBOARD_SHUTDOWN_PIPE_ARG),
        clipboard_shutdown_pipe(session).into_os_string(),
    ]
}

struct SuperviseClipboardWorkers {
    stop: Arc<AtomicBool>,
    wake: Arc<AtomicBool>,
    reset_backoff: Arc<AtomicBool>,
    job: Option<Arc<HelperJob>>,
    control_pipe: PathBuf,
}

/// Supervise the ordinary-user clipboard worker independently of the input
/// helper mode. The worker is launched into the active interactive session
/// with that user's token and joins the service's kill-on-close job object;
/// it never runs with the LocalSystem service token or in Session 0.
fn supervise_clipboard_workers(args: SuperviseClipboardWorkers) {
    let SuperviseClipboardWorkers {
        stop,
        wake,
        reset_backoff,
        job,
        control_pipe,
    } = args;
    let Some(job) = job else {
        tracing::error!(
            "cannot create the clipboard worker job object; session clipboard workers disabled"
        );
        return;
    };
    let node_exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            tracing::error!(%err, "service cannot resolve its own executable for the clipboard worker");
            return;
        }
    };
    let agent_exe = node_exe
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(CLIPBOARD_WORKER_EXE);
    let mut workers: BTreeMap<u32, SessionHelper> = BTreeMap::new();
    let mut retries: BTreeMap<u32, (Instant, Duration)> = BTreeMap::new();
    let mut duplicates: BTreeMap<u32, Instant> = BTreeMap::new();
    let mut last_active: Vec<u32> = Vec::new();
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if reset_backoff.swap(false, Ordering::AcqRel) {
            retries.clear();
            duplicates.clear();
        }
        wake.store(false, Ordering::Release);
        workers.retain(|session, worker| {
            let alive = worker.is_alive();
            if !alive {
                let pid = worker.pid();
                if worker.exit_code() == Some(limina_ipc::CLIPBOARD_WORKER_DUPLICATE_EXIT_CODE) {
                    tracing::info!(
                        session,
                        pid,
                        "session clipboard worker already owned elsewhere; retrying after cooldown"
                    );
                    duplicates.insert(*session, Instant::now() + CLIPBOARD_DUPLICATE_RETRY);
                    retries.remove(session);
                } else {
                    tracing::info!(session, pid, "session clipboard worker exited unexpectedly");
                    let delay = retries
                        .get(session)
                        .map(|(_, delay)| *delay)
                        .unwrap_or(CLIPBOARD_BACKOFF_MIN);
                    retries.insert(*session, (Instant::now() + delay, delay));
                }
            }
            alive
        });
        let active_sessions = limina_ipc::active_sessions();
        if active_sessions != last_active {
            last_active = active_sessions.clone();
            retries.retain(|session, _| active_sessions.contains(session));
            duplicates.retain(|session, _| active_sessions.contains(session));
        }
        let actions = reconcile_sessions(&workers, &active_sessions, false);
        for action in actions {
            match action {
                SessionAction::Stop(session) => {
                    if let Some(worker) = workers.remove(&session) {
                        stop_clipboard_worker(session, worker);
                    }
                }
                SessionAction::Start(session) | SessionAction::Restart(session) => {
                    if let Some(old) = workers.remove(&session) {
                        stop_clipboard_worker(session, old);
                    }
                    let now = Instant::now();
                    if duplicates
                        .get(&session)
                        .is_some_and(|retry_at| now < *retry_at)
                    {
                        continue;
                    }
                    duplicates.remove(&session);
                    if retries
                        .get(&session)
                        .is_some_and(|(retry_at, _)| now < *retry_at)
                    {
                        continue;
                    }
                    let worker_args = clipboard_worker_args(&control_pipe, session);
                    match job.spawn_session_process(&agent_exe, &worker_args, session) {
                        Ok(worker) => {
                            let pid = worker.pid();
                            workers.insert(session, worker);
                            retries.remove(&session);
                            tracing::info!(session, pid, "started session clipboard worker");
                        }
                        Err(err) => {
                            let delay = retries
                                .get(&session)
                                .map(|(_, delay)| (*delay * 2).min(CLIPBOARD_BACKOFF_MAX))
                                .unwrap_or(CLIPBOARD_BACKOFF_MIN);
                            retries.insert(session, (now + delay, delay));
                            if clipboard_pre_login_error(&err) {
                                tracing::debug!(
                                    %err,
                                    session,
                                    backoff = ?delay,
                                    "session clipboard worker waiting for interactive logon"
                                );
                            } else {
                                tracing::warn!(
                                    %err,
                                    session,
                                    backoff = ?delay,
                                    "could not start session clipboard worker"
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut slept = Duration::ZERO;
        while slept < CLIPBOARD_SCAN_INTERVAL
            && !stop.load(Ordering::Acquire)
            && !wake.load(Ordering::Acquire)
            && !reset_backoff.load(Ordering::Acquire)
        {
            std::thread::sleep(CLIPBOARD_SLEEP_STEP);
            slept += CLIPBOARD_SLEEP_STEP;
        }
    }
    for (session, worker) in std::mem::take(&mut workers) {
        stop_clipboard_worker(session, worker);
    }
}

/// Give a clipboard worker its bounded graceful-exit window before
/// termination. A direct shutdown-pipe request covers session logoff and
/// service stop even when the worker's control subscription is gone or the
/// session is ending; then wait out the remaining budget and terminate only
/// if the worker is still alive.
fn notify_clipboard_shutdown_best_effort(pipe: &Path, session: u32, pid: u32, timeout: Duration) {
    if timeout.is_zero() {
        return;
    }
    if let Err(err) = limina_ipc::send_clipboard_shutdown(pipe, timeout, pid) {
        tracing::debug!(
            %err,
            session,
            pid,
            "could not notify session clipboard worker of shutdown"
        );
    }
}

fn stop_clipboard_worker(session: u32, worker: SessionHelper) {
    let pid = worker.pid();
    if !worker.is_alive() {
        tracing::info!(
            session,
            pid,
            "session clipboard worker exited after shutdown"
        );
        return;
    }
    let deadline = Instant::now() + CLIPBOARD_SHUTDOWN_GRACE;
    let pipe = clipboard_shutdown_pipe(session);
    let notify_timeout =
        CLIPBOARD_SHUTDOWN_NOTIFY_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
    notify_clipboard_shutdown_best_effort(&pipe, session, pid, notify_timeout);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if worker.wait_for_exit(remaining) {
        tracing::info!(
            session,
            pid,
            "session clipboard worker exited after shutdown"
        );
        return;
    }
    worker.terminate();
    let exited = worker.wait_for_exit(CLIPBOARD_KILL_WAIT);
    tracing::warn!(
        session,
        pid,
        exited,
        "terminated lingering session clipboard worker"
    );
}

/// Portable node's clipboard worker. The node keeps this process inside its
/// own kill-on-close job and drops it on exit.
pub(crate) struct PortableClipboardWorker {
    job: HelperJob,
    process: SessionHelper,
    session: u32,
    shutdown_pipe: PathBuf,
}

impl PortableClipboardWorker {
    pub(crate) fn spawn(control_pipe: &Path) -> std::io::Result<Self> {
        let node_exe = std::env::current_exe()?;
        let agent_exe = node_exe
            .parent()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "node executable has no parent directory",
                )
            })?
            .join(CLIPBOARD_WORKER_EXE);
        let job = HelperJob::new()?;
        let session = limina_ipc::current_session_id().unwrap_or(0);
        let shutdown_pipe = clipboard_shutdown_pipe(session);
        let process =
            job.spawn_process_in_job(&agent_exe, &clipboard_worker_args(control_pipe, session))?;
        Ok(Self {
            job,
            process,
            session,
            shutdown_pipe,
        })
    }

    pub(crate) fn shutdown(self, grace: Duration) {
        let Self {
            job,
            process,
            session,
            shutdown_pipe,
        } = self;
        let pid = process.pid();
        let deadline = Instant::now() + grace;
        let notify_timeout = CLIPBOARD_SHUTDOWN_NOTIFY_TIMEOUT.min(grace);
        notify_clipboard_shutdown_best_effort(&shutdown_pipe, session, pid, notify_timeout);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if process.wait_for_exit(remaining) {
            tracing::info!(pid, "portable clipboard worker exited");
        } else {
            process.terminate();
            let _ = process.wait_for_exit(CLIPBOARD_KILL_WAIT);
            tracing::warn!(pid, "terminated portable clipboard worker");
        }
        drop(job);
    }
}

#[allow(clippy::too_many_arguments)]
fn start_helper(
    job: &HelperJob,
    helper_exe: &Path,
    pipe_prefix: &str,
    session: u32,
    node_exe: &Path,
    require_signature: bool,
    mode: HelperMode,
    helpers: &mut BTreeMap<u32, SessionHelper>,
) {
    let effective_prefix = if mode.privileged {
        limina_ipc::WINDOWS_PRIVILEGED_HELPER_PIPE_PREFIX
    } else {
        pipe_prefix
    };
    let pipe = PathBuf::from(format!("{effective_prefix}{session}"));
    let result = if mode.privileged {
        limina_ipc::spawn_privileged_session_helper(
            job,
            helper_exe,
            &pipe,
            session,
            Some(node_exe),
            Some(std::process::id()),
            require_signature,
            mode.allow_secure_desktop,
        )
    } else {
        limina_ipc::spawn_session_helper(
            job,
            helper_exe,
            &pipe,
            session,
            Some(node_exe),
            Some(std::process::id()),
            require_signature,
        )
    };
    match result {
        Ok(helper) => {
            let pid = helper.pid();
            helpers.insert(session, helper);
            tracing::info!(
                session,
                pid,
                privileged = mode.privileged,
                allow_secure_desktop = mode.allow_secure_desktop,
                "started per-session Windows helper"
            );
        }
        Err(err) => {
            tracing::error!(%err, session, privileged = mode.privileged, "could not start Windows helper");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PowerAction, clipboard_pre_login_error, clipboard_shutdown_pipe, clipboard_worker_args,
        power_event_action, session_change_action,
    };
    use limina_node::windows_session::{SessionChangeAction, SessionChangeKind};
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use windows_service::service::{PowerEventParam, SessionChangeReason};

    #[test]
    fn clipboard_worker_command_line_uses_the_node_control_pipe() {
        let args = clipboard_worker_args(Path::new(r"\\.\pipe\limina-control"), 2);
        assert_eq!(
            args,
            vec![
                OsString::from("--clipboard-worker"),
                OsString::from("--control-socket"),
                OsString::from(r"\\.\pipe\limina-control"),
                OsString::from("--shutdown-pipe"),
                OsString::from(r"\\.\pipe\limina-clipboard-shutdown-2"),
            ]
        );
    }

    #[test]
    fn clipboard_shutdown_pipe_is_derived_from_the_session() {
        assert_eq!(
            clipboard_shutdown_pipe(0),
            PathBuf::from(r"\\.\pipe\limina-clipboard-shutdown-0")
        );
        assert_eq!(
            clipboard_shutdown_pipe(42),
            PathBuf::from(r"\\.\pipe\limina-clipboard-shutdown-42")
        );
    }

    #[test]
    fn session_changes_keep_locked_workers_and_stop_logged_off_sessions() {
        assert_eq!(
            session_change_action(SessionChangeReason::SessionLock),
            SessionChangeAction::Ignore
        );
        assert_eq!(
            session_change_action(SessionChangeReason::SessionUnlock),
            SessionChangeAction::Ignore
        );
        assert_eq!(
            session_change_action(SessionChangeReason::SessionLogoff),
            SessionChangeAction::Reconcile
        );
        assert_eq!(
            session_change_action(SessionChangeReason::SessionTerminate),
            SessionChangeAction::Reconcile
        );
        assert_eq!(
            SessionChangeKind::Lock.action(),
            SessionChangeAction::Ignore
        );
    }

    #[test]
    fn pre_login_errors_are_classified_for_debug_backoff() {
        for code in [1008, 1245, 1346] {
            assert!(clipboard_pre_login_error(&io::Error::from_raw_os_error(
                code
            )));
        }
        for code in [5, 2, 0] {
            assert!(!clipboard_pre_login_error(&io::Error::from_raw_os_error(
                code
            )));
        }
    }

    #[test]
    fn power_event_mapping_handles_suspend_resume_and_unknown_codes() {
        assert_eq!(
            power_event_action(PowerEventParam::Suspend),
            Some(PowerAction::Suspend)
        );
        assert_eq!(
            power_event_action(PowerEventParam::ResumeSuspend),
            Some(PowerAction::Resume)
        );
        assert_eq!(
            power_event_action(PowerEventParam::ResumeAutomatic),
            Some(PowerAction::Resume)
        );
        assert_eq!(power_event_action(PowerEventParam::PowerStatusChange), None);
        assert_eq!(power_event_action(PowerEventParam::QuerySuspend), None);
        assert_eq!(power_event_action(PowerEventParam::BatteryLow), None);
    }
}
