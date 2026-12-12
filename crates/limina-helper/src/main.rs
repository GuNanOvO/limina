//! Privileged input helper: the only process with evdev/uinput access.
//! `unsafe` is denied except for the single raw-descriptor adoption required
//! by systemd socket activation.

#![deny(unsafe_code)]

#[cfg(unix)]
mod auth;
#[cfg(windows)]
mod windows_main;

#[cfg(unix)]
mod unix {

    use std::fs;
    use std::io;
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use limina_helper::{Request, WireMessage};
    use limina_input::{
        Capture, Injector, LocalMonitor, LocalMonitorEvent, PreparedCapture, discover,
    };
    use limina_proto::{InputBatch, InputEvent};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::mpsc;

    use crate::auth::{ClientSlot, accept_client};

    #[derive(Debug, Parser)]
    #[command(
        name = "limina-helper",
        version,
        about = "Limina privileged input helper"
    )]
    pub(crate) struct Args {
        #[arg(long, default_value = "/run/limina-helper/helper.sock")]
        pub(crate) socket: PathBuf,
        #[arg(long)]
        pub(crate) socket_group: Option<String>,
        #[arg(long)]
        pub(crate) require_exe: Option<PathBuf>,
        #[arg(long)]
        pub(crate) require_unit: Option<String>,
        #[arg(long)]
        pub(crate) require_user: Option<String>,
    }

    #[tokio::main]
    pub(crate) async fn run() -> Result<(), Box<dyn std::error::Error>> {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .init();
        let args = Args::parse();
        let listener = match activated_listener_fd() {
            Some(fd) => {
                if args.socket_group.is_some() {
                    tracing::warn!("--socket-group is ignored for a socket-activated listener");
                }
                let listener = inherited_unix_listener(fd)?;
                tracing::info!(fd, "limina-helper listening on socket-activated fd");
                listener
            }
            None => {
                let listener = bind_manual_socket(&args)?;
                tracing::info!(socket = %args.socket.display(), "limina-helper listening");
                listener
            }
        };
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

        let client_slot = Arc::new(ClientSlot::new());
        let mut watchdog_tick = tokio::time::interval(std::time::Duration::from_secs(5));
        watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = watchdog_tick.tick() => {
                    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                }
                accepted = accept_client(&listener, &args, &client_slot) => {
                    if let Err(err) = accepted {
                        tracing::warn!(%err, "helper accept failed");
                    }
                }
            }
        }
    }

    const SD_LISTEN_FDS_START: RawFd = 3;

    fn socket_activation_fd(
        listen_pid: Option<&str>,
        listen_fds: Option<&str>,
        self_pid: u32,
    ) -> Option<RawFd> {
        let pid = listen_pid?.trim().parse::<u32>().ok()?;
        if pid != self_pid {
            return None;
        }
        let fds = listen_fds?.trim().parse::<u32>().ok()?;
        (fds >= 1).then_some(SD_LISTEN_FDS_START)
    }

    fn activated_listener_fd() -> Option<RawFd> {
        let listen_pid = std::env::var("LISTEN_PID").ok();
        let listen_fds = std::env::var("LISTEN_FDS").ok();
        socket_activation_fd(
            listen_pid.as_deref(),
            listen_fds.as_deref(),
            std::process::id(),
        )
    }

    #[allow(unsafe_code)]
    fn inherited_unix_listener(fd: RawFd) -> io::Result<UnixListener> {
        let metadata = fs::metadata(format!("/proc/self/fd/{fd}"))?;
        if !std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("inherited fd {fd} is not a socket"),
            ));
        }
        // SAFETY: socket activation guarantees fd is an open Unix socket passed to
        // this process at exec time; the /proc check above confirms the descriptor
        // is open and refers to a socket. No other owner exists, the process never
        // touches the raw descriptor again, and `from_raw_fd` is called exactly
        // once, after which the `UnixListener` owns and closes it.
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
        listener.set_nonblocking(true)?;
        UnixListener::from_std(listener)
    }

    fn bind_manual_socket(args: &Args) -> io::Result<UnixListener> {
        if let Some(parent) = args.socket.parent() {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        }
        match fs::remove_file(&args.socket) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let listener = UnixListener::bind(&args.socket)?;
        fs::set_permissions(&args.socket, fs::Permissions::from_mode(0o660))?;
        if let Some(group) = args.socket_group.as_deref() {
            match gid_for_name(group) {
                Some(gid) => {
                    // Best-effort: an unprivileged helper keeps the process group
                    // instead of failing when it may not chown to `group`.
                    if let Err(err) = std::os::unix::fs::chown(&args.socket, None, Some(gid)) {
                        tracing::warn!(group, %err, "socket group chown failed; keeping process group");
                    }
                }
                None => tracing::warn!(group, "socket group not found"),
            }
        }
        Ok(listener)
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

    fn monitor_needs_refresh(has_monitor: bool, has_activity: bool) -> bool {
        !(has_monitor && has_activity)
    }

    struct ClientState {
        injector: Option<Injector>,
        prepared: Option<PreparedCapture>,
        capture: Option<Capture>,
        no_input_until: Option<Instant>,
        prewarm_tx: mpsc::Sender<(Option<PreparedCapture>, bool)>,
        prewarm_pending: bool,
        grab_requested: bool,
        capture_events: Option<mpsc::Receiver<InputEvent>>,
        monitor: Option<LocalMonitor>,
        local_activity: Option<mpsc::Receiver<LocalMonitorEvent>>,
        monitor_requested: bool,
    }

    async fn handle_ping(out: &mpsc::Sender<WireMessage>) {
        reply(out, true, "limina-helper").await;
    }

    async fn handle_warmup(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        if state.injector.is_none() {
            match Injector::new() {
                Ok(new_injector) => state.injector = Some(new_injector),
                Err(err) => {
                    reply(out, false, format!("uinput failed: {err}")).await;
                    return;
                }
            }
        }
        if state.prepared.is_none() {
            if let Ok(devices) = discover() {
                if devices.is_empty() {
                    state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
                } else {
                    state.no_input_until = None;
                    state.prepared = Capture::prepare(&devices).ok();
                }
            }
        }
        reply(out, true, "warm").await;
    }

    async fn handle_prepare(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        if let Some(capture) = state.capture.as_ref() {
            reply(
                out,
                true,
                if capture.is_paused() {
                    "already prepared"
                } else {
                    "already grabbing"
                },
            )
            .await;
            return;
        }
        if state.prepared.is_some() {
            reply(out, true, "already prepared").await;
            return;
        }
        if state.prewarm_pending {
            reply(out, false, "capture prewarm in progress").await;
            return;
        }
        if state
            .no_input_until
            .is_some_and(|until| Instant::now() < until)
        {
            reply(out, false, "no keyboard or pointer found").await;
            return;
        }
        state.prewarm_pending = true;
        start_prewarm(&state.prewarm_tx);
        reply(out, true, "capture prewarm started").await;
    }

    async fn handle_grab(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        if let Some(capture) = state.capture.as_mut() {
            if capture.is_paused() {
                match capture.resume().await {
                    Ok(()) => {
                        // The event receiver was taken when this
                        // capture was first created; resume
                        // keeps using the same channel.
                        reply(out, true, "grabbed").await;
                    }
                    Err(err) => {
                        reply(out, false, format!("grab failed: {err}")).await;
                    }
                }
            } else {
                reply(out, true, "already grabbing").await;
            }
            return;
        }
        if state.capture.is_none() && state.prepared.is_none() {
            state.grab_requested = true;
            if state.prewarm_pending {
                reply(out, false, "capture prewarm in progress").await;
                return;
            }
            if state
                .no_input_until
                .is_some_and(|until| Instant::now() < until)
            {
                state.grab_requested = false;
                reply(out, false, "no keyboard or pointer found").await;
                return;
            }
            // A prewarm can take hundreds of milliseconds on a slow device scan.
            // Acknowledge now and report the result with WireMessage::Captured;
            // blocking this connection would also block release and warp.
            state.prewarm_pending = true;
            start_prewarm(&state.prewarm_tx);
            reply(out, false, "capture prewarm in progress").await;
            return;
        }
        state.grab_requested = false;
        let prepared_capture = state.prepared.take();
        let result = if let Some(prepared_capture) = prepared_capture {
            match Capture::start_prepared(prepared_capture).await {
                Ok(capture) => Ok(capture),
                Err(err) => {
                    tracing::warn!(%err, "prepared capture failed; re-discovering");
                    match discover() {
                        Ok(devices) if devices.is_empty() => {
                            state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
                            reply(out, false, "no keyboard or pointer found").await;
                            return;
                        }
                        Ok(devices) => Capture::start(&devices).await,
                        Err(err) => {
                            reply(out, false, format!("discover failed: {err}")).await;
                            return;
                        }
                    }
                }
            }
        } else {
            match discover() {
                Ok(devices) if devices.is_empty() => {
                    state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
                    reply(out, false, "no keyboard or pointer found").await;
                    return;
                }
                Ok(devices) => Capture::start(&devices).await,
                Err(err) => {
                    reply(out, false, format!("discover failed: {err}")).await;
                    return;
                }
            }
        };
        match result {
            Ok(mut new_capture) => {
                state.no_input_until = None;
                state.capture_events = new_capture.take_events();
                state.capture = Some(new_capture);
                reply(out, true, "grabbed").await;
            }
            Err(err) => {
                reply(out, false, format!("grab failed: {err}")).await;
            }
        }
    }

    async fn handle_release(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        // Focus moved away while a prewarm was in flight. Do not create a capture
        // behind the caller's back; the completion will only prepare devices.
        state.grab_requested = false;
        if let Some(capture) = state.capture.as_mut() {
            let _ = capture.pause().await;
        }
        if let Some(events) = state.capture_events.as_mut() {
            while events.try_recv().is_ok() {}
        }
        reply(out, true, "released").await;
        if state.capture.is_none()
            && !state.prewarm_pending
            && state.prepared.is_none()
            && !state
                .no_input_until
                .is_some_and(|until| Instant::now() < until)
        {
            state.prewarm_pending = true;
            start_prewarm(&state.prewarm_tx);
        }
    }

    async fn handle_monitor_local(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        if let Some(mut old) = state.monitor.take() {
            old.stop();
        }
        state.local_activity = None;
        state.monitor_requested = true;
        match discover() {
            Ok(devices) if devices.is_empty() => {
                // No physical pointer/keyboard means no local edge can be
                // mistaken for remote injection. Treat this as a healthy
                // attribution state instead of disabling target handoff on
                // headless or input-less nodes. `monitor_tick` will install a
                // real monitor if devices appear later.
                reply(out, true, "monitor ready; no local devices").await;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::MonitorReady),
                )
                .await;
            }
            Ok(devices) => match LocalMonitor::start(&devices).await {
                Ok(mut new_monitor) => {
                    state.local_activity = new_monitor.take_activity();
                    state.monitor = Some(new_monitor);
                    reply(out, true, "monitoring local input").await;
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        out.send(WireMessage::MonitorReady),
                    )
                    .await;
                }
                Err(err) => {
                    reply(out, false, format!("monitor failed: {err}")).await;
                }
            },
            Err(err) => {
                reply(out, false, format!("discover failed: {err}")).await;
            }
        }
    }

    async fn handle_monitor_stop(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        state.monitor_requested = false;
        if let Some(mut old) = state.monitor.take() {
            old.stop();
        }
        state.local_activity = None;
        reply(out, true, "monitor stopped").await;
    }

    async fn handle_apply(
        state: &mut ClientState,
        out: &mpsc::Sender<WireMessage>,
        batch: &InputBatch,
    ) {
        let has_absolute = batch.events.iter().any(|event| event.kind == 3);
        if state.injector.is_none() {
            match Injector::new() {
                Ok(new_injector) => state.injector = Some(new_injector),
                Err(err) => {
                    if !has_absolute {
                        reply(out, false, format!("uinput failed: {err}")).await;
                        return;
                    }
                }
            }
        }
        let result = state
            .injector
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
                reply(out, true, "applied").await
            }
            _ if has_absolute => match x11_warp_absolute(&batch.events) {
                Ok(()) => reply(out, true, "applied via X11").await,
                Err(err) => reply(out, false, format!("absolute warp failed: {err}")).await,
            },
            Some(Err(err)) => reply(out, false, format!("apply failed: {err}")).await,
            None => reply(out, false, "uinput unavailable").await,
        }
    }

    async fn handle_apply_fast(state: &mut ClientState, batch: &InputBatch) {
        if state.injector.is_none() {
            match Injector::new() {
                Ok(new_injector) => state.injector = Some(new_injector),
                Err(err) => {
                    tracing::warn!(%err, "uinput initialization failed");
                    return;
                }
            }
        }
        if let Err(err) = state
            .injector
            .as_mut()
            .expect("injector initialized")
            .apply(&batch.events)
        {
            tracing::warn!(%err, "fast input apply failed");
        }
    }

    async fn handle_shutdown(out: &mpsc::Sender<WireMessage>) {
        reply(out, true, "shutting down").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        std::process::exit(0);
    }

    async fn handle_release_all(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
        let result = match state.injector.as_mut() {
            Some(injector) => injector.release_all(),
            None => Ok(()),
        };
        match result {
            Ok(()) => reply(out, true, "released all").await,
            Err(err) => {
                reply(out, false, format!("release failed: {err}")).await;
            }
        }
    }

    async fn handle_prewarm_complete(
        state: &mut ClientState,
        out: &mpsc::Sender<WireMessage>,
        prepared_new: Option<(Option<PreparedCapture>, bool)>,
    ) {
        state.prewarm_pending = false;
        // Consume the intent once: a release that arrived while prewarming has
        // already cleared it, and must not be overridden by this completion.
        let requested = std::mem::take(&mut state.grab_requested);
        let Some((candidate, empty)) = prepared_new else {
            if requested {
                captured(out, false, "capture prewarm failed").await;
            }
            return;
        };
        if empty {
            state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
            if requested {
                captured(out, false, "no keyboard or pointer found").await;
            }
        } else if let Some(candidate) = candidate {
            state.no_input_until = None;
            if requested {
                if state.capture.is_none() {
                    match Capture::start_prepared(candidate).await {
                        Ok(mut new_capture) => {
                            state.capture_events = new_capture.take_events();
                            state.capture = Some(new_capture);
                            captured(out, true, "grabbed").await;
                        }
                        Err(err) => {
                            captured(out, false, format!("grab failed: {err}")).await;
                        }
                    }
                } else {
                    captured(out, false, "already capturing").await;
                }
            } else if state.prepared.is_none() && state.capture.is_none() {
                state.prepared = Some(candidate);
            }
        } else if requested {
            captured(out, false, "capture prewarm failed").await;
        }
    }

    async fn captured(out: &mpsc::Sender<WireMessage>, ok: bool, message: impl Into<String>) {
        let message = WireMessage::Captured {
            ok,
            message: message.into(),
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), out.send(message)).await;
    }

    async fn handle_capture_event(
        state: &mut ClientState,
        out: &mpsc::Sender<WireMessage>,
        event: Option<InputEvent>,
    ) -> bool {
        match event {
            Some(event) => {
                let mut events = Vec::with_capacity(32);
                events.push(event);
                while events.len() < 64 {
                    match state
                        .capture_events
                        .as_mut()
                        .and_then(|rx| rx.try_recv().ok())
                    {
                        Some(event) => events.push(event),
                        None => break,
                    }
                }
                if tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::Events { events }),
                )
                .await
                .is_err()
                {
                    return false;
                }
            }
            None => {
                tracing::warn!("capture ended; closing helper client");
                return false;
            }
        }
        true
    }

    async fn handle_monitor_tick(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) -> bool {
        // A healthy monitor already receives every device event. Restarting
        // it every five seconds re-scans /dev/input and opens every device on
        // this async request loop, which blocks Apply/Warp long enough to
        // freeze injected input. Only rediscover after the monitor was lost.
        if !monitor_needs_refresh(state.monitor.is_some(), state.local_activity.is_some()) {
            return true;
        }
        let devices = match discover() {
            Ok(devices) => devices,
            Err(err) => {
                tracing::warn!(%err, "local monitor rediscovery failed");
                Vec::new()
            }
        };
        if devices.is_empty() {
            if state.monitor.is_some()
                && tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::MonitorLost),
                )
                .await
                .is_err()
            {
                return false;
            }
            if let Some(mut old) = state.monitor.take() {
                old.stop();
            }
            state.local_activity = None;
        } else {
            match LocalMonitor::start(&devices).await {
                Ok(mut new_monitor) => {
                    if let Some(mut old) = state.monitor.take() {
                        old.stop();
                    }
                    state.local_activity = new_monitor.take_activity();
                    state.monitor = Some(new_monitor);
                    if tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        out.send(WireMessage::MonitorReady),
                    )
                    .await
                    .is_err()
                    {
                        return false;
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "local monitor refresh failed");
                    if state.monitor.is_none()
                        && tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            out.send(WireMessage::MonitorLost),
                        )
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    async fn handle_local_activity(
        state: &mut ClientState,
        out: &mpsc::Sender<WireMessage>,
        activity: Option<LocalMonitorEvent>,
    ) -> bool {
        match activity {
            Some(event) => {
                let key = matches!(event, LocalMonitorEvent::Key(_));
                if tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::LocalActivity { key }),
                )
                .await
                .is_err()
                {
                    return false;
                }
                if let LocalMonitorEvent::Key(event) = event {
                    if tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        out.send(WireMessage::LocalKey { event }),
                    )
                    .await
                    .is_err()
                    {
                        return false;
                    }
                }
            }
            None => {
                state.local_activity = None;
                state.monitor = None;
                if state.monitor_requested
                    && tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        out.send(WireMessage::MonitorLost),
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) async fn handle_client(stream: UnixStream) -> io::Result<()> {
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

        let (prewarm_tx, mut prewarm_rx) = mpsc::channel::<(Option<PreparedCapture>, bool)>(1);
        let mut state = ClientState {
            injector: None,
            prepared: None,
            capture: None,
            // Input-less targets would otherwise rescan every /dev/input/event*
            // on every Approach (up to 10 Hz), blocking injection and warp.
            no_input_until: None,
            prewarm_tx,
            prewarm_pending: false,
            grab_requested: false,
            capture_events: None,
            monitor: None,
            local_activity: None,
            monitor_requested: false,
        };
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
                        Request::Ping => handle_ping(&out_tx).await,
                    Request::Version => {
                        reply(&out_tx, true, &limina_helper::wire_version()).await
                    }
                        Request::Warmup => handle_warmup(&mut state, &out_tx).await,
                        Request::Prepare => handle_prepare(&mut state, &out_tx).await,
                        Request::Grab => handle_grab(&mut state, &out_tx).await,
                        Request::Release => handle_release(&mut state, &out_tx).await,
                        Request::MonitorLocal => handle_monitor_local(&mut state, &out_tx).await,
                        Request::MonitorStop => handle_monitor_stop(&mut state, &out_tx).await,
                        Request::Apply { batch } => handle_apply(&mut state, &out_tx, &batch).await,
                        Request::ApplyFast { batch } => handle_apply_fast(&mut state, &batch).await,
                        Request::Shutdown => handle_shutdown(&out_tx).await,
                        Request::ReleaseAll => handle_release_all(&mut state, &out_tx).await,
                    }
                }
                prepared_new = prewarm_rx.recv() => {
                    handle_prewarm_complete(&mut state, &out_tx, prepared_new).await;
                }
                event = async {
                    match state.capture_events.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending::<Option<InputEvent>>().await,
                    }
                } => {
                    if !handle_capture_event(&mut state, &out_tx, event).await {
                        break;
                    }
                }
                _ = watchdog_tick.tick() => {
                    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                }
                _ = monitor_tick.tick(), if state.monitor_requested => {
                    if !handle_monitor_tick(&mut state, &out_tx).await {
                        break;
                    }
                }
                activity = async {
                    match state.local_activity.as_mut() {
                        Some(activity) => activity.recv().await,
                        None => std::future::pending::<Option<LocalMonitorEvent>>().await,
                    }
                } => {
                    if !handle_local_activity(&mut state, &out_tx, activity).await {
                        break;
                    }
                }
            }
        }

        if let Some(mut capture) = state.capture.take() {
            capture.stop_and_drain().await;
        }
        if let Some(mut monitor) = state.monitor.take() {
            monitor.stop();
        }
        if let Some(injector) = state.injector.as_mut() {
            if let Err(err) = injector.release_all() {
                tracing::warn!(%err, "helper cleanup could not release keys");
            }
        }
        reader.abort();
        writer.abort();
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::sync::mpsc;

        fn test_state(
            prewarm_pending: bool,
            grab_requested: bool,
        ) -> (ClientState, mpsc::Receiver<(Option<PreparedCapture>, bool)>) {
            let (prewarm_tx, prewarm_rx) = mpsc::channel(1);
            (
                ClientState {
                    injector: None,
                    prepared: None,
                    capture: None,
                    no_input_until: None,
                    prewarm_tx,
                    prewarm_pending,
                    grab_requested,
                    capture_events: None,
                    monitor: None,
                    local_activity: None,
                    monitor_requested: false,
                },
                prewarm_rx,
            )
        }

        #[tokio::test]
        async fn grab_acknowledges_a_pending_prewarm_immediately() {
            let (mut state, _prewarm_rx) = test_state(true, false);
            let (out_tx, mut out_rx) = mpsc::channel(4);
            handle_grab(&mut state, &out_tx).await;
            assert!(state.grab_requested);
            match out_rx.try_recv().expect("grab reply") {
                WireMessage::Reply { ok, message } => {
                    assert!(!ok);
                    assert!(message.contains("prewarm"), "{message}");
                }
                other => panic!("unexpected reply: {other:?}"),
            }
        }

        #[tokio::test]
        async fn failed_deferred_grab_reports_a_capture_update() {
            let (mut state, _prewarm_rx) = test_state(true, true);
            let (out_tx, mut out_rx) = mpsc::channel(4);
            handle_prewarm_complete(&mut state, &out_tx, Some((None, true))).await;
            assert!(!state.grab_requested);
            assert!(state.no_input_until.is_some());
            match out_rx.try_recv().expect("capture update") {
                WireMessage::Captured { ok, message } => {
                    assert!(!ok);
                    assert!(message.contains("no keyboard"), "{message}");
                }
                other => panic!("unexpected update: {other:?}"),
            }
        }

        #[test]
        fn healthy_monitor_is_not_rescanned_on_every_tick() {
            assert!(!monitor_needs_refresh(true, true));
            assert!(monitor_needs_refresh(false, true));
            assert!(monitor_needs_refresh(true, false));
        }

        #[test]
        fn socket_activation_accepts_matching_pid() {
            assert_eq!(
                socket_activation_fd(Some("4242"), Some("1"), 4242),
                Some(SD_LISTEN_FDS_START)
            );
            assert_eq!(
                socket_activation_fd(Some("4242"), Some("3"), 4242),
                Some(SD_LISTEN_FDS_START)
            );
        }

        #[test]
        fn socket_activation_rejects_pid_mismatch() {
            assert_eq!(socket_activation_fd(Some("4241"), Some("1"), 4242), None);
        }

        #[test]
        fn socket_activation_rejects_zero_or_malformed_fds() {
            assert_eq!(socket_activation_fd(Some("4242"), Some("0"), 4242), None);
            assert_eq!(socket_activation_fd(Some("4242"), Some("-1"), 4242), None);
            assert_eq!(socket_activation_fd(Some("4242"), Some("many"), 4242), None);
        }

        #[test]
        fn socket_activation_rejects_missing_environment() {
            assert_eq!(socket_activation_fd(None, Some("1"), 4242), None);
            assert_eq!(socket_activation_fd(Some("4242"), None, 4242), None);
            assert_eq!(
                socket_activation_fd(Some("not-a-pid"), Some("1"), 4242),
                None
            );
        }
    }
}

#[cfg(unix)]
fn main() {
    if let Err(err) = unix::run() {
        eprintln!("limina-helper: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    windows_main::run()
}
