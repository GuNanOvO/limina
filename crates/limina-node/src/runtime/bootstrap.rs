//! Runtime bootstrap: configuration, stores, mesh, and the event loop start.

use super::*;

use crate::audit::AuditLog;
use crate::control::ControlDeps;
use crate::helper_bridge::HelperSessionSource;
#[cfg(windows)]
use crate::helper_bridge::{PortableHelper, portable_helper_plan};
use limina_ipc::{NetworkView, PeerView};
use limina_proto::LayoutAnnounce;

fn normalize_emergency_gesture(settings: &mut LocalSettings, settings_path: &std::path::Path) {
    if EmergencyConfig::from_settings(settings).is_ok() {
        return;
    }
    let fallback = LocalSettings::default();
    let fallback_shortcut = if fallback.emergency_single_key {
        "F12".to_owned()
    } else {
        "LCtrl+LAlt+LShift+F12".to_owned()
    };
    tracing::warn!(
        target: "limina_node::runtime",
        "invalid emergency gesture in local settings; restoring the default gesture and persisting it"
    );
    settings.emergency_shortcut = fallback_shortcut;
    settings.emergency_single_key = fallback.emergency_single_key;
    settings.emergency_trigger_mode = fallback.emergency_trigger_mode;
    settings.emergency_tap_count = fallback.emergency_tap_count;
    settings.emergency_hold_ms = fallback.emergency_hold_ms;
    settings.emergency_double_tap_ms = fallback.emergency_double_tap_ms;
    settings.emergency_allow_inactive = fallback.emergency_allow_inactive;
    if let Err(err) = settings.save(settings_path) {
        tracing::warn!(target: "limina_node::runtime", %err, "could not persist repaired emergency gesture");
    }
}

fn normalize_edge_suppress_shortcut(
    settings: &mut LocalSettings,
    settings_path: &std::path::Path,
    emergency: Option<&Shortcut>,
) -> Shortcut {
    let valid = suppress::parse_shortcut_setting(settings)
        .ok()
        .filter(|rule| emergency.is_none_or(|emergency| !shortcuts_conflict(rule, emergency)));
    if let Some(rule) = valid {
        return rule;
    }
    let (text, rule) = [
        "LCtrl+LAlt+LShift+Pause",
        "LCtrl+LAlt+LShift+Menu",
        "LCtrl+LAlt+LShift+F13",
    ]
    .into_iter()
    .filter_map(|text| {
        suppress::parse_shortcut_setting(&LocalSettings {
            edge_suppress_shortcut: text.to_owned(),
            ..LocalSettings::default()
        })
        .ok()
        .map(|rule| (text, rule))
    })
    .find(|(_, rule)| emergency.is_none_or(|emergency| !shortcuts_conflict(rule, emergency)))
    .unwrap_or_else(|| {
        let rule =
            parse_shortcut("Ctrl+Alt+Shift+F8").expect("fallback edge suppress shortcut parses");
        ("Ctrl+Alt+Shift+F8", rule)
    });
    tracing::warn!(
        target: "limina_node::runtime",
        "invalid or conflicting edge suppress shortcut in local settings; restoring `{text}`"
    );
    settings.edge_suppress_shortcut = text.to_owned();
    if let Err(err) = settings.save(settings_path) {
        tracing::warn!(target: "limina_node::runtime", %err, "could not persist repaired edge suppress shortcut");
    }
    rule
}

struct PreparedBootstrap {
    paths: Paths,
    audit: Option<Arc<AuditLog>>,
    settings_path: PathBuf,
    settings: LocalSettings,
    shortcut_rules: Vec<Shortcut>,
    suppress_rule: Shortcut,
    pointer_scaler: PointerScaler,
}

fn prepare_bootstrap(args: &Args) -> Result<PreparedBootstrap, Box<dyn std::error::Error>> {
    let paths = match (&args.config_dir, &args.runtime_dir) {
        (Some(config), Some(runtime)) => Paths::from_dirs(config, runtime),
        (None, None) => Paths::from_env()?,
        _ => return Err("--config-dir and --runtime-dir must be used together".into()),
    };
    fs::create_dir_all(&paths.config_dir)?;
    #[cfg(windows)]
    limina_config::secure_directory(&paths.config_dir)?;
    #[cfg(unix)]
    let _ = fs::set_permissions(&paths.config_dir, fs::Permissions::from_mode(0o700));
    #[cfg(windows)]
    if let Some(path) = args.audit_log.as_deref() {
        let parent = path
            .parent()
            .ok_or("--audit-log must name a file inside the service config directory")?;
        if !parent.starts_with(&paths.config_dir) {
            return Err(
                "--audit-log must be inside the service config directory on Windows".into(),
            );
        }
    }
    let audit = args
        .audit_log
        .as_deref()
        .map(AuditLog::open)
        .transpose()?
        .map(Arc::new);
    fs::create_dir_all(&paths.runtime_dir)?;
    let settings_path = paths.settings_path();
    #[allow(unused_mut)]
    let mut settings = LocalSettings::load(&settings_path)?;
    #[cfg(windows)]
    if !settings.allow_admin_windows {
        settings.remote_unlock = false;
        settings.remote_sas = false;
    }
    normalize_emergency_gesture(&mut settings, &settings_path);
    let emergency_text = if settings.emergency_shortcut.trim().is_empty() {
        if settings.emergency_single_key {
            "F12".to_owned()
        } else {
            "LCtrl+LAlt+LShift+F12".to_owned()
        }
    } else {
        settings.emergency_shortcut.trim().to_owned()
    };
    let emergency_rule = parse_shortcut(&emergency_text).ok();
    let suppress_rule =
        normalize_edge_suppress_shortcut(&mut settings, &settings_path, emergency_rule.as_ref());
    let (settings, shortcut_rules) =
        super::settings::apply_settings_patch(settings, &SettingsPatch::default())
            .map_err(|err| format!("invalid local settings: {err}"))?;
    let mut pointer_scaler = PointerScaler::default();
    if !pointer_scaler.set_scale(settings.pointer_scale) {
        tracing::warn!(target: "limina_node::runtime", "invalid pointer_scale in local settings; using 1.0");
    }
    Ok(PreparedBootstrap {
        paths,
        audit,
        settings_path,
        settings,
        shortcut_rules,
        suppress_rule,
        pointer_scaler,
    })
}

struct RuntimeStores {
    store: Arc<Mutex<PeerStore>>,
    network_state: Arc<Mutex<NetworkState>>,
    initial_peers: Vec<PeerView>,
    initial_layout: LayoutAnnounce,
    initial_active: Option<String>,
    initial_networks: Vec<NetworkView>,
    initial_topology: Option<TopologyAnnounce>,
    initial_presence: NetworkPresence,
}

fn load_runtime_stores(
    paths: &Paths,
    local: PeerId,
    name: &str,
    layout: &Arc<Mutex<Layout>>,
) -> Result<RuntimeStores, Box<dyn std::error::Error>> {
    let (store, network_state) = {
        let _config_lock = limina_config::lock_config_dir(&paths.config_dir)?;
        let store = Arc::new(Mutex::new(PeerStore::load(paths.peers_path())?));
        let mut network_state =
            NetworkState::load(NetworkStore::load(paths.networks_path())?, local)?;
        let alignment_store = limina_config::AlignmentStore::load(paths.alignment_path())?;
        if network_state.active() == Some(alignment_store.network_id())
            && !alignment_store.seams().is_empty()
            && let Some(mut topology) = network_state.topology().cloned()
        {
            let missing: Vec<_> = alignment_store
                .seams()
                .iter()
                .filter(|calibration| {
                    topology.calibration(&calibration.key).is_none()
                        && topology.contains(calibration.key.first.peer)
                        && topology.contains(calibration.key.second.peer)
                })
                .cloned()
                .collect();
            if crate::layout_projection::install_persisted_alignments(&mut topology, local, missing)
            {
                let _ = network_state.replace_topology(topology.announcement());
            }
        }
        network_state.set_local_name_locked(name)?;
        let _ = project_layout_from_topology(&network_state, layout, local);
        (store, network_state)
    };
    let network_state = Arc::new(Mutex::new(network_state));
    let initial_peers = peer_views(
        &store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        &HashSet::new(),
    );
    let initial_layout = layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .announcement();
    let (initial_active, initial_networks, initial_topology) = {
        let state = network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = state.active().map(ToOwned::to_owned);
        let networks = network_views(state.store(), &store, &HashSet::new(), active.as_deref());
        let topology = state.topology().map(|topology| topology.announcement());
        (active, networks, topology)
    };
    let initial_presence = if initial_active.is_some() {
        NetworkPresence::Active
    } else {
        NetworkPresence::Left
    };
    Ok(RuntimeStores {
        store,
        network_state,
        initial_peers,
        initial_layout,
        initial_active,
        initial_networks,
        initial_topology,
        initial_presence,
    })
}

fn build_discovery_announcement(
    args: &Args,
    local: PeerId,
    name: &str,
    listen_port: u16,
    network_state: &Arc<Mutex<NetworkState>>,
) -> Option<Arc<Mutex<limina_discovery::Announcement>>> {
    if !args.discovery {
        return None;
    }
    let pair_port = args
        .pair_listen
        .parse::<std::net::SocketAddr>()
        .map(|address| address.port())
        .unwrap_or(29382);
    let (network_id, network_name) = {
        let state = network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let network_id = state.active().map(ToOwned::to_owned);
        let network_name = network_id.as_ref().and_then(|id| {
            state
                .store()
                .get(id)
                .map(|record| limina_node::naming::network_display_name(Some(&record.name)))
        });
        (network_id, network_name)
    };
    Some(Arc::new(Mutex::new(
        limina_discovery::Announcement::node(local, name.to_owned(), listen_port)
            .with_pair_port(pair_port)
            .with_network(network_id, network_name),
    )))
}

struct StatusInit<'a> {
    args: &'a Args,
    settings: &'a LocalSettings,
    local: PeerId,
    name: &'a str,
    listen_port: u16,
    port_fallback_from: Option<u16>,
    peers: Vec<PeerView>,
    layout: LayoutAnnounce,
    active_network: Option<String>,
    networks: Vec<NetworkView>,
    topology: Option<TopologyAnnounce>,
    presence: NetworkPresence,
}

fn build_initial_status(init: StatusInit<'_>) -> Status {
    let StatusInit {
        args,
        settings,
        local,
        name,
        listen_port,
        port_fallback_from,
        peers,
        layout,
        active_network,
        networks,
        topology,
        presence,
    } = init;
    let mut status = Status {
        local_peer_id: hex(&local.0),
        mode: "Focus: self".to_owned(),
        lock: "Unknown".to_owned(),
        peer: None,
        epoch: 0,
        enabled: false,
        calibration_session: None,
        calibration_error: None,
        visual_cues: settings.visual_cues,
        shake_to_locate: settings.shake_to_locate,
        connected: false,
        listen_port,
        port_fallback_from,
        layout_revision: Some(layout.revision),
        remote_unlock: settings.remote_unlock,
        allow_admin_windows: settings.allow_admin_windows,
        seat: args.seat.clone(),
        local_input_present: None,
        emergency_allow_inactive: settings.emergency_allow_inactive,
        emergency_trigger_mode: settings.emergency_trigger_mode.as_str().to_owned(),
        emergency_tap_count: settings.emergency_tap_count,
        watchdog_last_action: String::new(),
        peers,
        last_peer_error: None,
        network_sync_error: None,
        visual_cue: None,
        helper_metrics: None,
        input_latency_p50_ms: None,
        input_latency_p99_ms: None,
        input_latency_samples: 0,
        mesh_rtt_ms: None,
        mesh_rttvar_ms: None,
        pointer_window_us: None,
        pointer_rate_pps: None,
        layout: Some(layout),
        layout_warning: None,
        active_network,
        networks,
        topology,
        peer_outputs: Vec::new(),
        pairing_active: false,
        pairing: None,
        pairing_error: None,
        pairing_result: None,
        blocked_shortcuts: settings.blocked_shortcuts.clone(),
        corner_deadzone_px: settings.corner_deadzone_px,
        edge_dwell_ms: settings.edge_dwell_ms,
        edge_push_px: settings.edge_push_px,
        pause_edge_while_modifier_held: settings.pause_edge_while_modifier_held,
        ignore_third_party_injected_input: settings.ignore_third_party_injected_input,
        capture_linux_touchpad: settings.capture_linux_touchpad,
        pointer_scale_milli: (settings.pointer_scale * 1000.0).round() as u16,
        peer_pointer_scales: settings.peer_pointer_scales.clone(),
        peer_scroll_scales: settings.peer_scroll_scales.clone(),
        peer_natural_scroll: settings.peer_natural_scroll.clone(),
        edge_suppressed: false,
        edge_suppress_shortcut: settings.effective_edge_suppress_shortcut(),
        edge_suppress_notice: None,
        presence: match presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        }
        .to_owned(),
        capture: "off".to_owned(),
        capture_effective: false,
        session: "unknown".to_owned(),
        capture_block_reason: None,
        outbound: None,
        inbounds: Vec::new(),
        reject: None,
        remote_lock_allowed: false,
        conflict_cooldown_ms: settings.conflict_cooldown_ms,
        conflict_pointer_preempts: settings.conflict_pointer_preempts,
        conflict_mode: settings.conflict_mode.as_str().to_owned(),
        emergency_shortcut: settings.emergency_shortcut.clone(),
        emergency_single_key: settings.emergency_single_key,
        emergency_hold_ms: settings.emergency_hold_ms,
        emergency_double_tap_ms: settings.emergency_double_tap_ms,
        watchdog_enabled: settings.watchdog_enabled,
        watchdog_timeout_ms: settings.watchdog_timeout_ms,
        watchdog_threshold: settings.watchdog_threshold,
        local_name: Some(name.to_owned()),
        pairing_peer_name: None,
        pairing_peer_fingerprint: None,
        ..Status::default()
    };
    crate::clipboard_runtime::apply_initial_status(&mut status, settings, args.no_clipboard);
    status
}

pub(super) async fn run_inner(
    args: Args,
    shutdown: Option<Arc<AtomicBool>>,
    drained: Option<Arc<AtomicBool>>,
    power_events: Option<mpsc::Receiver<(bool, std::sync::mpsc::SyncSender<()>)>>,
    helper_restart: Option<super::HelperRestart>,
) -> Result<(), Box<dyn std::error::Error>> {
    let PreparedBootstrap {
        paths,
        audit,
        settings_path,
        settings,
        shortcut_rules,
        suppress_rule,
        pointer_scaler,
    } = prepare_bootstrap(&args)?;
    let identity = Arc::new(Identity::load_or_create(&paths.config_dir)?);
    let layout = Arc::new(Mutex::new(Layout::new()));
    let local = identity.peer_id();
    let daemon_uid = libc_getuid();
    let uid = args.target_uid.unwrap_or(daemon_uid);
    let hostname = gethostname::gethostname()
        .into_string()
        .ok()
        .and_then(|name| (!name.trim().is_empty()).then_some(name));
    let name = limina_node::naming::resolve_device_name(
        args.name.as_deref(),
        settings.device_name.as_deref(),
        hostname.as_deref(),
    );
    let RuntimeStores {
        store,
        network_state,
        initial_peers,
        initial_layout,
        initial_active,
        initial_networks,
        initial_topology,
        initial_presence,
    } = load_runtime_stores(&paths, local, &name, &layout)?;
    let listen: std::net::SocketAddr = args.listen.parse()?;
    let active_network_for_mesh = network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .unwrap_or("__inactive__")
        .to_owned();
    let (mesh_tx, mesh_rx) = mpsc::channel::<MeshEvent>(1024);
    let mesh: MeshHandle = start_mesh(
        identity.clone(),
        name.clone(),
        active_network_for_mesh.clone(),
        store.clone(),
        listen,
        args.advertise_port,
        mesh_tx,
    )
    .await?;
    let mesh_listen_port = mesh.listen_port();
    let mesh_advertise_port = args
        .advertise_port
        .filter(|port| *port != 0)
        .unwrap_or(mesh_listen_port);
    let discovery_announcement =
        build_discovery_announcement(&args, local, &name, mesh_advertise_port, &network_state);
    let active_network = initial_active.clone();
    let status = Arc::new(StatusFeed::new(build_initial_status(StatusInit {
        args: &args,
        settings: &settings,
        local,
        name: &name,
        listen_port: mesh_listen_port,
        port_fallback_from: mesh.port_fallback_from(),
        peers: initial_peers,
        layout: initial_layout,
        active_network: initial_active,
        networks: initial_networks,
        topology: initial_topology,
        presence: initial_presence,
    })));
    tokio::spawn(status.clone().run());
    let (events_tx, events_rx) = mpsc::channel::<Event>(CONTROL_CHANNEL);
    #[cfg(windows)]
    if let Some(mut power_events) = power_events {
        let events_tx = events_tx.clone();
        tokio::spawn(async move {
            while let Some((sleeping, done)) = power_events.recv().await {
                if events_tx
                    .send(Event::PrepareForSleep {
                        sleeping,
                        ack: Some(done),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    #[cfg(not(windows))]
    let _ = power_events;
    let (clipboard_gate_tx, clipboard_gate_rx) =
        tokio::sync::watch::channel(crate::bulk::ClipboardGateState::closed());
    let bulk = Arc::new(crate::bulk::BulkCoordinator::new(Some(mesh.clone())));
    let clipboard = crate::clipboard_runtime::new_coordinator(
        &settings,
        args.no_clipboard,
        local,
        status.clone(),
        Some(mesh.clone()),
        clipboard_gate_tx,
        bulk.clone(),
    );
    let clipboard_events = clipboard.events_sender();
    let shutdown_flag = shutdown
        .clone()
        .unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let mut peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)> = HashMap::new();
    let initial_outputs_revision = 1u64;
    {
        let (_, outputs) = local_outputs(&layout);
        peer_outputs.insert(local, (initial_outputs_revision, outputs));
        publish_peer_outputs(&status, &peer_outputs);
    }
    let pairing = Arc::new(PairingService {
        identity: identity.clone(),
        store: store.clone(),
        status: status.clone(),
        local,
        default_listen: args.pair_listen.clone(),
        session_port: mesh_advertise_port,
        task: Arc::new(Mutex::new(None)),
        events: events_tx.clone(),
        operation: Arc::new(tokio::sync::Mutex::new(())),
        networks: network_state.clone(),
        local_name: Arc::new(Mutex::new(name.clone())),
        discovery_announcement: discovery_announcement.clone(),
        connect_cancel: Arc::new(Mutex::new(None)),
        install_token: Arc::new(Mutex::new(None)),
        cooldown_until: Arc::new(Mutex::new(None)),
        code_ttl: crate::pairing::PAIRING_CODE_TTL,
        audit: audit.clone(),
    });
    #[cfg(unix)]
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| paths.runtime_dir.join("control.sock"));
    #[cfg(windows)]
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(limina_ipc::windows_control_pipe_path(args.service)));
    #[cfg(windows)]
    let mode =
        ControlMode::new(!args.service, args.require_signature).with_service_mode(args.service);
    #[cfg(not(windows))]
    let mode = ControlMode::new(false, false);
    #[cfg(windows)]
    let mut portable_clipboard_worker = if !args.service && !args.no_clipboard {
        match crate::windows_service::PortableClipboardWorker::spawn(&socket) {
            Ok(worker) => Some(worker),
            Err(err) => {
                tracing::warn!(%err, "portable clipboard worker unavailable");
                None
            }
        }
    } else {
        None
    };
    tokio::spawn(serve_control(
        socket,
        mode,
        args.control_group.clone(),
        uid,
        status.clone(),
        layout.clone(),
        pairing.clone(),
        events_tx.clone(),
        ControlDeps {
            clipboard_gate: clipboard_gate_rx.clone(),
            clipboard_events: clipboard_events.clone(),
            direct: clipboard.direct.clone(),
            bulk: bulk.clone(),
            shutdown: shutdown_flag.clone(),
        },
        audit,
    ));
    #[cfg(unix)]
    {
        tokio::spawn(logind_monitor(args.seat.clone(), events_tx.clone()));
        tokio::spawn(sleep_monitor(events_tx.clone()));
    }
    #[cfg(windows)]
    tokio::spawn(windows_session_monitor(events_tx.clone(), uid));

    if args.discovery
        && let Some(shared) = discovery_announcement.clone()
    {
        crate::mdns_discovery::start_responders(shared, shutdown_flag.clone()).await;
    }

    let (input_tx, input_rx) = mpsc::channel::<Vec<InputEvent>>(1024);
    let (helper_tx, helper_rx) = mpsc::channel::<HelperCommand>(1024);
    let (helper_critical_tx, helper_critical_rx) =
        mpsc::channel::<HelperCommand>(crate::helper_bridge::CRITICAL_QUEUE);
    let (helper_warp_tx, helper_warp_rx) = mpsc::channel::<HelperCommand>(4);
    let touchpad_prefs = Arc::new(crate::touchpad_prefs::TouchpadPrefsHandle::new(
        crate::touchpad_prefs::TouchpadPrefs::from_settings(&settings),
    ));
    #[cfg(windows)]
    let mut portable_helper_guard: Option<Arc<Mutex<PortableHelper>>> = None;
    let helper = if args.dry_run_input {
        None
    } else if let Some(path) = args.helper_socket.clone() {
        let input_tx = input_tx.clone();
        #[cfg(windows)]
        let helper_exe = args.helper_exe.clone();
        #[cfg(not(windows))]
        let helper_exe = None;
        #[cfg(windows)]
        let helper_pipe_prefix = args.helper_pipe_prefix.clone();
        #[cfg(not(windows))]
        let helper_pipe_prefix = None;
        #[cfg(windows)]
        let require_signature = args.require_signature;
        #[cfg(not(windows))]
        let require_signature = false;
        let critical_retry = Arc::new(crate::helper_bridge::CriticalRetry::default());
        tokio::spawn(helper_loop(
            HelperLoopConfig {
                path,
                expected_exe: helper_exe,
                pipe_prefix: helper_pipe_prefix,
                require_signature,
                session_source: HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Arc::clone(&critical_retry),
                touchpad_prefs: Arc::clone(&touchpad_prefs),
            },
            HelperLoopChannels {
                input_tx,
                commands: helper_rx,
                critical: helper_critical_rx,
                warps: helper_warp_rx,
                node_events: events_tx.clone(),
            },
        ));
        Some(HelperHandle {
            apply: helper_tx,
            critical: helper_critical_tx,
            warp: helper_warp_tx,
            critical_retry,
        })
    } else {
        #[cfg(windows)]
        {
            let node_exe = std::env::current_exe().map_err(|err| {
                std::io::Error::other(format!("cannot resolve the node executable: {err}"))
            })?;
            let plan = portable_helper_plan(
                args.service,
                args.dry_run_input,
                args.helper_socket.as_deref(),
                std::process::id(),
            );
            if let Some(plan) = plan {
                let portable = Arc::new(Mutex::new(
                    PortableHelper::spawn(plan, &node_exe, args.require_signature).map_err(
                        |err| {
                            std::io::Error::new(
                                err.kind(),
                                format!("cannot start the portable Windows helper: {err}"),
                            )
                        },
                    )?,
                ));
                let (path, helper_exe) = {
                    let helper = portable
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (helper.pipe.clone(), Some(helper.helper_exe.clone()))
                };
                portable_helper_guard = Some(Arc::clone(&portable));
                let input_tx = input_tx.clone();
                let critical_retry = Arc::new(crate::helper_bridge::CriticalRetry::default());
                tokio::spawn(helper_loop(
                    HelperLoopConfig {
                        path,
                        expected_exe: helper_exe,
                        pipe_prefix: None,
                        require_signature: false,
                        session_source: HelperSessionSource::Current,
                        portable_helper: Some(portable),
                        critical_retry: Arc::clone(&critical_retry),
                        touchpad_prefs: Arc::clone(&touchpad_prefs),
                    },
                    HelperLoopChannels {
                        input_tx,
                        commands: helper_rx,
                        critical: helper_critical_rx,
                        warps: helper_warp_rx,
                        node_events: events_tx.clone(),
                    },
                ));
                Some(HelperHandle {
                    apply: helper_tx,
                    critical: helper_critical_tx,
                    warp: helper_warp_tx,
                    critical_retry,
                })
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    };

    let focus_generation_path = paths.config_dir.join("focus.generation");
    let generation = limina_node::focus::load_generation(&focus_generation_path);
    let watchdog = tokio::time::interval(Duration::from_secs(5));
    let focus_announce = tokio::time::interval(Duration::from_millis(200));
    let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
    outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let emergency = match EmergencyConfig::from_settings(&settings) {
        Ok(config) => EmergencyRouter::new(config),
        Err(err) => {
            tracing::warn!(target: "limina_node::runtime", %err, "invalid emergency gesture; using defaults");
            let fallback = LocalSettings::default();
            match EmergencyConfig::from_settings(&fallback) {
                Ok(config) => EmergencyRouter::new(config),
                Err(fallback_err) => {
                    tracing::error!(target: "limina_node::runtime", %fallback_err, "default emergency gesture invalid");
                    return Err(format!("default emergency gesture invalid: {fallback_err}").into());
                }
            }
        }
    };
    let emergency = Some(emergency);
    let mut focus_watchdog = FocusWatchdog::default();
    focus_watchdog.configure(
        settings.watchdog_enabled,
        settings.watchdog_timeout_ms,
        settings.watchdog_threshold,
    );
    let mut runtime = Runtime {
        network: network_state::NetworkRuntimeState {
            peer_store: store,
            layout,
            local,
            name,
            network_state,
            identity,
            pairing: pairing.clone(),
            peer_outputs,
            discovery_announcement,
            away_network: None,
            active_network,
            network_presence: initial_presence,
            connected: HashSet::new(),
            outputs_revision: initial_outputs_revision,
            peer_app_versions: HashMap::new(),
        },
        local,
        shared_status: status.clone(),
        mesh: mesh.clone(),
        helper,
        events_rx,
        mesh_rx,
        input_rx,
        // Keep the input sender alive even with no helper; otherwise the
        // receiver becomes permanently ready with None and can starve the
        // focus timers.
        _input_keepalive: input_tx,
        focus_state: focus::FocusWatchdogCoordinator::new(
            local,
            status,
            generation,
            focus_generation_path,
            focus_watchdog,
        ),
        seq: 0,
        pending: Vec::new(),
        last_input: HashMap::new(),
        watchdog,
        focus_announce,
        outputs_announce,
        edge_state: edge::EdgeCoordinator::new(emergency),
        inbound_held: HashMap::new(),
        // Safe boot state: no capture and no forwarding until the user
        // explicitly presses Resume. This prevents a headless/background
        // daemon from stealing input before the GUI exists.
        session_state: session_state::SessionGateCoordinator::new(SessionGate::default(), uid),
        leases: LeaseBook::with_conflict_mode(settings.conflict_mode),
        last_input_reject: None,
        seat: args.seat.clone(),
        conflict_cooldown_ms: settings.conflict_cooldown_ms,
        conflict_pointer_preempts: settings.conflict_pointer_preempts,
        conflict_mode: settings.conflict_mode,
        clipboard,
        calibration: calibration::CalibrationCoordinator::default(),
        shutdown_requested: false,
        shutdown: Some(shutdown_flag),
        drained,
        settings_path,
        settings,
        shortcut_filter: InboundShortcutFilter::new(shortcut_rules),
        pointer_scaler,
        peer_pointer_scalers: HashMap::new(),
        events_tx: events_tx.clone(),
        pending_lease: None,
        input_telemetry: InputTelemetry {
            #[cfg(windows)]
            service_mode: args.service,
            #[cfg(not(windows))]
            service_mode: false,
            touchpad_prefs,
            ..InputTelemetry::default()
        },
        pending_input_ack: None,
        last_remote_pointer_at: None,
        last_local_pointer_at: None,
        #[cfg(test)]
        released_outbounds: Vec::new(),
        #[cfg(test)]
        presence_events: Vec::new(),
        #[cfg(test)]
        presence_broadcast_mesh: Vec::new(),
        #[cfg(test)]
        topology_sent: Vec::new(),
    };
    runtime.edge_state.suppress.configure(suppress_rule);
    let result = runtime.run_loop(helper_restart).await;
    #[cfg(windows)]
    if let Some(worker) = portable_clipboard_worker.take() {
        let grace = if result.is_ok() {
            Duration::from_secs(3)
        } else {
            Duration::ZERO
        };
        worker.shutdown(grace);
    }
    #[cfg(windows)]
    if let Some(helper) = portable_helper_guard.take() {
        let grace = if result.is_ok() {
            Duration::from_secs(3)
        } else {
            Duration::ZERO
        };
        helper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shutdown(grace);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_stored_action_hotkeys_fail_bootstrap() {
        use clap::Parser as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        let runtime_dir = dir.path().join("runtime");
        fs::create_dir_all(&config_dir).expect("config dir");
        fs::create_dir_all(&runtime_dir).expect("runtime dir");
        let paths = limina_config::Paths::from_dirs(&config_dir, &runtime_dir);
        let mut settings = LocalSettings::default();
        settings
            .action_hotkeys
            .push(limina_proto::ActionHotkeyBinding {
                shortcut: "NotAKey".to_owned(),
                action: limina_proto::HotkeyAction::NextPeer,
            });
        settings
            .save(paths.settings_path())
            .expect("write invalid stored action hotkey");
        let args = crate::cli::Args::try_parse_from([
            "liminad",
            "--config-dir",
            config_dir.to_str().expect("config path"),
            "--runtime-dir",
            runtime_dir.to_str().expect("runtime path"),
        ])
        .expect("parse args");
        let error = match prepare_bootstrap(&args) {
            Ok(_) => panic!("invalid stored action hotkeys must fail bootstrap"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("action hotkey"),
            "bootstrap error must identify action hotkey: {error}"
        );
    }

    #[test]
    fn invalid_emergency_gesture_is_repaired_and_persisted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let mut settings = LocalSettings {
            emergency_shortcut: "a".to_owned(),
            ..LocalSettings::default()
        };
        settings
            .save(&path)
            .expect("write invalid emergency shortcut");
        normalize_emergency_gesture(&mut settings, &path);
        assert_eq!(settings.emergency_shortcut, "LCtrl+LAlt+LShift+F12");
        assert!(EmergencyConfig::from_settings(&settings).is_ok());
        let loaded = LocalSettings::load(&path).expect("load repaired settings");
        assert_eq!(loaded.emergency_shortcut, "LCtrl+LAlt+LShift+F12");
    }

    #[test]
    fn initial_status_uses_stored_shake_setting() {
        use clap::Parser as _;
        let args = crate::cli::Args::try_parse_from(["liminad"]).expect("parse args");
        let settings = LocalSettings {
            shake_to_locate: false,
            ..LocalSettings::default()
        };
        let status = build_initial_status(StatusInit {
            args: &args,
            settings: &settings,
            local: PeerId([0x11; 16]),
            name: "desk",
            listen_port: 0,
            port_fallback_from: None,
            peers: Vec::new(),
            layout: limina_proto::LayoutAnnounce {
                revision: 1,
                outputs: Vec::new(),
                edges: Vec::new(),
            },
            active_network: None,
            networks: Vec::new(),
            topology: None,
            presence: NetworkPresence::Left,
        });
        assert!(!status.shake_to_locate);
    }
}
