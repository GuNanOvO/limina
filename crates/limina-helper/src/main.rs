//! Privileged input helper: the only process with evdev/uinput access.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use limina_helper::{Request, WireMessage};
use limina_input::{Capture, Injector, LocalMonitor, PreparedCapture, discover};
use limina_proto::InputEvent;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(
    name = "limina-helper",
    version,
    about = "Limina privileged input helper"
)]
struct Args {
    #[arg(long, default_value = "/run/limina-helper/helper.sock")]
    socket: PathBuf,
    #[arg(long)]
    socket_group: Option<String>,
    #[arg(long)]
    require_exe: Option<PathBuf>,
    #[arg(long)]
    require_unit: Option<String>,
    #[arg(long)]
    require_user: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
    if let Some(parent) = args.socket.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
    }
    let _ = fs::remove_file(&args.socket);
    let listener = UnixListener::bind(&args.socket)?;
    fs::set_permissions(&args.socket, fs::Permissions::from_mode(0o660))?;
    if let Some(group) = args.socket_group.as_deref() {
        match gid_for_name(group) {
            Some(gid) => {
                std::os::unix::fs::chown(&args.socket, None, Some(gid))?;
            }
            None => tracing::warn!(group, "socket group not found"),
        }
    }
    tracing::info!(socket = %args.socket.display(), "limina-helper listening");
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    #[cfg(unix)]
    tokio::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        std::process::exit(0);
    });

    let mut watchdog_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = watchdog_tick.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            accepted = accept_client(&listener, &args) => {
                if let Err(err) = accepted {
                    tracing::warn!(%err, "helper accept failed");
                }
            }
        }
    }
}

async fn accept_client(listener: &UnixListener, args: &Args) -> io::Result<()> {
    let (stream, _) = listener.accept().await?;
    if let Ok(cred) = stream.peer_cred() {
        if let Some(user) = args.require_user.as_deref() {
            let expected = uid_for_name(user);
            if expected != Some(cred.uid()) {
                tracing::warn!(uid = cred.uid(), user, "helper client uid rejected");
                return Ok(());
            }
        }
        if let Some(expected) = args.require_exe.as_deref() {
            let Some(pid) = cred.pid() else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            if !executable_allowed(expected, pid as u32) {
                tracing::warn!(uid = cred.uid(), pid, "helper client executable rejected");
                return Ok(());
            }
        }
        if let Some(unit) = args.require_unit.as_deref() {
            let Some(pid) = cred.pid() else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            if !cgroup_allowed(unit, pid as u32) {
                tracing::warn!(uid = cred.uid(), pid, unit, "helper client cgroup rejected");
                return Ok(());
            }
        }
        tracing::info!(uid = cred.uid(), "helper client connected");
    } else if args.require_exe.is_some() || args.require_unit.is_some() {
        tracing::warn!("helper client credentials unavailable");
        return Ok(());
    }
    tokio::spawn(async move {
        if let Err(err) = handle_client(stream).await {
            tracing::warn!(%err, "helper client failed");
        }
    });
    Ok(())
}

fn executable_allowed(expected: &std::path::Path, pid: u32) -> bool {
    let proc_path = std::path::PathBuf::from(format!("/proc/{pid}/exe"));
    let actual = match fs::canonicalize(&proc_path) {
        Ok(path) => path,
        Err(err) => match fs::read_link(&proc_path) {
            Ok(path) => {
                tracing::debug!(path = %path.display(), "helper client exe resolved by readlink");
                path
            }
            Err(_) => {
                tracing::warn!(path = %proc_path.display(), %err, "helper client exe unavailable");
                return false;
            }
        },
    };
    let Ok(expected) = fs::canonicalize(expected) else {
        tracing::warn!(expected = %expected.display(), "helper expected exe unavailable");
        return false;
    };
    if actual != expected {
        tracing::warn!(actual = %actual.display(), expected = %expected.display(), "helper client exe mismatch");
        return false;
    }
    true
}

fn cgroup_allowed(unit: &str, pid: u32) -> bool {
    let Ok(cgroup) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    cgroup.lines().any(|line| {
        let path = line.split_once("::").map(|(_, path)| path).unwrap_or(line);
        if unit.starts_with('/') {
            path == unit
        } else {
            path.rsplit('/')
                .next()
                .map(|name| name == unit || name.starts_with(&format!("{unit}/")))
                .unwrap_or(false)
        }
    })
}

fn uid_for_name(name: &str) -> Option<u32> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        (entry == name).then_some(uid)
    })
}

fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

fn start_prewarm(tx: &mpsc::Sender<(Option<PreparedCapture>, bool)>) {
    let tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = match discover() {
            Ok(devices) if devices.is_empty() => (None, true),
            Ok(devices) => (Capture::prepare(&devices).ok(), false),
            Err(_) => (None, false),
        };
        let _ = tx.blocking_send(result);
    });
}

async fn handle_client(stream: UnixStream) -> io::Result<()> {
    let (read, write) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel(512);
    let writer = tokio::spawn(async move {
        let mut write = write;
        while let Some(message) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&message) else {
                continue;
            };
            line.push(b'\n');
            if write.write_all(&line).await.is_err() {
                break;
            }
        }
    });

    let (request_tx, mut requests) = mpsc::channel(64);
    let reader_out = out_tx.clone();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<Request>(&line) {
                    Ok(request) => {
                        if request_tx.send(request).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = reader_out
                            .send(WireMessage::Reply {
                                ok: false,
                                message: format!("invalid request: {err}"),
                            })
                            .await;
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(%err, "helper request read failed");
                    break;
                }
            }
        }
    });

    let mut injector: Option<Injector> = None;
    let mut prepared: Option<PreparedCapture> = None;
    let mut capture: Option<Capture> = None;
    // Input-less targets would otherwise rescan every /dev/input/event* on
    // every Approach (up to 10 Hz), blocking injection and warp.
    let mut no_input_until: Option<Instant> = None;
    let (prewarm_tx, mut prewarm_rx) = mpsc::channel::<(Option<PreparedCapture>, bool)>(1);
    let mut prewarm_pending = false;
    let mut pending_grab: Option<mpsc::Sender<WireMessage>> = None;
    let mut capture_events: Option<mpsc::Receiver<InputEvent>> = None;
    let mut monitor: Option<LocalMonitor> = None;
    let mut local_activity: Option<mpsc::Receiver<()>> = None;
    let mut monitor_requested = false;
    let mut monitor_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    monitor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watchdog_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            request = requests.recv() => {
                let Some(request) = request else { break; };
                match request {
                    Request::Ping => {
                        reply(&out_tx, true, "limina-helper").await;
                    }
                    Request::Warmup => {
                        if injector.is_none() {
                            match Injector::new() {
                                Ok(new_injector) => injector = Some(new_injector),
                                Err(err) => {
                                    reply(&out_tx, false, format!("uinput failed: {err}")).await;
                                    continue;
                                }
                            }
                        }
                        if prepared.is_none() {
                            if let Ok(devices) = discover() {
                                if devices.is_empty() {
                                    no_input_until =
                                        Some(Instant::now() + Duration::from_secs(5));
                                } else {
                                    no_input_until = None;
                                    prepared = Capture::prepare(&devices).ok();
                                }
                            }
                        }
                        reply(&out_tx, true, "warm").await;
                    }
                    Request::Prepare => {
                        if let Some(capture) = capture.as_ref() {
                            reply(
                                &out_tx,
                                true,
                                if capture.is_paused() {
                                    "already prepared"
                                } else {
                                    "already grabbing"
                                },
                            )
                            .await;
                            continue;
                        }
                        if prepared.is_some() {
                            reply(&out_tx, true, "already prepared").await;
                            continue;
                        }
                        if prewarm_pending {
                            reply(&out_tx, false, "capture prewarm in progress").await;
                            continue;
                        }
                        if no_input_until.is_some_and(|until| Instant::now() < until) {
                            reply(&out_tx, false, "no keyboard or pointer found").await;
                            continue;
                        }
                        prewarm_pending = true;
                        start_prewarm(&prewarm_tx);
                        reply(&out_tx, true, "capture prewarm started").await;
                    }
                    Request::Grab => {
                        if let Some(capture) = capture.as_mut() {
                            if capture.is_paused() {
                                match capture.resume().await {
                                    Ok(()) => {
                                        // The event receiver was taken when this
                                        // capture was first created; resume
                                        // keeps using the same channel.
                                        reply(&out_tx, true, "grabbed").await;
                                    }
                                    Err(err) => {
                                        reply(&out_tx, false, format!("grab failed: {err}"))
                                            .await;
                                    }
                                }
                            } else {
                                reply(&out_tx, true, "already grabbing").await;
                            }
                            continue;
                        }
                        if capture.is_none() && prepared.is_none() {
                            if pending_grab.is_some() {
                                reply(&out_tx, false, "grab already pending").await;
                                continue;
                            }
                            if prewarm_pending {
                                pending_grab = Some(out_tx.clone());
                                continue;
                            }
                            if no_input_until.is_some_and(|until| Instant::now() < until) {
                                reply(&out_tx, false, "no keyboard or pointer found").await;
                                continue;
                            }
                            // Keep this request's reply channel open. The
                            // prewarm completion below starts the grab and
                            // replies immediately instead of making liminad
                            // poll every 250ms.
                            prewarm_pending = true;
                            pending_grab = Some(out_tx.clone());
                            start_prewarm(&prewarm_tx);
                            continue;
                        }
                        let prepared_capture = prepared.take();
                        let result = if let Some(prepared_capture) = prepared_capture {
                            match Capture::start_prepared(prepared_capture).await {
                                Ok(capture) => Ok(capture),
                                Err(err) => {
                                    tracing::warn!(%err, "prepared capture failed; re-discovering");
                                    match discover() {
                                        Ok(devices) if devices.is_empty() => {
                                            no_input_until =
                                                Some(Instant::now() + Duration::from_secs(5));
                                            reply(&out_tx, false, "no keyboard or pointer found")
                                                .await;
                                            continue;
                                        }
                                        Ok(devices) => Capture::start(&devices).await,
                                        Err(err) => {
                                            reply(
                                                &out_tx,
                                                false,
                                                format!("discover failed: {err}"),
                                            )
                                            .await;
                                            continue;
                                        }
                                    }
                                }
                            }
                        } else {
                            match discover() {
                                Ok(devices) if devices.is_empty() => {
                                    no_input_until =
                                        Some(Instant::now() + Duration::from_secs(5));
                                    reply(&out_tx, false, "no keyboard or pointer found").await;
                                    continue;
                                }
                                Ok(devices) => Capture::start(&devices).await,
                                Err(err) => {
                                    reply(&out_tx, false, format!("discover failed: {err}")).await;
                                    continue;
                                }
                            }
                        };
                        match result {
                            Ok(mut new_capture) => {
                                no_input_until = None;
                                capture_events = new_capture.take_events();
                                capture = Some(new_capture);
                                reply(&out_tx, true, "grabbed").await;
                            }
                            Err(err) => {
                                reply(&out_tx, false, format!("grab failed: {err}")).await;
                            }
                        }
                    }
                    Request::Release => {
                        if let Some(capture) = capture.as_mut() {
                            let _ = capture.pause().await;
                        }
                        if let Some(events) = capture_events.as_mut() {
                            while events.try_recv().is_ok() {}
                        }
                        reply(&out_tx, true, "released").await;
                        if capture.is_none()
                            && !prewarm_pending
                            && prepared.is_none()
                            && !no_input_until.is_some_and(|until| Instant::now() < until)
                        {
                            prewarm_pending = true;
                            start_prewarm(&prewarm_tx);
                        }
                    }
                    Request::MonitorLocal => {
                        if let Some(mut old) = monitor.take() {
                            old.stop();
                        }
                        local_activity = None;
                        monitor_requested = true;
                        match discover() {
                            Ok(devices) if devices.is_empty() => {
                                reply(&out_tx, false, "no local devices").await;
                            }
                            Ok(devices) => match LocalMonitor::start(&devices).await {
                                Ok(mut new_monitor) => {
                                    local_activity = new_monitor.take_activity();
                                    monitor = Some(new_monitor);
                                    reply(&out_tx, true, "monitoring local input").await;
                                }
                                Err(err) => {
                                    reply(&out_tx, false, format!("monitor failed: {err}")).await;
                                }
                            },
                            Err(err) => {
                                reply(&out_tx, false, format!("discover failed: {err}")).await;
                            }
                        }
                    }
                    Request::MonitorStop => {
                        monitor_requested = false;
                        if let Some(mut old) = monitor.take() {
                            old.stop();
                        }
                        local_activity = None;
                        reply(&out_tx, true, "monitor stopped").await;
                    }
                    Request::Apply { batch } => {
                        let has_absolute = batch.events.iter().any(|event| event.kind == 3);
                        if injector.is_none() {
                            match Injector::new() {
                                Ok(new_injector) => injector = Some(new_injector),
                                Err(err) => {
                                    if !has_absolute {
                                        reply(&out_tx, false, format!("uinput failed: {err}"))
                                            .await;
                                        continue;
                                    }
                                }
                            }
                        }
                        let result = injector
                            .as_mut()
                            .map(|injector| injector.apply(&batch.events));
                        match result {
                            Some(Ok(())) => {
                                if has_absolute {
                                    // The compositor may accept the ABS
                                    // device but ignore its events. Try the
                                    // X11 warp as well; on Wayland it is a
                                    // no-op, on X11 it is the fallback.
                                    if let Err(err) = x11_warp_absolute(&batch.events) {
                                        tracing::debug!(%err, "X11 absolute warp fallback was a no-op");
                                    }
                                }
                                reply(&out_tx, true, "applied").await
                            }
                            _ if has_absolute => match x11_warp_absolute(&batch.events) {
                                Ok(()) => reply(&out_tx, true, "applied via X11").await,
                                Err(err) => {
                                    reply(&out_tx, false, format!("absolute warp failed: {err}"))
                                        .await
                                }
                            },
                            Some(Err(err)) => {
                                reply(&out_tx, false, format!("apply failed: {err}")).await
                            }
                            None => reply(&out_tx, false, "uinput unavailable").await,
                        }
                    }
                    Request::ApplyFast { batch } => {
                        if injector.is_none() {
                            match Injector::new() {
                                Ok(new_injector) => injector = Some(new_injector),
                                Err(err) => {
                                    tracing::warn!(%err, "uinput initialization failed");
                                    continue;
                                }
                            }
                        }
                        if let Err(err) = injector
                            .as_mut()
                            .expect("injector initialized")
                            .apply(&batch.events)
                        {
                            tracing::warn!(%err, "fast input apply failed");
                        }
                    }
                    Request::Shutdown => {
                        reply(&out_tx, true, "shutting down").await;
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        std::process::exit(0);
                    }
                    Request::ReleaseAll => {
                        let result = match injector.as_mut() {
                            Some(injector) => injector.release_all(),
                            None => Ok(()),
                        };
                        match result {
                            Ok(()) => reply(&out_tx, true, "released all").await,
                            Err(err) => {
                                reply(&out_tx, false, format!("release failed: {err}")).await;
                            }
                        }
                    }
                }
            }
            prepared_new = prewarm_rx.recv() => {
                prewarm_pending = false;
                if let Some((candidate, empty)) = prepared_new {
                    if empty {
                        no_input_until =
                            Some(Instant::now() + Duration::from_secs(5));
                        if let Some(tx) = pending_grab.take() {
                            reply(&tx, false, "no keyboard or pointer found").await;
                        }
                    } else if let Some(candidate) = candidate {
                        no_input_until = None;
                        if let Some(tx) = pending_grab.take() {
                            if capture.is_none() {
                                match Capture::start_prepared(candidate).await {
                                    Ok(mut new_capture) => {
                                        capture_events = new_capture.take_events();
                                        capture = Some(new_capture);
                                        reply(&tx, true, "grabbed").await;
                                    }
                                    Err(err) => {
                                        reply(&tx, false, format!("grab failed: {err}")).await;
                                    }
                                }
                            } else {
                                reply(&tx, false, "already capturing").await;
                            }
                        } else if prepared.is_none() && capture.is_none() {
                            prepared = Some(candidate);
                        }
                    } else if let Some(tx) = pending_grab.take() {
                        reply(&tx, false, "capture prewarm failed").await;
                    }
                }
            }
            event = async {
                match capture_events.as_mut() {
                    Some(events) => events.recv().await,
                    None => std::future::pending::<Option<InputEvent>>().await,
                }
            } => {
                match event {
                    Some(event) => {
                        let mut events = Vec::with_capacity(32);
                        events.push(event);
                        while events.len() < 64 {
                            match capture_events.as_mut().and_then(|rx| rx.try_recv().ok()) {
                                Some(event) => events.push(event),
                                None => break,
                            }
                        }
                        if tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out_tx.send(WireMessage::Events { events }),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    None => {
                        tracing::warn!("capture ended; closing helper client");
                        break;
                    }
                }
            }
            _ = watchdog_tick.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            _ = monitor_tick.tick(), if monitor_requested => {
                let devices = match discover() {
                    Ok(devices) => devices,
                    Err(err) => {
                        tracing::warn!(%err, "local monitor rediscovery failed");
                        Vec::new()
                    }
                };
                if devices.is_empty() {
                    if monitor.is_some()
                        && tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out_tx.send(WireMessage::MonitorLost),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if let Some(mut old) = monitor.take() {
                        old.stop();
                    }
                    local_activity = None;
                } else {
                    match LocalMonitor::start(&devices).await {
                        Ok(mut new_monitor) => {
                            if let Some(mut old) = monitor.take() {
                                old.stop();
                            }
                            local_activity = new_monitor.take_activity();
                            monitor = Some(new_monitor);
                        }
                        Err(err) => {
                            tracing::warn!(%err, "local monitor refresh failed");
                            if monitor.is_none()
                                && tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out_tx.send(WireMessage::MonitorLost),
                        )
                        .await
                        .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
            activity = async {
                match local_activity.as_mut() {
                    Some(activity) => activity.recv().await,
                    None => std::future::pending::<Option<()>>().await,
                }
            } => {
                match activity {
                    Some(()) => {
                        if tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out_tx.send(WireMessage::LocalActivity),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    None => {
                        local_activity = None;
                        monitor = None;
                        if monitor_requested
                            && tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out_tx.send(WireMessage::MonitorLost),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(mut capture) = capture {
        capture.stop_and_drain().await;
    }
    if let Some(mut monitor) = monitor {
        monitor.stop();
    }
    if let Some(injector) = injector.as_mut() {
        if let Err(err) = injector.release_all() {
            tracing::warn!(%err, "helper cleanup could not release keys");
        }
    }
    reader.abort();
    writer.abort();
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    Ok(())
}

fn x11_warp_absolute(events: &[InputEvent]) -> io::Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let mut absolute = [None; 2];
    for event in events {
        if event.kind == 3 && event.code < 2 {
            absolute[event.code as usize] = Some(event.value);
        }
    }
    let (connection, screen_number) =
        x11rb::connect(None).map_err(|err| io::Error::other(format!("X11 connect: {err}")))?;
    let root = connection.setup().roots[screen_number].root;
    let geometry = connection
        .get_geometry(root)
        .map_err(|err| io::Error::other(format!("X11 geometry: {err}")))?
        .reply()
        .map_err(|err| io::Error::other(format!("X11 geometry: {err}")))?;
    let map = |value: Option<i32>, extent: u16| -> i16 {
        let extent = i32::from(extent.max(2) - 1);
        let value = value.unwrap_or(0).clamp(0, 32_767);
        ((value * extent / 32_767).clamp(0, i32::from(i16::MAX))) as i16
    };
    connection
        .warp_pointer(
            x11rb::NONE,
            root,
            0,
            0,
            0,
            0,
            map(absolute[0], geometry.width),
            map(absolute[1], geometry.height),
        )
        .map_err(|err| io::Error::other(format!("X11 warp: {err}")))?
        .check()
        .map_err(|err| io::Error::other(format!("X11 warp: {err}")))?;
    connection
        .flush()
        .map_err(|err| io::Error::other(format!("X11 flush: {err}")))
}

async fn reply(out: &mpsc::Sender<WireMessage>, ok: bool, message: impl Into<String>) {
    let message = WireMessage::Reply {
        ok,
        message: message.into(),
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), out.send(message)).await;
}
