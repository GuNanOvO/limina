//! Linux `evdev` capture and `uinput` injection implementation.
//! The platform-neutral API and traits live in the crate root. This module is
//! compiled only on Linux and keeps the hot-path device handles, readers, and
//! virtual devices together.

#![allow(clippy::module_name_repetitions)]

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, Device, InputEvent as EvdevEvent, KeyCode, PropType,
    RelativeAxisCode, UinputAbsSetup,
};
use limina_proto::InputEvent as WireEvent;

use super::{
    DeviceClass, DeviceInfo, EV_ABS, EV_KEY, EV_REL, EV_SYN, HeldInput, InputBackend, InputCapture,
    InputInjector, SYN_REPORT, is_blocked_key, is_button, is_forwardable,
};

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

const LOCAL_POINTER_ACTIVITY_INTERVAL: Duration = Duration::from_millis(40);

fn pointer_activity_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_none_or(|elapsed| elapsed >= LOCAL_POINTER_ACTIVITY_INTERVAL)
    })
}

/// Read-only local activity watcher. It never grabs a device, so the
/// compositor keeps receiving local input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalMonitorEvent {
    Key(WireEvent),
    Pointer,
}

pub struct LocalMonitor {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    activity: Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>>,
}

impl LocalMonitor {
    pub async fn start(infos: &[DeviceInfo]) -> io::Result<Self> {
        let (activity, receiver) = tokio::sync::mpsc::channel::<LocalMonitorEvent>(32);
        let mut streams = Vec::with_capacity(infos.len());
        for info in infos {
            let device = Device::open(&info.path)?;
            streams.push(device.into_event_stream()?);
        }
        let sender = Arc::new(tokio::sync::Mutex::new(Some(activity)));
        let active = Arc::new(AtomicUsize::new(streams.len()));
        let pointer_activity = Arc::new(StdMutex::new(None::<Instant>));
        let mut tasks = Vec::with_capacity(streams.len());
        for stream in streams {
            let sender = sender.clone();
            let active = active.clone();
            let pointer_activity = pointer_activity.clone();
            tasks.push(tokio::spawn(async move {
                let mut stream = stream;
                while let Ok(event) = stream.next_event().await {
                    let wire = to_wire(&event);
                    let event = match wire.kind {
                        EV_KEY => LocalMonitorEvent::Key(wire),
                        // Absolute pointers (tablets, touchpads) count as
                        // local pointer activity too; `is_pointer_motion`
                        // treats EV_ABS the same way for remote injection.
                        EV_REL | EV_ABS => {
                            let now = Instant::now();
                            let mut last = pointer_activity.lock().expect("pointer activity mutex");
                            if !pointer_activity_due(*last, now) {
                                continue;
                            }
                            *last = Some(now);
                            drop(last);
                            LocalMonitorEvent::Pointer
                        }
                        _ => continue,
                    };
                    let tx = sender.lock().await.clone();
                    let Some(tx) = tx else { break };
                    if tx.send(event).await.is_err() {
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

    pub fn take_activity(&mut self) -> Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>> {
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

/// Register a hotplugged device control only while capture is not paused.
/// The check and insertion share the controls mutex so `pause()` cannot
/// snapshot the old list and later overwrite a concurrently added sender.
fn register_control(
    controls: &StdMutex<Vec<tokio::sync::mpsc::UnboundedSender<CaptureCommand>>>,
    paused: &AtomicBool,
) -> Option<(
    tokio::sync::mpsc::UnboundedSender<CaptureCommand>,
    tokio::sync::mpsc::UnboundedReceiver<CaptureCommand>,
)> {
    let mut controls = controls.lock().expect("capture controls mutex");
    if paused.load(Ordering::Acquire) {
        return None;
    }
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
    controls.push(control_tx.clone());
    Some((control_tx, control_rx))
}

const PENDING_CAPTURE_LIMIT: usize = 8192;

fn enqueue_capture_event(
    pending: &mut std::collections::VecDeque<WireEvent>,
    frame_has_key: &mut bool,
    event_tx: &tokio::sync::mpsc::Sender<WireEvent>,
    event: WireEvent,
) -> bool {
    use tokio::sync::mpsc::error::TrySendError;

    let is_rel = event.kind == EV_REL;
    let is_sync = event.kind == EV_SYN;
    let preserve = if is_sync {
        let keep = *frame_has_key;
        *frame_has_key = false;
        keep
    } else if is_rel {
        false
    } else {
        *frame_has_key = true;
        true
    };
    if !preserve {
        if pending.is_empty() {
            match event_tx.try_send(event) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(_)) => return false,
            }
        }
        return true;
    }
    if pending.is_empty() {
        match event_tx.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Full(event)) => {
                if pending.len() >= PENDING_CAPTURE_LIMIT {
                    return false;
                }
                pending.push_back(event);
                return true;
            }
            Err(TrySendError::Closed(_)) => return false,
        }
    }
    if pending.len() >= PENDING_CAPTURE_LIMIT {
        return false;
    }
    pending.push_back(event);
    true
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
        let reserve_tx = event_tx.clone();
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut paused = false;
        'outer: loop {
            while let Some(event) = pending.pop_front() {
                use tokio::sync::mpsc::error::TrySendError;
                match event_tx.try_send(event) {
                    Ok(()) => {}
                    Err(TrySendError::Full(event)) => {
                        pending.push_front(event);
                        break;
                    }
                    Err(TrySendError::Closed(_)) => break 'outer,
                }
            }
            if paused {
                tokio::select! {
                    biased;
                    command = control.recv() => {
                        match command {
                            Some(CaptureCommand::Resume(ack)) => {
                                let result = resume_stream(&mut stream).await;
                                let ok = result.is_ok();
                                let _ = ack.send(result);
                                if !ok {
                                    break 'outer;
                                }
                                paused = false;
                            }
                            Some(CaptureCommand::Pause(ack)) => {
                                let _ = ack.send(());
                            }
                            Some(CaptureCommand::Stop) | None => break 'outer,
                        }
                    }
                    permit = reserve_tx.reserve(), if !pending.is_empty() => {
                        let Ok(permit) = permit else { break 'outer; };
                        if let Some(event) = pending.pop_front() {
                            permit.send(event);
                        }
                    }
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
                permit = reserve_tx.reserve(), if !pending.is_empty() => {
                    let Ok(permit) = permit else { break 'outer; };
                    if let Some(event) = pending.pop_front() {
                        permit.send(event);
                    }
                }
                event = stream.next_event() => {
                    let Ok(event) = event else { break 'outer };
                    let wire = to_wire(&event);
                    if !is_forwardable(&wire) {
                        continue;
                    }
                    if !enqueue_capture_event(&mut pending, &mut frame_has_key, &event_tx, wire) {
                        break 'outer;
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
                        let Ok(mut stream) = device.into_event_stream() else {
                            continue;
                        };
                        let Some((_control_tx, control_rx)) =
                            register_control(&rescan_controls, &rescan_paused)
                        else {
                            let _ = stream.device_mut().ungrab();
                            continue;
                        };
                        rescan_known
                            .lock()
                            .expect("capture paths mutex")
                            .insert(info.path.clone());
                        rescan_active.fetch_add(1, Ordering::AcqRel);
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
        self.paused.store(true, Ordering::Release);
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

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestDevice {
    Keyboard,
    Pointer,
    Warp,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy)]
struct TestFault {
    applied: usize,
    kind: io::ErrorKind,
    persistent: bool,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct TestSink {
    emissions: Vec<(TestDevice, EvdevEvent)>,
    faults: std::collections::VecDeque<TestFault>,
}

#[cfg(any(test, feature = "test-support"))]
impl TestSink {
    fn emit(&mut self, device: TestDevice, events: &[EvdevEvent]) -> io::Result<()> {
        if let Some(fault) = self.faults.front().copied() {
            if !fault.persistent {
                self.faults.pop_front();
            }
            let applied = fault.applied.min(events.len());
            for event in &events[..applied] {
                self.emissions.push((device, *event));
            }
            return Err(io::Error::new(fault.kind, "injected injection fault"));
        }
        for event in events {
            self.emissions.push((device, *event));
        }
        Ok(())
    }
}

enum Sink {
    Uinput {
        keyboard: VirtualDevice,
        pointer: VirtualDevice,
        warp: Option<VirtualDevice>,
    },
    #[cfg(any(test, feature = "test-support"))]
    Test(TestSink),
}

impl Sink {
    fn has_warp(&self) -> bool {
        match self {
            Self::Uinput { warp, .. } => warp.is_some(),
            #[cfg(any(test, feature = "test-support"))]
            Self::Test(_) => true,
        }
    }

    fn flush_keyboard(&mut self, events: &mut Vec<EvdevEvent>) -> io::Result<()> {
        match self {
            Self::Uinput { keyboard, .. } => flush(keyboard, events),
            #[cfg(any(test, feature = "test-support"))]
            Self::Test(sink) => flush_test(sink, TestDevice::Keyboard, events),
        }
    }

    fn flush_pointer(&mut self, events: &mut Vec<EvdevEvent>) -> io::Result<()> {
        match self {
            Self::Uinput { pointer, .. } => flush(pointer, events),
            #[cfg(any(test, feature = "test-support"))]
            Self::Test(sink) => flush_test(sink, TestDevice::Pointer, events),
        }
    }

    fn flush_warp(&mut self, events: &mut Vec<EvdevEvent>) -> io::Result<()> {
        match self {
            Self::Uinput { warp, .. } => match warp {
                Some(device) => flush(device, events),
                None => Ok(()),
            },
            #[cfg(any(test, feature = "test-support"))]
            Self::Test(sink) => flush_test(sink, TestDevice::Warp, events),
        }
    }
}

/// Owns the virtual keyboard and pointer used for remote input.
pub struct Injector {
    sink: Sink,
    held: HeldInput,
    allowed_scratch: Vec<WireEvent>,
    keyboard_scratch: Vec<EvdevEvent>,
    pointer_scratch: Vec<EvdevEvent>,
    warp_scratch: Vec<EvdevEvent>,
}

impl Injector {
    pub fn new() -> io::Result<Self> {
        let keyboard = build_keyboard()?;
        let pointer = build_pointer()?;
        let warp = build_warp_pointer().ok();
        Ok(Self {
            sink: Sink::Uinput {
                keyboard,
                pointer,
                warp,
            },
            held: HeldInput::default(),
            allowed_scratch: Vec::with_capacity(32),
            keyboard_scratch: Vec::with_capacity(32),
            pointer_scratch: Vec::with_capacity(32),
            warp_scratch: Vec::with_capacity(8),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_default() -> Self {
        Self {
            sink: Sink::Test(TestSink::default()),
            held: HeldInput::default(),
            allowed_scratch: Vec::with_capacity(32),
            keyboard_scratch: Vec::with_capacity(32),
            pointer_scratch: Vec::with_capacity(32),
            warp_scratch: Vec::with_capacity(8),
        }
    }

    #[cfg(test)]
    fn test_queue_fault(&mut self, applied: usize, kind: io::ErrorKind, persistent: bool) {
        if let Sink::Test(sink) = &mut self.sink {
            sink.faults.push_back(TestFault {
                applied,
                kind,
                persistent,
            });
        }
    }

    #[cfg(test)]
    fn test_clear_faults(&mut self) {
        if let Sink::Test(sink) = &mut self.sink {
            sink.faults.clear();
        }
    }

    #[cfg(test)]
    fn test_emissions(&self) -> &[(TestDevice, EvdevEvent)] {
        match &self.sink {
            Sink::Test(sink) => &sink.emissions,
            Sink::Uinput { .. } => &[],
        }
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
                    if !self.sink.has_warp() {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "absolute warp device unavailable",
                        ));
                    }
                    warp.push(from_wire(event));
                }
                EV_SYN => {
                    self.sink.flush_keyboard(&mut keyboard)?;
                    self.sink.flush_pointer(&mut pointer)?;
                    if self.sink.has_warp() {
                        self.sink.flush_warp(&mut warp)?;
                    }
                }
                _ => {}
            }
        }
        let result = self
            .sink
            .flush_keyboard(&mut keyboard)
            .and_then(|()| self.sink.flush_pointer(&mut pointer))
            .and_then(|()| {
                if self.sink.has_warp() {
                    self.sink.flush_warp(&mut warp)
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
        let mut held = std::mem::take(&mut self.held);
        let result = held.release_all_with(|event| self.apply(std::slice::from_ref(event)));
        self.held = held;
        result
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

fn flush_with<F>(events: &mut Vec<EvdevEvent>, mut emit: F) -> io::Result<()>
where
    F: FnMut(&mut Vec<EvdevEvent>) -> io::Result<()>,
{
    if events.is_empty() {
        return Ok(());
    }
    events.push(EvdevEvent::new(EV_SYN, SYN_REPORT, 0));
    emit(events)?;
    events.clear();
    Ok(())
}

fn flush(device: &mut VirtualDevice, events: &mut Vec<EvdevEvent>) -> io::Result<()> {
    flush_with(events, |events| device.emit(events))
}

#[cfg(any(test, feature = "test-support"))]
fn flush_test(
    sink: &mut TestSink,
    device: TestDevice,
    events: &mut Vec<EvdevEvent>,
) -> io::Result<()> {
    flush_with(events, |events| sink.emit(device, events))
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

impl InputCapture for Capture {
    async fn next_event(&mut self) -> Option<WireEvent> {
        Capture::next_event(self).await
    }

    fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        Capture::take_events(self)
    }

    fn is_paused(&self) -> bool {
        Capture::is_paused(self)
    }

    async fn pause(&mut self) -> io::Result<()> {
        Capture::pause(self).await
    }

    async fn resume(&mut self) -> io::Result<()> {
        Capture::resume(self).await
    }

    fn stop(&mut self) {
        Capture::stop(self);
    }

    async fn stop_and_drain(&mut self) {
        Capture::stop_and_drain(self).await;
    }
}

impl InputInjector for Injector {
    fn apply(&mut self, events: &[WireEvent]) -> io::Result<()> {
        Injector::apply(self, events)
    }

    fn release_all(&mut self) -> io::Result<()> {
        Injector::release_all(self)
    }

    fn held(&self) -> &HeldInput {
        Injector::held(self)
    }
}

/// Linux backend factory used by cross-platform selection code.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LinuxBackend;

impl InputBackend for LinuxBackend {
    type Capture = Capture;
    type Injector = Injector;
    type Prepared = PreparedCapture;

    fn discover(&self) -> io::Result<Vec<DeviceInfo>> {
        discover()
    }

    fn prepare(&self, devices: &[DeviceInfo]) -> io::Result<Self::Prepared> {
        Capture::prepare(devices)
    }

    async fn start_prepared(&self, prepared: Self::Prepared) -> io::Result<Self::Capture> {
        Capture::start_prepared(prepared).await
    }

    fn injector(&self) -> io::Result<Self::Injector> {
        Injector::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        KEY_BACKSPACE, KEY_DELETE, KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL,
        REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES,
    };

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
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, 125, 1));
        assert!(
            !is_blocked_key(&event(EV_KEY, 38, 1), &held),
            "Super+L must be forwardable so the target desktop can lock"
        );
    }

    #[test]
    fn blocked_key_release_is_never_blocked() {
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, KEY_LEFTCTRL, 1));
        held.observe(&event(EV_KEY, KEY_LEFTALT, 1));
        assert!(is_blocked_key(&event(EV_KEY, KEY_DELETE, 1), &held));
        assert!(!is_blocked_key(&event(EV_KEY, KEY_DELETE, 0), &held));
        assert!(!is_blocked_key(&event(EV_KEY, 38, 0), &held));
    }

    #[test]
    fn release_events_puts_modifiers_last() {
        let mut held = HeldInput::default();
        held.observe(&event(EV_KEY, KEY_LEFTCTRL, 1));
        held.observe(&event(EV_KEY, KEY_LEFTALT, 1));
        held.observe(&event(EV_KEY, KeyCode::KEY_A.0, 1));
        held.observe(&event(EV_KEY, KeyCode::BTN_LEFT.0, 1));
        let releases = held.release_events();
        let position = |code| {
            releases
                .iter()
                .position(|event| event.kind == EV_KEY && event.code == code)
                .expect("release present")
        };
        let key = position(KeyCode::KEY_A.0);
        let button = position(KeyCode::BTN_LEFT.0);
        let ctrl = position(KEY_LEFTCTRL);
        let alt = position(KEY_LEFTALT);
        assert!(key < ctrl && key < alt);
        assert!(button < ctrl && button < alt);
        assert_eq!(releases.last(), Some(&event(EV_SYN, SYN_REPORT, 0)));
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
    fn pointer_activity_is_coalesced_to_at_most_25hz() {
        let start = Instant::now();
        let mut last = None;
        let mut emitted = 0;
        for offset_ms in 0..1000u64 {
            let now = start + Duration::from_millis(offset_ms);
            if pointer_activity_due(last, now) {
                emitted += 1;
                last = Some(now);
            }
        }
        assert!(
            emitted <= 25,
            "emitted {emitted} pointer activities in one second"
        );
        assert!(!pointer_activity_due(
            Some(start),
            start + Duration::from_millis(39)
        ));
        assert!(pointer_activity_due(
            Some(start),
            start + LOCAL_POINTER_ACTIVITY_INTERVAL
        ));
        assert!(pointer_activity_due(
            Some(start + Duration::from_millis(1)),
            start
        ));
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
    fn pause_gate_rejects_hotplug_control_registration() {
        let controls = Arc::new(StdMutex::new(Vec::new()));
        let paused = Arc::new(AtomicBool::new(false));
        let (first, _first_rx) =
            register_control(&controls, &paused).expect("register initial control");
        assert_eq!(controls.lock().expect("controls mutex").len(), 1);
        paused.store(true, Ordering::Release);
        let controls_for_thread = Arc::clone(&controls);
        let paused_for_thread = Arc::clone(&paused);
        let registered = std::thread::spawn(move || {
            register_control(&controls_for_thread, &paused_for_thread).is_some()
        })
        .join()
        .expect("registration thread");
        assert!(
            !registered,
            "a hotplug device must not register during pause"
        );
        assert_eq!(controls.lock().expect("controls mutex").len(), 1);
        drop(first);
    }

    #[test]
    fn capture_backlog_preserves_key_frames_and_drops_motion_when_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let initial = event(EV_SYN, 0, 0);
        tx.try_send(initial).expect("fill capture channel");
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let down = event(EV_KEY, 30, 1);
        let sync = event(EV_SYN, 0, 0);
        let up = event(EV_KEY, 30, 0);

        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            down
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            event(EV_REL, 0, 3)
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            sync
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            up
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            sync
        ));
        assert_eq!(
            pending.iter().copied().collect::<Vec<_>>(),
            vec![down, sync, up, sync],
            "key down/up and their frame syncs must remain FIFO"
        );
        assert_eq!(rx.try_recv().expect("initial event"), initial);
        while let Some(event) = pending.pop_front() {
            tx.try_send(event).expect("drain backlog");
            assert_eq!(rx.try_recv().expect("drained event"), event);
        }
        assert!(!frame_has_key);
    }

    fn pointer_rels(injector: &Injector, start: usize) -> Vec<(u16, i32)> {
        injector.test_emissions()[start..]
            .iter()
            .filter(|(device, event)| {
                *device == TestDevice::Pointer && event.event_type().0 == EV_REL
            })
            .map(|(_, event)| (event.code(), event.value()))
            .collect()
    }

    #[test]
    fn injector_preserves_continuous_touchpad_high_res_wheel() {
        let mut injector = Injector::test_default();
        let start = injector.test_emissions().len();
        for _ in 0..4 {
            injector
                .apply(&[
                    event(EV_REL, REL_WHEEL_HI_RES, 30),
                    event(EV_SYN, SYN_REPORT, 0),
                ])
                .expect("wheel frame");
        }
        let rels = pointer_rels(&injector, start);
        assert_eq!(
            rels.iter()
                .filter(|(code, _)| *code == REL_WHEEL_HI_RES)
                .count(),
            4
        );
        assert_eq!(
            rels.iter()
                .filter(|(code, _)| *code == REL_WHEEL_HI_RES)
                .map(|(_, value)| value)
                .sum::<i32>(),
            120
        );
        assert!(
            rels.iter().all(|(code, _)| *code == REL_WHEEL_HI_RES),
            "high-resolution input must not synthesize legacy notches"
        );
    }

    #[test]
    fn windows_notch_wheel_reaches_linux_injector_once() {
        use crate::windows_convert::{REL_WHEEL, wheel_events_accumulated};

        let remainder = std::sync::atomic::AtomicI32::new(0);
        let converted = wheel_events_accumulated(120, false, &remainder)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let mut injector = Injector::test_default();
        let start = injector.test_emissions().len();
        let mut frame = converted.clone();
        frame.push(event(EV_SYN, SYN_REPORT, 0));
        injector.apply(&frame).expect("notch frame");

        let rels = pointer_rels(&injector, start);
        assert_eq!(
            rels.iter()
                .filter(|(code, value)| *code == REL_WHEEL_HI_RES && *value == 120)
                .count(),
            1
        );
        assert_eq!(
            rels.iter()
                .filter(|(code, value)| *code == REL_WHEEL && *value == 1)
                .count(),
            1
        );
        assert_eq!(rels.len(), 2, "one notch must not be duplicated");
        assert_eq!(remainder.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn reverse_high_res_wheel_preserves_sign_without_phantom_notches() {
        let mut injector = Injector::test_default();
        let start = injector.test_emissions().len();
        for _ in 0..4 {
            injector
                .apply(&[
                    event(EV_REL, REL_WHEEL_HI_RES, -30),
                    event(EV_SYN, SYN_REPORT, 0),
                ])
                .expect("reverse wheel frame");
        }
        let rels = pointer_rels(&injector, start);
        assert_eq!(rels.len(), 4);
        assert!(
            rels.iter()
                .all(|(code, value)| { *code == REL_WHEEL_HI_RES && *value == -30 })
        );
        assert_eq!(rels.iter().map(|(_, value)| value).sum::<i32>(), -120);
    }

    #[test]
    fn horizontal_wheel_keeps_its_axis_and_sign_through_injector() {
        use crate::windows_convert::{REL_HWHEEL, wheel_events_accumulated};

        let remainder = std::sync::atomic::AtomicI32::new(0);
        let mut injector = Injector::test_default();
        let start = injector.test_emissions().len();
        for _ in 0..2 {
            let mut frame = wheel_events_accumulated(-60, true, &remainder)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            frame.push(event(EV_SYN, SYN_REPORT, 0));
            injector.apply(&frame).expect("horizontal wheel frame");
        }
        let rels = pointer_rels(&injector, start);
        assert_eq!(
            rels.iter()
                .filter(|(code, value)| *code == REL_HWHEEL_HI_RES && *value == -60)
                .count(),
            2
        );
        assert_eq!(
            rels.iter()
                .filter(|(code, value)| *code == REL_HWHEEL && *value == -1)
                .count(),
            1
        );
        assert!(
            rels.iter()
                .all(|(code, _)| *code == REL_HWHEEL_HI_RES || *code == REL_HWHEEL),
            "horizontal wheel must not leak onto the vertical axis"
        );
    }

    #[test]
    fn injector_release_quadrants_clear_after_partial_denied_and_closed_faults() {
        let cases = [
            (
                "single key",
                vec![
                    event(EV_KEY, KeyCode::KEY_A.0, 1),
                    event(EV_SYN, SYN_REPORT, 0),
                ],
                vec![KeyCode::KEY_A.0],
            ),
            (
                "single button",
                vec![
                    event(EV_KEY, KeyCode::BTN_LEFT.0, 1),
                    event(EV_SYN, SYN_REPORT, 0),
                ],
                vec![KeyCode::BTN_LEFT.0],
            ),
            (
                "key+button",
                vec![
                    event(EV_KEY, KeyCode::KEY_A.0, 1),
                    event(EV_KEY, KeyCode::BTN_LEFT.0, 1),
                    event(EV_SYN, SYN_REPORT, 0),
                ],
                vec![KeyCode::KEY_A.0, KeyCode::BTN_LEFT.0],
            ),
            (
                "drag across disconnect",
                vec![
                    event(EV_KEY, KeyCode::KEY_A.0, 1),
                    event(EV_KEY, KeyCode::BTN_LEFT.0, 1),
                    event(EV_REL, RelativeAxisCode::REL_X.0, 12),
                    event(EV_REL, RelativeAxisCode::REL_Y.0, -4),
                    event(EV_SYN, SYN_REPORT, 0),
                ],
                vec![KeyCode::KEY_A.0, KeyCode::BTN_LEFT.0],
            ),
        ];
        let faults = [
            ("UIPI denied", 0usize, io::ErrorKind::PermissionDenied),
            ("partial emit", 1, io::ErrorKind::Other),
            ("closed channel", 0, io::ErrorKind::BrokenPipe),
        ];

        for (label, presses, codes) in cases {
            for (fault_label, applied, kind) in faults {
                let context = format!("{label} / {fault_label}");
                let mut injector = Injector::test_default();
                injector.apply(&presses).expect("press events");
                let release_start = injector.test_emissions().len();
                injector.test_queue_fault(applied, kind, true);
                let error = injector.release_all().expect_err("faulted release");
                assert_eq!(error.kind(), kind, "{context}: fault kind");

                let held_keys: Vec<u16> = injector.held().keys().collect();
                let held_buttons: Vec<u16> = injector.held().buttons().collect();
                for code in &codes {
                    let retained = if is_button(*code) {
                        held_buttons.contains(code)
                    } else {
                        held_keys.contains(code)
                    };
                    assert!(
                        retained,
                        "{context}: failed release must stay tracked for code {code}"
                    );
                }

                injector.test_clear_faults();
                injector.release_all().expect("retry release");
                assert!(
                    injector.held().keys().next().is_none(),
                    "{context}: stuck key"
                );
                assert!(
                    injector.held().buttons().next().is_none(),
                    "{context}: stuck button"
                );

                let emissions = &injector.test_emissions()[release_start..];
                let released: Vec<u16> = emissions
                    .iter()
                    .filter(|(_, event)| event.event_type().0 == EV_KEY && event.value() == 0)
                    .map(|(_, event)| event.code())
                    .collect();
                for code in &codes {
                    assert!(
                        released.contains(code),
                        "{context}: missing release-to-zero for code {code}"
                    );
                }
                for (device, event) in emissions {
                    if event.event_type().0 == EV_KEY {
                        assert_eq!(event.value(), 0, "{context}: stuck press emitted");
                        let expected = if is_button(event.code()) {
                            TestDevice::Pointer
                        } else {
                            TestDevice::Keyboard
                        };
                        assert_eq!(
                            *device, expected,
                            "{context}: release sent to wrong virtual device"
                        );
                    }
                }
            }
        }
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
