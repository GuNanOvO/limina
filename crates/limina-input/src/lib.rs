//! Linux evdev capture and uinput injection.
//! This crate is deliberately policy-free: the caller decides when a device
//! may be grabbed and whether an event may be forwarded.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, Device, InputEvent as EvdevEvent, KeyCode, PropType,
    RelativeAxisCode, UinputAbsSetup,
};
use limina_proto::InputEvent as WireEvent;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
/// High-resolution vertical wheel delta (120 units per notch in evdev).
pub const REL_WHEEL_HI_RES: u16 = 11;
/// High-resolution horizontal wheel delta.
pub const REL_HWHEEL_HI_RES: u16 = 12;

const BTN_FIRST: u16 = 0x100;
const BTN_LAST: u16 = 0x11f;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;
const KEY_DELETE: u16 = 111;
const KEY_BACKSPACE: u16 = 14;
const KEY_SYSRQ: u16 = 99;
const KEY_POWER: u16 = 116;
const KEY_SLEEP: u16 = 142;
const KEY_WAKEUP: u16 = 143;
const KEY_SUSPEND: u16 = 205;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    Keyboard,
    Pointer,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub class: DeviceClass,
}

/// Enumerate keyboard and pointer devices currently present.
pub fn discover() -> io::Result<Vec<DeviceInfo>> {
    let mut devices = Vec::new();
    for (path, device) in evdev::enumerate() {
        let class = classify(&device);
        if class == DeviceClass::Other {
            continue;
        }
        let name = device.name().unwrap_or("unknown").to_owned();
        if name.starts_with("Limina ") {
            continue;
        }
        devices.push(DeviceInfo { path, name, class });
    }
    Ok(devices)
}

pub fn classify(device: &Device) -> DeviceClass {
    let keys = device.supported_keys();
    let has_keyboard =
        keys.is_some_and(|keys| keys.contains(KeyCode::KEY_A) && keys.contains(KeyCode::KEY_SPACE));
    if has_keyboard {
        return DeviceClass::Keyboard;
    }
    let has_buttons = keys.is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT));
    let has_relative = device.supported_relative_axes().is_some_and(|axes| {
        axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y)
    });
    if has_buttons || has_relative {
        DeviceClass::Pointer
    } else {
        DeviceClass::Other
    }
}

pub fn is_forwardable(event: &WireEvent) -> bool {
    matches!(event.kind, EV_SYN | EV_KEY | EV_REL)
}

pub fn is_button(code: u16) -> bool {
    (BTN_FIRST..=BTN_LAST).contains(&code)
}

pub fn to_wire(event: &EvdevEvent) -> WireEvent {
    WireEvent {
        kind: event.event_type().0,
        code: event.code(),
        value: event.value(),
    }
}

pub fn from_wire(event: &WireEvent) -> EvdevEvent {
    EvdevEvent::new(event.kind, event.code, event.value)
}

pub struct GrabbedDevice {
    info: DeviceInfo,
    device: Device,
    grabbed: bool,
}

impl GrabbedDevice {
    pub fn open(info: DeviceInfo) -> io::Result<Self> {
        let device = Device::open(&info.path)?;
        Ok(Self {
            info,
            device,
            grabbed: false,
        })
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    pub fn grab(&mut self) -> io::Result<()> {
        if !self.grabbed {
            self.device.grab()?;
            self.grabbed = true;
        }
        Ok(())
    }

    pub fn ungrab(&mut self) {
        if self.grabbed {
            let _ = self.device.ungrab();
            self.grabbed = false;
        }
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    /// Block until a frame is available, returning only forwardable events.
    pub fn fetch(&mut self) -> io::Result<Vec<WireEvent>> {
        let events: Vec<WireEvent> = self
            .device
            .fetch_events()?
            .map(|event| to_wire(&event))
            .filter(is_forwardable)
            .collect();
        Ok(events)
    }
}

impl Drop for GrabbedDevice {
    fn drop(&mut self) {
        self.ungrab();
    }
}

/// Read-only local activity watcher. It never grabs a device, so the
/// compositor keeps receiving local input.
pub struct LocalMonitor {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    activity: Option<tokio::sync::mpsc::Receiver<()>>,
}

impl LocalMonitor {
    pub async fn start(infos: &[DeviceInfo]) -> io::Result<Self> {
        let (activity, receiver) = tokio::sync::mpsc::channel(8);
        let mut streams = Vec::with_capacity(infos.len());
        for info in infos {
            let device = Device::open(&info.path)?;
            streams.push(device.into_event_stream()?);
        }
        let sender = Arc::new(tokio::sync::Mutex::new(Some(activity)));
        let active = Arc::new(AtomicUsize::new(streams.len()));
        let mut tasks = Vec::with_capacity(streams.len());
        for stream in streams {
            let sender = sender.clone();
            let active = active.clone();
            tasks.push(tokio::spawn(async move {
                let mut stream = stream;
                while let Ok(event) = stream.next_event().await {
                    let wire = to_wire(&event);
                    if !matches!(wire.kind, EV_KEY | EV_REL) {
                        continue;
                    }
                    let tx = sender.lock().await.clone();
                    let Some(tx) = tx else { break };
                    if tx.send(()).await.is_err() {
                        break;
                    }
                }
                if active.fetch_sub(1, Ordering::AcqRel) == 1 {
                    *sender.lock().await = None;
                }
            }));
        }
        if tasks.is_empty() {
            *sender.lock().await = None;
        }
        Ok(Self {
            tasks,
            activity: Some(receiver),
        })
    }

    pub fn take_activity(&mut self) -> Option<tokio::sync::mpsc::Receiver<()>> {
        self.activity.take()
    }

    pub fn stop(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for LocalMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Event capture from one or more grabbed devices.
pub struct Capture {
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
    controls: Arc<StdMutex<Vec<tokio::sync::mpsc::UnboundedSender<CaptureCommand>>>>,
    paused: Arc<AtomicBool>,
    is_paused: bool,
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
}

enum CaptureCommand {
    Pause(tokio::sync::oneshot::Sender<()>),
    Resume(tokio::sync::oneshot::Sender<io::Result<()>>),
    Stop,
}

async fn resume_stream(stream: &mut evdev::EventStream) -> io::Result<()> {
    stream.device_mut().grab()?;
    std::future::poll_fn(|cx| {
        loop {
            match stream.poll_event(cx) {
                std::task::Poll::Ready(Ok(_)) => {}
                std::task::Poll::Ready(Err(err)) => return std::task::Poll::Ready(Err(err)),
                std::task::Poll::Pending => return std::task::Poll::Ready(Ok(())),
            }
        }
    })
    .await
}

fn spawn_capture_reader(
    stream: evdev::EventStream,
    path: PathBuf,
    sender: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<WireEvent>>>>,
    active: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    known: Arc<StdMutex<BTreeSet<PathBuf>>>,
    mut control: tokio::sync::mpsc::UnboundedReceiver<CaptureCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = stream;
        let event_tx = sender.lock().await.clone();
        let Some(event_tx) = event_tx else {
            return;
        };
        let mut paused = false;
        'outer: loop {
            if paused {
                match control.recv().await {
                    Some(CaptureCommand::Resume(ack)) => {
                        let result = resume_stream(&mut stream).await;
                        let ok = result.is_ok();
                        let _ = ack.send(result);
                        if !ok {
                            break;
                        }
                        paused = false;
                    }
                    Some(CaptureCommand::Pause(ack)) => {
                        let _ = ack.send(());
                    }
                    Some(CaptureCommand::Stop) | None => break,
                }
                continue;
            }
            tokio::select! {
                biased;
                command = control.recv() => {
                    match command {
                        Some(CaptureCommand::Pause(ack)) => {
                            let _ = stream.device_mut().ungrab();
                            let _ = ack.send(());
                            paused = true;
                        }
                        Some(CaptureCommand::Resume(ack)) => {
                            let _ = ack.send(Ok(()));
                        }
                        Some(CaptureCommand::Stop) | None => break 'outer,
                    }
                }
                event = stream.next_event() => {
                    let Ok(event) = event else { break };
                    let wire = to_wire(&event);
                    if !is_forwardable(&wire) {
                        continue;
                    }
                    if event_tx.try_send(wire).is_err() {
                        // The helper should be draining this channel; drop a
                        // frame rather than blocking the ungrab control path.
                        continue;
                    }
                }
            }
        }
        known.lock().expect("capture paths mutex").remove(&path);
        if active.fetch_sub(1, Ordering::AcqRel) == 1 {
            closed.store(true, Ordering::Release);
            *sender.lock().await = None;
        }
    })
}

/// Device handles opened ahead of a handoff but deliberately left ungrabbed.
/// Opening is the expensive part; an edge can grab and start readers without
/// enumerating and reopening every input node.
pub struct PreparedCapture {
    devices: Vec<(PathBuf, Device)>,
}

impl Capture {
    pub fn prepare(infos: &[DeviceInfo]) -> io::Result<PreparedCapture> {
        let mut devices = Vec::with_capacity(infos.len());
        for info in infos {
            devices.push((info.path.clone(), Device::open(&info.path)?));
        }
        Ok(PreparedCapture { devices })
    }

    pub async fn start_prepared(prepared: PreparedCapture) -> io::Result<Self> {
        let mut streams = Vec::with_capacity(prepared.devices.len());
        for (path, mut device) in prepared.devices {
            device.grab()?;
            drain_pending_events(&mut device)?;
            streams.push((path, device.into_event_stream()?));
        }
        Self::start_streams(streams).await
    }

    pub async fn start(infos: &[DeviceInfo]) -> io::Result<Self> {
        let prepared = Self::prepare(infos)?;
        Self::start_prepared(prepared).await
    }

    async fn start_streams(streams: Vec<(PathBuf, evdev::EventStream)>) -> io::Result<Self> {
        let (events, receiver) = tokio::sync::mpsc::channel(2048);
        let known_paths: BTreeSet<PathBuf> = streams.iter().map(|(path, _)| path.clone()).collect();
        let sender = Arc::new(tokio::sync::Mutex::new(Some(events)));
        let active = Arc::new(AtomicUsize::new(streams.len()));
        let closed = Arc::new(AtomicBool::new(streams.is_empty()));
        let known = Arc::new(StdMutex::new(known_paths));
        let tasks = Arc::new(StdMutex::new(Vec::with_capacity(streams.len() + 1)));
        let controls = Arc::new(StdMutex::new(Vec::with_capacity(streams.len())));
        let paused = Arc::new(AtomicBool::new(false));
        for (path, stream) in streams {
            let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
            controls
                .lock()
                .expect("capture controls mutex")
                .push(control_tx);
            let handle = spawn_capture_reader(
                stream,
                path,
                sender.clone(),
                active.clone(),
                closed.clone(),
                known.clone(),
                control_rx,
            );
            tasks.lock().expect("capture tasks mutex").push(handle);
        }
        if active.load(Ordering::Acquire) > 0 {
            let rescan_tasks = tasks.clone();
            let rescan_controls = controls.clone();
            let rescan_paused = paused.clone();
            let rescan_sender = sender.clone();
            let rescan_active = active.clone();
            let rescan_closed = closed.clone();
            let rescan_known = known.clone();
            let rescan = tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                // The first interval tick is immediate; do not spend it on a
                // full input-device rescan during the grab handoff.
                tick.tick().await;
                loop {
                    tick.tick().await;
                    if rescan_closed.load(Ordering::Acquire) {
                        break;
                    }
                    if rescan_paused.load(Ordering::Acquire) {
                        continue;
                    }
                    let Ok(Ok(devices)) = tokio::task::spawn_blocking(discover).await else {
                        continue;
                    };
                    let paths: BTreeSet<PathBuf> =
                        devices.iter().map(|info| info.path.clone()).collect();
                    rescan_known
                        .lock()
                        .expect("capture paths mutex")
                        .retain(|path| paths.contains(path));
                    for info in devices {
                        if rescan_known
                            .lock()
                            .expect("capture paths mutex")
                            .contains(&info.path)
                        {
                            continue;
                        }
                        let Ok(mut device) = Device::open(&info.path) else {
                            continue;
                        };
                        if rescan_paused.load(Ordering::Acquire) {
                            continue;
                        }
                        if device.grab().is_err() {
                            continue;
                        }
                        let Ok(stream) = device.into_event_stream() else {
                            continue;
                        };
                        rescan_known
                            .lock()
                            .expect("capture paths mutex")
                            .insert(info.path.clone());
                        rescan_active.fetch_add(1, Ordering::AcqRel);
                        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
                        rescan_controls
                            .lock()
                            .expect("capture controls mutex")
                            .push(control_tx);
                        let handle = spawn_capture_reader(
                            stream,
                            info.path,
                            rescan_sender.clone(),
                            rescan_active.clone(),
                            rescan_closed.clone(),
                            rescan_known.clone(),
                            control_rx,
                        );
                        rescan_tasks
                            .lock()
                            .expect("capture tasks mutex")
                            .push(handle);
                    }
                }
            });
            tasks.lock().expect("capture tasks mutex").push(rescan);
        } else {
            *sender.lock().await = None;
        }
        Ok(Self {
            tasks,
            controls,
            paused,
            is_paused: false,
            events: Some(receiver),
        })
    }

    pub fn is_paused(&self) -> bool {
        self.is_paused
    }

    pub async fn pause(&mut self) -> io::Result<()> {
        if self.is_paused {
            return Ok(());
        }
        self.is_paused = true;
        self.paused.store(true, Ordering::Release);
        let controls: Vec<_> = self
            .controls
            .lock()
            .expect("capture controls mutex")
            .clone();
        let mut alive = Vec::with_capacity(controls.len());
        let mut acks = Vec::with_capacity(controls.len());
        for control in controls {
            let (ack, receiver) = tokio::sync::oneshot::channel();
            if control.send(CaptureCommand::Pause(ack)).is_ok() {
                alive.push(control);
                acks.push(receiver);
            }
        }
        for ack in acks {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(250), ack).await;
        }
        *self.controls.lock().expect("capture controls mutex") = alive;
        Ok(())
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        if !self.is_paused {
            return Ok(());
        }
        let controls: Vec<_> = self
            .controls
            .lock()
            .expect("capture controls mutex")
            .clone();
        let mut pending = Vec::with_capacity(controls.len());
        for control in controls {
            let (ack, receiver) = tokio::sync::oneshot::channel();
            if control.send(CaptureCommand::Resume(ack)).is_ok() {
                pending.push((control, receiver));
            }
        }
        let attempted = pending.len();
        let mut alive = Vec::with_capacity(pending.len());
        let mut first_error = None;
        let mut succeeded = 0usize;
        for (control, ack) in pending {
            match tokio::time::timeout(std::time::Duration::from_millis(500), ack).await {
                Ok(Ok(Ok(()))) => {
                    alive.push(control);
                    succeeded += 1;
                }
                Ok(Ok(Err(err))) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                Ok(Err(_)) => {
                    if first_error.is_none() {
                        first_error = Some(io::Error::other("capture reader stopped"));
                    }
                }
                Err(_) => {
                    if first_error.is_none() {
                        first_error = Some(io::Error::other("capture resume timed out"));
                    }
                }
            }
        }
        *self.controls.lock().expect("capture controls mutex") = alive;
        if succeeded == 0 && attempted > 0 {
            // No surviving device: keep the pool paused and report the error.
            return Err(first_error.unwrap_or_else(|| io::Error::other("no capture devices")));
        }
        self.is_paused = false;
        self.paused.store(false, Ordering::Release);
        Ok(())
    }
    pub async fn next_event(&mut self) -> Option<WireEvent> {
        match self.events.as_mut() {
            Some(events) => events.recv().await,
            None => None,
        }
    }

    pub fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        self.events.take()
    }

    pub fn stop(&mut self) {
        for control in self.controls.lock().expect("capture controls mutex").iter() {
            let _ = control.send(CaptureCommand::Stop);
        }
        let handles: Vec<_> = {
            let mut tasks = self.tasks.lock().expect("capture tasks mutex");
            std::mem::take(&mut *tasks)
        };
        for task in handles {
            task.abort();
        }
    }

    /// Abort readers and give their futures one scheduler turn to drop the
    /// device fds. A blocking hotplug rescan must not delay the actual grab.
    pub async fn stop_and_drain(&mut self) {
        self.stop();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
}

/// Tracks keys and buttons currently pressed on the injected side.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HeldInput {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
}

impl HeldInput {
    pub fn observe(&mut self, event: &WireEvent) {
        if event.kind != EV_KEY {
            return;
        }
        let set = if is_button(event.code) {
            &mut self.buttons
        } else {
            &mut self.keys
        };
        if event.value == 0 {
            set.remove(&event.code);
        } else {
            set.insert(event.code);
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.keys.iter().copied()
    }

    pub fn buttons(&self) -> impl Iterator<Item = u16> + '_ {
        self.buttons.iter().copied()
    }

    pub fn contains_key(&self, code: u16) -> bool {
        self.keys.contains(&code)
    }

    pub fn release_events(&self) -> Vec<WireEvent> {
        let mut events = Vec::with_capacity(self.keys.len() + self.buttons.len() + 1);
        for code in self.keys.iter().copied() {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
        for code in self.buttons.iter().copied() {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
        events.push(WireEvent {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
        events
    }
}

/// Dangerous remote keys that can escape the desktop session or power off
/// the machine. VT switches are blocked only in the Ctrl+Alt combination.
pub fn is_blocked_key(event: &WireEvent, held: &HeldInput) -> bool {
    if event.kind != EV_KEY {
        return false;
    }
    if matches!(
        event.code,
        KEY_SYSRQ | KEY_POWER | KEY_SLEEP | KEY_WAKEUP | KEY_SUSPEND
    ) {
        return true;
    }
    let vt_switch = matches!(event.code, 59..=68 | 87 | 88);
    let ctrl = held.contains_key(KEY_LEFTCTRL) || held.contains_key(KEY_RIGHTCTRL);
    let alt = held.contains_key(KEY_LEFTALT) || held.contains_key(KEY_RIGHTALT);
    ctrl && alt && (vt_switch || matches!(event.code, KEY_DELETE | KEY_BACKSPACE))
}

/// Owns the virtual keyboard and pointer used for remote input.
pub struct Injector {
    keyboard: VirtualDevice,
    pointer: VirtualDevice,
    warp: Option<VirtualDevice>,
    held: HeldInput,
    allowed_scratch: Vec<WireEvent>,
    keyboard_scratch: Vec<EvdevEvent>,
    pointer_scratch: Vec<EvdevEvent>,
    warp_scratch: Vec<EvdevEvent>,
}

impl Injector {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            keyboard: build_keyboard()?,
            pointer: build_pointer()?,
            warp: build_warp_pointer().ok(),
            held: HeldInput::default(),
            allowed_scratch: Vec::with_capacity(32),
            keyboard_scratch: Vec::with_capacity(32),
            pointer_scratch: Vec::with_capacity(32),
            warp_scratch: Vec::with_capacity(8),
        })
    }

    pub fn held(&self) -> &HeldInput {
        &self.held
    }

    /// Apply a wire batch. Unsupported event types are dropped rather than
    /// guessed at; the caller must reject them at the protocol boundary.
    pub fn apply(&mut self, events: &[WireEvent]) -> io::Result<()> {
        // Track intent before emitting: if a flush fails mid-batch, release_all
        // must still know which keys/buttons may have reached the kernel. The
        // accepted events are kept so the emission pass cannot make a second,
        // different blocked-key decision from the post-batch held state.
        let mut allowed = std::mem::take(&mut self.allowed_scratch);
        allowed.clear();
        for event in events {
            if is_blocked_key(event, &self.held) {
                continue;
            }
            self.held.observe(event);
            allowed.push(*event);
        }
        let mut keyboard = std::mem::take(&mut self.keyboard_scratch);
        let mut pointer = std::mem::take(&mut self.pointer_scratch);
        let mut warp = std::mem::take(&mut self.warp_scratch);
        for event in &allowed {
            match event.kind {
                EV_KEY if is_button(event.code) => pointer.push(from_wire(event)),
                EV_KEY | EV_REL => keyboard_or_pointer(event, &mut keyboard, &mut pointer),
                EV_ABS => {
                    if self.warp.is_none() {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "absolute warp device unavailable",
                        ));
                    }
                    warp.push(from_wire(event));
                }
                EV_SYN => {
                    flush(&mut self.keyboard, &mut keyboard)?;
                    flush(&mut self.pointer, &mut pointer)?;
                    if let Some(device) = self.warp.as_mut() {
                        flush(device, &mut warp)?;
                    }
                }
                _ => {}
            }
        }
        let result = flush(&mut self.keyboard, &mut keyboard)
            .and_then(|()| flush(&mut self.pointer, &mut pointer))
            .and_then(|()| {
                if let Some(device) = self.warp.as_mut() {
                    flush(device, &mut warp)
                } else {
                    Ok(())
                }
            });
        self.allowed_scratch = allowed;
        self.keyboard_scratch = keyboard;
        self.pointer_scratch = pointer;
        self.warp_scratch = warp;
        result
    }

    /// Release everything this process may have pressed.
    pub fn release_all(&mut self) -> io::Result<()> {
        if self.held.keys().next().is_none() && self.held.buttons().next().is_none() {
            return Ok(());
        }
        let events = self.held.release_events();
        self.apply(&events)
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

fn keyboard_or_pointer(
    event: &WireEvent,
    keyboard: &mut Vec<EvdevEvent>,
    pointer: &mut Vec<EvdevEvent>,
) {
    if event.kind == EV_REL {
        pointer.push(from_wire(event));
    } else {
        keyboard.push(from_wire(event));
    }
}

/// Drop events that accumulated in the kernel queue while the device was
/// opened but not yet grabbed. Forwarding them after a handoff would leak
/// stale pre-crossing movement onto the target.
fn drain_pending_events(device: &mut Device) -> io::Result<()> {
    device.set_nonblocking(true)?;
    loop {
        match device.fetch_events() {
            Ok(events) => for _ in events {},
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn flush(device: &mut VirtualDevice, events: &mut Vec<EvdevEvent>) -> io::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    events.push(EvdevEvent::new(EV_SYN, SYN_REPORT, 0));
    device.emit(events)?;
    events.clear();
    Ok(())
}

fn build_keyboard() -> io::Result<VirtualDevice> {
    let keys: AttributeSet<KeyCode> = (1..=255).map(KeyCode::new).collect();
    VirtualDevice::builder()?
        .name("Limina virtual keyboard")
        .with_keys(&keys)?
        .build()
}

fn build_warp_pointer() -> io::Result<VirtualDevice> {
    let abs_x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, AbsInfo::new(0, 0, 32_767, 0, 0, 0));
    let abs_y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, 0, 32_767, 0, 0, 0));
    let keys: AttributeSet<KeyCode> = (0x110..=0x112).map(KeyCode::new).collect();
    let props: AttributeSet<PropType> = [PropType::DIRECT].into_iter().collect();
    VirtualDevice::builder()?
        .name("Limina virtual warp")
        .with_keys(&keys)?
        .with_properties(&props)?
        .with_absolute_axis(&abs_x)?
        .with_absolute_axis(&abs_y)?
        .build()
}

/// Relative axes advertised by the virtual pointer. The range covers
/// REL_X/Y, both wheel axes, and the high-resolution wheel deltas so a
/// high-resolution mouse keeps its full precision through injection.
fn pointer_relative_axes() -> AttributeSet<RelativeAxisCode> {
    (0..=0x0f).map(RelativeAxisCode).collect()
}

fn build_pointer() -> io::Result<VirtualDevice> {
    let keys: AttributeSet<KeyCode> = (0x110..=0x112).map(KeyCode::new).collect();
    VirtualDevice::builder()?
        .name("Limina virtual pointer")
        .with_keys(&keys)?
        .with_relative_axes(&pointer_relative_axes())?
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: u16, code: u16, value: i32) -> WireEvent {
        WireEvent { kind, code, value }
    }

    #[test]
    fn dangerous_keys_are_blocked_including_right_modifiers() {
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, KEY_LEFTCTRL, 1));
        held.observe(&event(EV_KEY, KEY_RIGHTALT, 1));
        assert!(is_blocked_key(&event(EV_KEY, KEY_DELETE, 1), &held));
        assert!(is_blocked_key(&event(EV_KEY, 59, 1), &held));
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, KEY_RIGHTCTRL, 1));
        held.observe(&event(EV_KEY, KEY_LEFTALT, 1));
        assert!(is_blocked_key(&event(EV_KEY, KEY_BACKSPACE, 1), &held));
    }

    #[test]
    fn wire_conversion_preserves_fields() {
        let original = EvdevEvent::new(EV_KEY, KeyCode::KEY_A.0, 1);
        let wire = to_wire(&original);
        assert_eq!(wire, event(EV_KEY, KeyCode::KEY_A.0, 1));
        assert_eq!(from_wire(&wire), original);
    }

    #[test]
    fn only_sync_key_and_relative_events_are_forwarded() {
        assert!(is_forwardable(&event(EV_SYN, SYN_REPORT, 0)));
        assert!(is_forwardable(&event(EV_KEY, KeyCode::KEY_A.0, 1)));
        assert!(is_forwardable(&event(EV_REL, RelativeAxisCode::REL_X.0, 5)));
        assert!(!is_forwardable(&event(3, 0, 0)));
        assert!(!is_forwardable(&event(4, 4, 0)));
    }

    #[test]
    fn high_resolution_wheel_events_are_forwardable() {
        assert!(is_forwardable(&event(EV_REL, REL_WHEEL_HI_RES, 120)));
        assert!(is_forwardable(&event(EV_REL, REL_HWHEEL_HI_RES, -120)));
    }

    #[test]
    fn pointer_advertises_high_resolution_wheel_axes() {
        let axes = pointer_relative_axes();
        assert!(axes.contains(RelativeAxisCode(REL_WHEEL_HI_RES)));
        assert!(axes.contains(RelativeAxisCode(REL_HWHEEL_HI_RES)));
    }

    #[test]
    fn buttons_are_distinguished_from_keys() {
        assert!(is_button(KeyCode::BTN_LEFT.0));
        assert!(is_button(KeyCode::BTN_SIDE.0));
        assert!(!is_button(KeyCode::KEY_A.0));
        assert!(!is_button(KeyCode::KEY_ESC.0));
    }

    #[test]
    fn held_input_tracks_press_and_release() {
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, KeyCode::KEY_A.0, 1));
        held.observe(&event(EV_KEY, KeyCode::BTN_LEFT.0, 1));
        held.observe(&event(EV_KEY, KeyCode::KEY_B.0, 1));
        held.observe(&event(EV_KEY, KeyCode::KEY_A.0, 0));
        assert_eq!(held.keys().collect::<Vec<_>>(), vec![KeyCode::KEY_B.0]);
        assert_eq!(
            held.buttons().collect::<Vec<_>>(),
            vec![KeyCode::BTN_LEFT.0]
        );

        let releases = held.release_events();
        assert!(releases.iter().any(|event| {
            event.kind == EV_KEY && event.code == KeyCode::KEY_B.0 && event.value == 0
        }));
        assert!(releases.iter().any(|event| {
            event.kind == EV_KEY && event.code == KeyCode::BTN_LEFT.0 && event.value == 0
        }));
        assert_eq!(releases.last(), Some(&event(EV_SYN, SYN_REPORT, 0)));
    }

    #[test]
    fn held_input_ignores_non_key_events_and_repeat_remains_held() {
        let mut held = HeldInput::default();
        held.observe(&event(EV_REL, RelativeAxisCode::REL_X.0, 4));
        held.observe(&event(EV_KEY, KeyCode::KEY_A.0, 2));
        assert_eq!(held.keys().collect::<Vec<_>>(), vec![KeyCode::KEY_A.0]);
        assert!(held.buttons().next().is_none());
    }

    #[test]
    #[ignore = "requires /dev/uinput and input-group access"]
    fn uinput_injection_smoke() {
        let mut injector = Injector::new().expect("open uinput");
        injector
            .apply(&[
                event(EV_KEY, KeyCode::KEY_A.0, 1),
                event(EV_SYN, SYN_REPORT, 0),
                event(EV_KEY, KeyCode::KEY_A.0, 0),
                event(EV_SYN, SYN_REPORT, 0),
            ])
            .expect("inject");
        injector.release_all().expect("release");
    }
}
