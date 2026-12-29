//! Linux desktop idle and display-sleep inhibition driven by daemon status.
//! An active remote session prefers the session-bus ScreenSaver inhibitor and
//! falls back to a mapped Wayland layer-shell surface with the idle-inhibit
//! protocol. Inhibition is released on status edges, disconnects, and shutdown.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::path::PathBuf;
use std::time::Duration;

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler, raw::RawPool};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    registry_handlers,
};
use tokio::sync::{oneshot, watch};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_buffer, wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1;
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1;

use crate::x11::{StatusEvent, spawn_status_subscription};

const SCREEN_SAVER_SERVICE: &str = "org.freedesktop.ScreenSaver";
const SCREEN_SAVER_INTERFACE: &str = "org.freedesktop.ScreenSaver";
const SCREEN_SAVER_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
const INHIBIT_APP_NAME: &str = "Limina";
const INHIBIT_REASON: &str = "Active remote input session";
const DBUS_TIMEOUT: Duration = Duration::from_millis(1500);
const ACTIVATION_RETRY: Duration = Duration::from_secs(5);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);
const WAYLAND_NAMESPACE: &str = "limina-idle-inhibit";

/// One active inhibition, including the ScreenSaver cookie when applicable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Active {
    Dbus { cookie: u32 },
    Wayland,
}

/// Edge-triggered transition requested by the pure state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MachineAction {
    None,
    Activate,
    Release(Active),
}

/// Pure lifecycle state for inhibition edges, fallback bookkeeping, and the
/// ScreenSaver cookie. Everything here is testable without a desktop session.
#[derive(Debug, Default)]
struct InhibitMachine {
    desired: bool,
    active: Option<Active>,
}

impl InhibitMachine {
    fn on_status(&mut self, inhibit: bool) -> MachineAction {
        if inhibit == self.desired {
            return MachineAction::None;
        }
        self.desired = inhibit;
        if inhibit {
            MachineAction::Activate
        } else {
            self.take_active_action()
        }
    }

    fn on_disconnect(&mut self) -> MachineAction {
        self.desired = false;
        self.take_active_action()
    }

    /// Record a successful backend activation. Returns false when the desired
    /// state was cleared while the activation was in flight.
    fn record_active(&mut self, active: Active) -> bool {
        if !self.desired || self.active.is_some() {
            return false;
        }
        self.active = Some(active);
        true
    }

    fn take_active_action(&mut self) -> MachineAction {
        match self.active.take() {
            Some(active) => MachineAction::Release(active),
            None => MachineAction::None,
        }
    }
}

/// Activation order: session-bus ScreenSaver first, then the Wayland
/// idle-inhibit fallback, then give up without claiming success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivationStep {
    TryDbus,
    TryWayland,
    Unavailable,
}

fn next_activation_step(dbus_failed: bool, wayland_failed: bool) -> ActivationStep {
    if !dbus_failed {
        ActivationStep::TryDbus
    } else if !wayland_failed {
        ActivationStep::TryWayland
    } else {
        ActivationStep::Unavailable
    }
}

/// Session-bus ScreenSaver inhibitor owning its dedicated connection.
struct DbusInhibitor {
    connection: zbus::Connection,
    path: &'static str,
    cookie: Option<u32>,
}

impl DbusInhibitor {
    fn cookie(&self) -> Option<u32> {
        self.cookie
    }

    async fn release(mut self) {
        let Some(cookie) = self.cookie else {
            return;
        };
        let called = match zbus::Proxy::new(
            &self.connection,
            SCREEN_SAVER_SERVICE,
            self.path,
            SCREEN_SAVER_INTERFACE,
        )
        .await
        {
            Ok(proxy) => matches!(
                tokio::time::timeout(DBUS_TIMEOUT, proxy.call_method("UnInhibit", &(cookie,)),)
                    .await,
                Ok(Ok(_))
            ),
            Err(_) => false,
        };
        if !called {
            eprintln!("limina-bridge: ScreenSaver.UnInhibit failed");
        }
        self.cookie = None;
    }
}

impl Drop for DbusInhibitor {
    fn drop(&mut self) {
        let Some(cookie) = self.cookie.take() else {
            return;
        };
        let connection = self.connection.clone();
        let path = self.path;
        let _ = std::thread::Builder::new()
            .name("limina-idle-uninhibit".to_owned())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let Ok(proxy) = zbus::Proxy::new(
                        &connection,
                        SCREEN_SAVER_SERVICE,
                        path,
                        SCREEN_SAVER_INTERFACE,
                    )
                    .await
                    else {
                        return;
                    };
                    let _ = tokio::time::timeout(
                        DBUS_TIMEOUT,
                        proxy.call_method("UnInhibit", &(cookie,)),
                    )
                    .await;
                });
            });
    }
}

async fn try_dbus_inhibit() -> Option<DbusInhibitor> {
    let connection = match tokio::time::timeout(DBUS_TIMEOUT, zbus::Connection::session()).await {
        Ok(Ok(connection)) => connection,
        _ => return None,
    };
    for path in SCREEN_SAVER_PATHS {
        let Ok(proxy) = zbus::Proxy::new(
            &connection,
            SCREEN_SAVER_SERVICE,
            path,
            SCREEN_SAVER_INTERFACE,
        )
        .await
        else {
            continue;
        };
        let reply = tokio::time::timeout(
            DBUS_TIMEOUT,
            proxy.call_method("Inhibit", &(INHIBIT_APP_NAME, INHIBIT_REASON)),
        )
        .await;
        let Ok(Ok(message)) = reply else {
            continue;
        };
        let Ok(cookie) = message.body().deserialize::<u32>() else {
            continue;
        };
        return Some(DbusInhibitor {
            connection,
            path,
            cookie: Some(cookie),
        });
    }
    None
}

struct IdleWaylandState {
    registry_state: RegistryState,
    compositor: CompositorState,
    output_state: OutputState,
    shm: Shm,
    layer_shell: LayerShell,
    configured: bool,
}

impl CompositorHandler for IdleWaylandState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for IdleWaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl ShmHandler for IdleWaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl LayerShellHandler for IdleWaylandState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.configured = false;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        _configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        self.configured = true;
    }
}

impl ProvidesRegistryState for IdleWaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState];
}

impl Dispatch<wl_buffer::WlBuffer, (), IdleWaylandState> for IdleWaylandState {
    fn event(
        _state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_compositor!(IdleWaylandState);
delegate_output!(IdleWaylandState);
delegate_shm!(IdleWaylandState);
delegate_layer!(IdleWaylandState);
delegate_registry!(IdleWaylandState);
wayland_client::delegate_noop!(IdleWaylandState: ignore ZwpIdleInhibitManagerV1);
wayland_client::delegate_noop!(IdleWaylandState: ignore ZwpIdleInhibitorV1);

/// Mapped, visible 1x1 layer-shell surface holding a Wayland idle inhibitor.
struct WaylandInhibitor {
    inhibitor: ZwpIdleInhibitorV1,
    _layer: LayerSurface,
    buffer: wl_buffer::WlBuffer,
    _region: Region,
    _pool: RawPool,
    connection: Connection,
    _event_queue: EventQueue<IdleWaylandState>,
    _state: IdleWaylandState,
}

impl WaylandInhibitor {
    fn create() -> Option<Self> {
        let connection = Connection::connect_to_env().ok()?;
        let (globals, mut event_queue) =
            registry_queue_init::<IdleWaylandState>(&connection).ok()?;
        let qh = event_queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).ok()?;
        let shm = Shm::bind(&globals, &qh).ok()?;
        let layer_shell = LayerShell::bind(&globals, &qh).ok()?;
        let manager: ZwpIdleInhibitManagerV1 = globals.bind(&qh, 1..=1, ()).ok()?;

        let mut state = IdleWaylandState {
            registry_state: RegistryState::new(&globals),
            compositor,
            output_state: OutputState::new(&globals, &qh),
            shm,
            layer_shell,
            configured: false,
        };

        let mut pool = RawPool::new(4, &state.shm).ok()?;
        pool.mmap().fill(0);
        let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, (), &qh);
        let region = Region::new(&state.compositor).ok()?;
        let surface = state.compositor.create_surface(&qh);
        let layer = state.layer_shell.create_layer_surface(
            &qh,
            surface,
            Layer::Overlay,
            Some(WAYLAND_NAMESPACE),
            None,
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_size(1, 1);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_input_region(Some(region.wl_region()));
        layer.commit();

        // Wait for the compositor to configure the role, then attach the
        // transparent 1x1 buffer so the surface is mapped and visible.
        event_queue.roundtrip(&mut state).ok()?;
        if !state.configured {
            return None;
        }
        layer.attach(Some(&buffer), 0, 0);
        layer.commit();
        event_queue.roundtrip(&mut state).ok()?;

        let inhibitor = manager.create_inhibitor(layer.wl_surface(), &qh, ());
        connection.flush().ok()?;
        event_queue.roundtrip(&mut state).ok()?;

        Some(Self {
            inhibitor,
            _layer: layer,
            buffer,
            _region: region,
            _pool: pool,
            connection,
            _event_queue: event_queue,
            _state: state,
        })
    }
}

impl Drop for WaylandInhibitor {
    fn drop(&mut self) {
        self.inhibitor.destroy();
        self.buffer.destroy();
        let _ = self.connection.flush();
    }
}

enum ActiveResource {
    Dbus(DbusInhibitor),
    Wayland(Box<WaylandInhibitor>),
}

impl ActiveResource {
    async fn release(self) {
        match self {
            Self::Dbus(inhibitor) => inhibitor.release().await,
            Self::Wayland(inhibitor) => drop(inhibitor),
        }
    }
}

async fn activate(machine: &mut InhibitMachine) -> Option<ActiveResource> {
    let mut dbus_failed = false;
    let mut wayland_failed = false;
    loop {
        match next_activation_step(dbus_failed, wayland_failed) {
            ActivationStep::TryDbus => match try_dbus_inhibit().await {
                Some(inhibitor) => {
                    let Some(cookie) = inhibitor.cookie() else {
                        dbus_failed = true;
                        continue;
                    };
                    if machine.record_active(Active::Dbus { cookie }) {
                        return Some(ActiveResource::Dbus(inhibitor));
                    }
                    inhibitor.release().await;
                    return None;
                }
                None => {
                    dbus_failed = true;
                    eprintln!(
                        "limina-bridge: ScreenSaver idle inhibitor unavailable; trying Wayland idle-inhibit"
                    );
                }
            },
            ActivationStep::TryWayland => match WaylandInhibitor::create() {
                Some(inhibitor) => {
                    if machine.record_active(Active::Wayland) {
                        return Some(ActiveResource::Wayland(Box::new(inhibitor)));
                    }
                    drop(inhibitor);
                    return None;
                }
                None => {
                    wayland_failed = true;
                    eprintln!(
                        "limina-bridge: Wayland idle-inhibit unavailable; display sleep will not be inhibited"
                    );
                }
            },
            ActivationStep::Unavailable => return None,
        }
    }
}

async fn release_active(active: &mut Option<ActiveResource>) {
    if let Some(resource) = active.take() {
        resource.release().await;
    }
}

async fn run_loop(
    mut status_rx: watch::Receiver<Option<StatusEvent>>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let mut machine = InhibitMachine::default();
    let mut active: Option<ActiveResource> = None;
    let mut retry = tokio::time::interval(ACTIVATION_RETRY);
    retry.tick().await;
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                release_active(&mut active).await;
                break;
            }
            _ = retry.tick() => {
                if machine.desired && active.is_none() {
                    active = activate(&mut machine).await;
                }
            }
            _ = status_rx.changed() => {
                let event = status_rx.borrow_and_update().clone();
                let Some(event) = event else {
                    continue;
                };
                let action = match event {
                    StatusEvent::Status(status) => {
                        machine.on_status(status.inhibit_idle_active)
                    }
                    StatusEvent::Disconnected => machine.on_disconnect(),
                };
                match action {
                    MachineAction::None => {}
                    MachineAction::Activate => {
                        if active.is_none() {
                            active = activate(&mut machine).await;
                        }
                    }
                    MachineAction::Release(_released) => {
                        release_active(&mut active).await;
                    }
                }
            }
        }
    }
}

async fn run(socket: PathBuf, shutdown_rx: oneshot::Receiver<()>) {
    let (status_tx, status_rx) = watch::channel(None::<StatusEvent>);
    let _subscription = spawn_status_subscription(socket, move |event| {
        let _ = status_tx.send(Some(event));
    });
    run_loop(status_rx, shutdown_rx).await;
}

/// Handle that keeps the idle inhibitor alive and releases it before the
/// bridge process exits.
pub(crate) struct IdleInhibitGuard {
    shutdown: Option<oneshot::Sender<()>>,
    done: Option<std::sync::mpsc::Receiver<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for IdleInhibitGuard {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let finished = self
            .done
            .take()
            .is_some_and(|done| done.recv_timeout(SHUTDOWN_WAIT).is_ok());
        if finished && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Start the background idle-inhibition worker for a known control socket.
pub(crate) fn start(socket: PathBuf) -> IdleInhibitGuard {
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("limina-idle-inhibit".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => {
                    eprintln!("limina-bridge: idle inhibitor runtime failed");
                    let _ = done_tx.send(());
                    return;
                }
            };
            runtime.block_on(run(socket, shutdown_rx));
            let _ = done_tx.send(());
        });
    match spawned {
        Ok(thread) => IdleInhibitGuard {
            shutdown: Some(shutdown_tx),
            done: Some(done_rx),
            thread: Some(thread),
        },
        Err(_) => {
            eprintln!("limina-bridge: idle inhibitor thread could not start");
            IdleInhibitGuard {
                shutdown: None,
                done: None,
                thread: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_edge_activates_once_and_release_clears_state() {
        let mut machine = InhibitMachine::default();
        assert_eq!(machine.on_status(false), MachineAction::None);
        assert_eq!(machine.on_status(true), MachineAction::Activate);
        assert_eq!(machine.on_status(true), MachineAction::None);
        assert!(machine.record_active(Active::Dbus { cookie: 7 }));
        assert_eq!(
            machine.on_status(false),
            MachineAction::Release(Active::Dbus { cookie: 7 })
        );
        assert_eq!(machine.on_status(false), MachineAction::None);
        assert_eq!(machine.on_disconnect(), MachineAction::None);
    }

    #[test]
    fn disconnect_releases_each_backend_and_cookie_once() {
        let mut dbus = InhibitMachine::default();
        assert_eq!(dbus.on_status(true), MachineAction::Activate);
        assert!(dbus.record_active(Active::Dbus { cookie: 42 }));
        assert_eq!(
            dbus.on_disconnect(),
            MachineAction::Release(Active::Dbus { cookie: 42 })
        );
        assert_eq!(dbus.on_disconnect(), MachineAction::None);

        let mut wayland = InhibitMachine::default();
        assert_eq!(wayland.on_status(true), MachineAction::Activate);
        assert!(wayland.record_active(Active::Wayland));
        assert_eq!(
            wayland.on_disconnect(),
            MachineAction::Release(Active::Wayland)
        );
    }

    #[test]
    fn disconnect_without_active_inhibitor_is_a_noop() {
        let mut machine = InhibitMachine::default();
        assert_eq!(machine.on_disconnect(), MachineAction::None);
        assert_eq!(machine.on_status(true), MachineAction::Activate);
        assert_eq!(machine.on_disconnect(), MachineAction::None);
        // The next true edge after a disconnect must activate again.
        assert_eq!(machine.on_status(true), MachineAction::Activate);
    }

    #[test]
    fn completion_after_inactive_edge_is_rejected() {
        let mut machine = InhibitMachine::default();
        assert_eq!(machine.on_status(true), MachineAction::Activate);
        assert_eq!(machine.on_status(false), MachineAction::None);
        assert!(!machine.record_active(Active::Dbus { cookie: 3 }));
        assert!(!machine.record_active(Active::Wayland));
        assert_eq!(machine.on_disconnect(), MachineAction::None);
    }

    #[test]
    fn duplicate_activation_is_rejected() {
        let mut machine = InhibitMachine::default();
        assert_eq!(machine.on_status(true), MachineAction::Activate);
        assert!(machine.record_active(Active::Wayland));
        assert!(!machine.record_active(Active::Dbus { cookie: 1 }));
    }

    #[test]
    fn activation_falls_back_from_dbus_to_wayland_then_gives_up() {
        assert_eq!(next_activation_step(false, false), ActivationStep::TryDbus);
        assert_eq!(
            next_activation_step(true, false),
            ActivationStep::TryWayland
        );
        assert_eq!(
            next_activation_step(true, true),
            ActivationStep::Unavailable
        );
        assert_eq!(next_activation_step(false, true), ActivationStep::TryDbus);
    }
}
