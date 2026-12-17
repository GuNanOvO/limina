//! Linux `evdev` capture and `uinput` injection implementation.
//! The platform-neutral API and traits live in the crate root. This module is
//! compiled only on Linux and keeps the hot-path device handles, readers, and
//! virtual devices together.

#![allow(clippy::module_name_repetitions)]

use std::collections::BTreeSet;
use std::ffi::CStr;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use evdev::raw_stream::{EventStream as RawEventStream, RawDevice};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, AttributeSetRef, Device, InputEvent as EvdevEvent,
    KeyCode, PropType, RelativeAxisCode, UinputAbsSetup,
};
use limina_proto::InputEvent as WireEvent;
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use tokio::io::unix::AsyncFd;

use super::{
    DeviceClass, DeviceInfo, EV_ABS, EV_KEY, EV_REL, EV_SYN, HeldInput, InputBackend, InputCapture,
    InputInjector, SYN_DROPPED, SYN_REPORT, is_blocked_key, is_button, is_forwardable,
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

/// Standalone Consumer Control keys (media, browser, brightness, etc.) are
/// classified as keyboards so their key events are monitored and can be
/// forwarded to the active remote desktop. Power/sleep keys stay blocked by
/// [`is_blocked_key`] even though they share the Consumer Control page.
const CONSUMER_CONTROL_KEYS: &[u16] = &[
    KeyCode::KEY_MUTE.0,
    KeyCode::KEY_VOLUMEDOWN.0,
    KeyCode::KEY_VOLUMEUP.0,
    KeyCode::KEY_PAUSE.0,
    KeyCode::KEY_STOP.0,
    KeyCode::KEY_MENU.0,
    KeyCode::KEY_BACK.0,
    KeyCode::KEY_FORWARD.0,
    KeyCode::KEY_NEXTSONG.0,
    KeyCode::KEY_PLAYPAUSE.0,
    KeyCode::KEY_PREVIOUSSONG.0,
    KeyCode::KEY_STOPCD.0,
    KeyCode::KEY_RECORD.0,
    KeyCode::KEY_REWIND.0,
    KeyCode::KEY_PHONE.0,
    KeyCode::KEY_HOMEPAGE.0,
    KeyCode::KEY_REFRESH.0,
    KeyCode::KEY_BOOKMARKS.0,
    KeyCode::KEY_SEARCH.0,
    KeyCode::KEY_BRIGHTNESSDOWN.0,
    KeyCode::KEY_BRIGHTNESSUP.0,
    KeyCode::KEY_MEDIA.0,
    KeyCode::KEY_BRIGHTNESS_CYCLE.0,
    KeyCode::KEY_BRIGHTNESS_AUTO.0,
    KeyCode::KEY_MICMUTE.0,
];

fn is_consumer_control_key(code: u16) -> bool {
    CONSUMER_CONTROL_KEYS.contains(&code)
}

fn classify_capabilities(
    keys: Option<&AttributeSetRef<KeyCode>>,
    relative: Option<&AttributeSetRef<RelativeAxisCode>>,
    absolute: Option<&AttributeSetRef<AbsoluteAxisCode>>,
) -> DeviceClass {
    let has_key = |code| keys.is_some_and(|keys| keys.contains(code));
    if has_key(KeyCode::KEY_A) && has_key(KeyCode::KEY_SPACE) {
        return DeviceClass::Keyboard;
    }
    let has_relative = relative.is_some_and(|axes| {
        axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y)
    });
    // A pure absolute multi-touch touchpad (or a button-only touchpad that
    // reports BTN_TOOL_FINGER) has no relative pointer axes to forward. Only
    // grabbing it would make the built-in touchpad a dead black hole until its
    // events are translated to relative movement, which Limina intentionally
    // does not do here; compositor-level touchpad support must handle that.
    let is_touchpad = has_key(KeyCode::BTN_TOOL_FINGER)
        || absolute.is_some_and(|axes| {
            axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X)
                || axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y)
        });
    if is_touchpad && !has_relative {
        return DeviceClass::Other;
    }
    if keys.is_some_and(|keys| keys.iter().any(|code| is_consumer_control_key(code.0))) {
        return DeviceClass::Keyboard;
    }
    if has_key(KeyCode::BTN_LEFT) || has_relative {
        DeviceClass::Pointer
    } else {
        DeviceClass::Other
    }
}

pub fn classify(device: &Device) -> DeviceClass {
    classify_capabilities(
        device.supported_keys(),
        device.supported_relative_axes(),
        device.supported_absolute_axes(),
    )
}

const INPUT_DIR: &str = "/dev/input";

/// True when an inotify event on `/dev/input` can add or update an evdev node.
/// `IN_ATTRIB` fires again after udev applies the uaccess permissions, so a
/// create event that arrives before the node is openable is retried without
/// polling. Queue overflow requires a full rescan because individual events
/// were lost.
fn device_dir_event_relevant(flags: ReadFlags, name: Option<&CStr>) -> bool {
    if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
        return true;
    }
    if !flags.intersects(ReadFlags::CREATE | ReadFlags::ATTRIB | ReadFlags::MOVED_TO) {
        return false;
    }
    match name.and_then(|name| name.to_str().ok()) {
        Some(name) => name.starts_with("event"),
        None => name.is_none(),
    }
}

fn read_inotify_device_events(fd: &OwnedFd) -> io::Result<bool> {
    let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    let mut changed = false;
    loop {
        match reader.next() {
            Ok(event) => {
                if device_dir_event_relevant(event.events(), event.file_name()) {
                    changed = true;
                }
            }
            Err(err) if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK => {
                break;
            }
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(changed)
}

/// Event-driven watcher for `/dev/input` changes. It never polls: a task waits
/// on the inotify fd and only rescans after the kernel reports a node change.
struct DeviceWatcher {
    watch: AsyncFd<OwnedFd>,
}

impl DeviceWatcher {
    #[allow(deprecated)]
    fn open() -> io::Result<Self> {
        let fd =
            inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).map_err(io::Error::from)?;
        inotify::add_watch(
            &fd,
            INPUT_DIR,
            WatchFlags::CREATE | WatchFlags::ATTRIB | WatchFlags::MOVED_TO,
        )
        .map_err(io::Error::from)?;
        let watch = AsyncFd::new(fd)?;
        Ok(Self { watch })
    }

    async fn wait(&self) -> io::Result<()> {
        loop {
            let mut guard = self.watch.readable().await?;
            match guard.try_io(|inner| read_inotify_device_events(inner.get_ref())) {
                Ok(Ok(true)) => return Ok(()),
                Ok(Ok(false)) => continue,
                Ok(Err(err)) => return Err(err),
                Err(_would_block) => continue,
            }
        }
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
    /// The set of watched physical devices changed. The activity channel stays
    /// live across hotplug, so listeners update presence without reinstalling
    /// the monitor or polling `/dev/input`.
    DevicesChanged {
        present: bool,
    },
}

pub struct LocalMonitor {
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
    activity: Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>>,
    /// Keeps the activity channel open across temporary device removal so a
    /// later hotplug can restore activity on the same stream.
    _keepalive: tokio::sync::mpsc::Sender<LocalMonitorEvent>,
}

#[derive(Clone)]
struct MonitorShared {
    sender: tokio::sync::mpsc::Sender<LocalMonitorEvent>,
    active: Arc<AtomicUsize>,
    present: Arc<AtomicBool>,
    pointer_activity: Arc<StdMutex<Option<Instant>>>,
    known: Arc<StdMutex<BTreeSet<PathBuf>>>,
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
}

fn spawn_local_monitor_stream(
    stream: evdev::EventStream,
    path: PathBuf,
    shared: MonitorShared,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = stream;
        while let Ok(event) = stream.next_event().await {
            let wire = to_wire(&event);
            let event = match wire.kind {
                EV_KEY => LocalMonitorEvent::Key(wire),
                // Absolute pointers (tablets, touchpads) count as local
                // pointer activity too; `is_pointer_motion` treats EV_ABS the
                // same way for remote injection.
                EV_REL | EV_ABS => {
                    let now = Instant::now();
                    let mut last = shared
                        .pointer_activity
                        .lock()
                        .expect("pointer activity mutex");
                    if !pointer_activity_due(*last, now) {
                        continue;
                    }
                    *last = Some(now);
                    drop(last);
                    LocalMonitorEvent::Pointer
                }
                _ => continue,
            };
            if shared.sender.send(event).await.is_err() {
                break;
            }
        }
        shared
            .known
            .lock()
            .expect("monitor paths mutex")
            .remove(&path);
        if shared.active.fetch_sub(1, Ordering::AcqRel) == 1
            && shared.present.swap(false, Ordering::AcqRel)
        {
            let _ = shared
                .sender
                .send(LocalMonitorEvent::DevicesChanged { present: false })
                .await;
        }
    })
}

async fn add_local_monitor_stream(
    stream: evdev::EventStream,
    path: PathBuf,
    shared: MonitorShared,
    announce: bool,
) -> tokio::task::JoinHandle<()> {
    shared
        .known
        .lock()
        .expect("monitor paths mutex")
        .insert(path.clone());
    let became_present = shared.active.fetch_add(1, Ordering::AcqRel) == 0;
    if became_present {
        shared.present.store(true, Ordering::Release);
        if announce {
            let _ = shared
                .sender
                .send(LocalMonitorEvent::DevicesChanged { present: true })
                .await;
        }
    }
    spawn_local_monitor_stream(stream, path, shared)
}

async fn monitor_hotplug_loop(watcher: DeviceWatcher, shared: MonitorShared) {
    loop {
        if watcher.wait().await.is_err() {
            break;
        }
        let Ok(Ok(devices)) = tokio::task::spawn_blocking(discover).await else {
            continue;
        };
        for info in devices {
            if shared
                .known
                .lock()
                .expect("monitor paths mutex")
                .contains(&info.path)
            {
                continue;
            }
            let path = info.path.clone();
            let opened = tokio::task::spawn_blocking(move || Device::open(&path)).await;
            let Ok(Ok(device)) = opened else {
                continue;
            };
            let Ok(stream) = device.into_event_stream() else {
                continue;
            };
            if shared
                .known
                .lock()
                .expect("monitor paths mutex")
                .contains(&info.path)
            {
                continue;
            }
            let handle = add_local_monitor_stream(stream, info.path, shared.clone(), true).await;
            shared
                .tasks
                .lock()
                .expect("monitor tasks mutex")
                .push(handle);
        }
    }
}

impl LocalMonitor {
    pub async fn start(infos: &[DeviceInfo]) -> io::Result<Self> {
        let (activity, receiver) = tokio::sync::mpsc::channel::<LocalMonitorEvent>(32);
        let mut streams = Vec::with_capacity(infos.len());
        for info in infos {
            let device = Device::open(&info.path)?;
            streams.push((info.path.clone(), device.into_event_stream()?));
        }
        let sender = activity.clone();
        let shared = MonitorShared {
            sender: sender.clone(),
            active: Arc::new(AtomicUsize::new(0)),
            present: Arc::new(AtomicBool::new(false)),
            pointer_activity: Arc::new(StdMutex::new(None::<Instant>)),
            known: Arc::new(StdMutex::new(BTreeSet::new())),
            tasks: Arc::new(StdMutex::new(Vec::with_capacity(streams.len() + 1))),
        };
        for (path, stream) in streams {
            let handle = add_local_monitor_stream(stream, path, shared.clone(), false).await;
            shared
                .tasks
                .lock()
                .expect("monitor tasks mutex")
                .push(handle);
        }
        if let Ok(watcher) = DeviceWatcher::open() {
            let handle = tokio::spawn(monitor_hotplug_loop(watcher, shared.clone()));
            shared
                .tasks
                .lock()
                .expect("monitor tasks mutex")
                .push(handle);
        }
        Ok(Self {
            tasks: shared.tasks,
            activity: Some(receiver),
            _keepalive: sender,
        })
    }

    pub fn take_activity(&mut self) -> Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>> {
        self.activity.take()
    }

    pub fn stop(&mut self) {
        let handles: Vec<_> = {
            let mut tasks = self.tasks.lock().expect("monitor tasks mutex");
            std::mem::take(&mut *tasks)
        };
        for task in handles {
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
    shared: CaptureShared,
    is_paused: bool,
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
}

#[derive(Clone)]
struct CaptureShared {
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
    controls: Arc<StdMutex<Vec<tokio::sync::mpsc::UnboundedSender<CaptureCommand>>>>,
    paused: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    sender: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<WireEvent>>>>,
    active: Arc<AtomicUsize>,
    known: Arc<StdMutex<BTreeSet<PathBuf>>>,
    pending: Arc<StdMutex<BTreeSet<PathBuf>>>,
    attach_lock: Arc<tokio::sync::Mutex<()>>,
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

fn clear_capture_buffer(
    pending: &mut std::collections::VecDeque<WireEvent>,
    frame_has_key: &mut bool,
) {
    pending.clear();
    *frame_has_key = false;
}

/// Reconcile locally forwarded keys with the kernel key bitmap after a
/// `SYN_DROPPED` overflow. Keys the kernel has already released but whose
/// release event was lost are synthesized as `value = 0` and terminated by a
/// single `SYN_REPORT`. Keys pressed during the gap that were never observed
/// are intentionally not invented: synthesizing a press could type an
/// unintended character, while omitting a release would leave a stuck key.
fn reconcile_key_state(held: &mut BTreeSet<u16>, kernel: &AttributeSet<KeyCode>) -> Vec<WireEvent> {
    let mut events = Vec::new();
    for code in held.iter().copied() {
        if !kernel.contains(KeyCode::new(code)) {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
    }
    held.retain(|code| kernel.contains(KeyCode::new(*code)));
    if !events.is_empty() {
        events.push(WireEvent {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
    }
    events
}

async fn resume_stream(stream: &mut RawEventStream) -> io::Result<()> {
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
    stream: RawEventStream,
    path: PathBuf,
    shared: CaptureShared,
    mut control: tokio::sync::mpsc::UnboundedReceiver<CaptureCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = stream;
        let event_tx = shared.sender.lock().await.clone();
        let Some(event_tx) = event_tx else {
            shared
                .known
                .lock()
                .expect("capture paths mutex")
                .remove(&path);
            shared.active.fetch_sub(1, Ordering::AcqRel);
            return;
        };
        let reserve_tx = event_tx.clone();
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut paused = false;
        let mut held_keys = BTreeSet::new();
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
                                if let Ok(kernel) = stream.device().get_key_state() {
                                    for event in reconcile_key_state(&mut held_keys, &kernel) {
                                        if !enqueue_capture_event(
                                            &mut pending,
                                            &mut frame_has_key,
                                            &event_tx,
                                            event,
                                        ) {
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            Some(CaptureCommand::Pause(ack)) => {
                                clear_capture_buffer(&mut pending, &mut frame_has_key);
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
                            clear_capture_buffer(&mut pending, &mut frame_has_key);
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
                    if wire.kind == EV_SYN && wire.code == SYN_DROPPED {
                        match stream.device().get_key_state() {
                            Ok(kernel) => {
                                let events = reconcile_key_state(&mut held_keys, &kernel);
                                for event in events {
                                    if !enqueue_capture_event(
                                        &mut pending,
                                        &mut frame_has_key,
                                        &event_tx,
                                        event,
                                    ) {
                                        break 'outer;
                                    }
                                }
                            }
                            Err(_) => held_keys.clear(),
                        }
                        continue;
                    }
                    if !is_forwardable(&wire) {
                        continue;
                    }
                    if wire.kind == EV_KEY {
                        if wire.value == 0 {
                            held_keys.remove(&wire.code);
                        } else {
                            held_keys.insert(wire.code);
                        }
                    }
                    if !enqueue_capture_event(&mut pending, &mut frame_has_key, &event_tx, wire) {
                        break 'outer;
                    }
                }
            }
        }
        shared
            .known
            .lock()
            .expect("capture paths mutex")
            .remove(&path);
        shared.active.fetch_sub(1, Ordering::AcqRel);
    })
}

fn take_pending_capture_paths(pending: &StdMutex<BTreeSet<PathBuf>>) -> Vec<PathBuf> {
    let mut pending = pending.lock().expect("capture pending mutex");
    std::mem::take(&mut *pending).into_iter().collect()
}

async fn attach_capture_device(shared: &CaptureShared, path: PathBuf) -> bool {
    let _attach = shared.attach_lock.lock().await;
    if shared.closed.load(Ordering::Acquire) {
        return false;
    }
    if shared
        .known
        .lock()
        .expect("capture paths mutex")
        .contains(&path)
    {
        return false;
    }
    if shared.paused.load(Ordering::Acquire) {
        shared
            .pending
            .lock()
            .expect("capture pending mutex")
            .insert(path);
        return false;
    }
    let open_path = path.clone();
    let opened = tokio::task::spawn_blocking(move || -> io::Result<RawDevice> {
        let mut device = RawDevice::open(&open_path)?;
        device.grab()?;
        drain_pending_events(&mut device)?;
        Ok(device)
    })
    .await;
    let Ok(Ok(device)) = opened else {
        return false;
    };
    if shared.closed.load(Ordering::Acquire) {
        return false;
    }
    let Ok(stream) = device.into_event_stream() else {
        return false;
    };
    let Some((_control_tx, control_rx)) = register_control(&shared.controls, &shared.paused) else {
        let mut stream = stream;
        let _ = stream.device_mut().ungrab();
        shared
            .pending
            .lock()
            .expect("capture pending mutex")
            .insert(path);
        return false;
    };
    shared
        .known
        .lock()
        .expect("capture paths mutex")
        .insert(path.clone());
    shared.active.fetch_add(1, Ordering::AcqRel);
    let handle = spawn_capture_reader(stream, path, shared.clone(), control_rx);
    shared
        .tasks
        .lock()
        .expect("capture tasks mutex")
        .push(handle);
    true
}

async fn capture_hotplug_loop(watcher: DeviceWatcher, shared: CaptureShared) {
    loop {
        if watcher.wait().await.is_err() {
            break;
        }
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        let Ok(Ok(devices)) = tokio::task::spawn_blocking(discover).await else {
            continue;
        };
        for info in devices {
            if shared.closed.load(Ordering::Acquire) {
                break;
            }
            if shared
                .known
                .lock()
                .expect("capture paths mutex")
                .contains(&info.path)
            {
                continue;
            }
            if shared.paused.load(Ordering::Acquire) {
                shared
                    .pending
                    .lock()
                    .expect("capture pending mutex")
                    .insert(info.path);
                continue;
            }
            attach_capture_device(&shared, info.path).await;
        }
    }
}

/// Device handles opened ahead of a handoff but deliberately left ungrabbed.
/// Opening is the expensive part; an edge can grab and start readers without
/// enumerating and reopening every input node.
pub struct PreparedCapture {
    devices: Vec<(PathBuf, RawDevice)>,
}

impl Capture {
    pub fn prepare(infos: &[DeviceInfo]) -> io::Result<PreparedCapture> {
        let mut devices = Vec::with_capacity(infos.len());
        for info in infos {
            devices.push((info.path.clone(), RawDevice::open(&info.path)?));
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

    async fn start_streams(streams: Vec<(PathBuf, RawEventStream)>) -> io::Result<Self> {
        let initial_count = streams.len();
        let (events, receiver) = tokio::sync::mpsc::channel(2048);
        let known_paths: BTreeSet<PathBuf> = streams.iter().map(|(path, _)| path.clone()).collect();
        let shared = CaptureShared {
            tasks: Arc::new(StdMutex::new(Vec::with_capacity(streams.len() + 2))),
            controls: Arc::new(StdMutex::new(Vec::with_capacity(streams.len()))),
            paused: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            sender: Arc::new(tokio::sync::Mutex::new(Some(events))),
            active: Arc::new(AtomicUsize::new(initial_count)),
            known: Arc::new(StdMutex::new(known_paths)),
            pending: Arc::new(StdMutex::new(BTreeSet::new())),
            attach_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        for (path, stream) in streams {
            let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
            shared
                .controls
                .lock()
                .expect("capture controls mutex")
                .push(control_tx);
            let handle = spawn_capture_reader(stream, path, shared.clone(), control_rx);
            shared
                .tasks
                .lock()
                .expect("capture tasks mutex")
                .push(handle);
        }
        let watcher = DeviceWatcher::open().ok();
        if let Some(watcher) = watcher {
            let watcher_shared = shared.clone();
            let handle = tokio::spawn(async move {
                capture_hotplug_loop(watcher, watcher_shared).await;
            });
            shared
                .tasks
                .lock()
                .expect("capture tasks mutex")
                .push(handle);
        } else if initial_count == 0 {
            *shared.sender.lock().await = None;
        }
        Ok(Self {
            shared,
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
        self.shared.paused.store(true, Ordering::Release);
        let controls: Vec<_> = self
            .shared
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
        *self.shared.controls.lock().expect("capture controls mutex") = alive;
        Ok(())
    }

    async fn consume_pending_devices(&self) -> usize {
        let mut attached = 0usize;
        for path in take_pending_capture_paths(&self.shared.pending) {
            if self.shared.closed.load(Ordering::Acquire) {
                break;
            }
            if attach_capture_device(&self.shared, path).await {
                attached += 1;
            }
        }
        attached
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        if !self.is_paused {
            self.consume_pending_devices().await;
            return Ok(());
        }
        let controls: Vec<_> = self
            .shared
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
        *self.shared.controls.lock().expect("capture controls mutex") = alive;
        if succeeded == 0 && attempted > 0 {
            // The previously grabbed devices could not resume. A device that
            // hotplugged while paused can still rescue the capture pool.
            let has_pending = !self
                .shared
                .pending
                .lock()
                .expect("capture pending mutex")
                .is_empty();
            if has_pending {
                self.is_paused = false;
                self.shared.paused.store(false, Ordering::Release);
                if self.consume_pending_devices().await > 0 {
                    return Ok(());
                }
                self.is_paused = true;
                self.shared.paused.store(true, Ordering::Release);
            }
            // No surviving device: keep the pool paused and report the error.
            return Err(first_error.unwrap_or_else(|| io::Error::other("no capture devices")));
        }
        self.is_paused = false;
        self.shared.paused.store(false, Ordering::Release);
        let _ = self.consume_pending_devices().await;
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
        self.is_paused = true;
        self.shared.closed.store(true, Ordering::Release);
        self.shared.paused.store(true, Ordering::Release);
        for control in self
            .shared
            .controls
            .lock()
            .expect("capture controls mutex")
            .iter()
        {
            let _ = control.send(CaptureCommand::Stop);
        }
        let handles: Vec<_> = {
            let mut tasks = self.shared.tasks.lock().expect("capture tasks mutex");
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
fn drain_pending_events(device: &mut RawDevice) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(&*device).map_err(io::Error::from)?;
    rustix::fs::fcntl_setfl(&*device, flags | rustix::fs::OFlags::NONBLOCK)
        .map_err(io::Error::from)?;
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

/// Keys registered on the virtual keyboard: the classic 1..=255 range plus
/// extended Consumer Control and function keys (`KEY_OK`..`KEY_MAX`, 0x160..=0x2ff,
/// including KEY_FN and brightness/media keys). CapsLock and NumLock are
/// forwarded as ordinary EV_KEY transitions and the target compositor owns its
/// lock state; Limina does not mirror source LED/lock state, since cross-desktop
/// lock-state sync is not portable. Pressing a lock key on the source therefore
/// toggles the target like a local key, and both keys are always registered and
/// never blocked or rewritten.
fn keyboard_keys() -> AttributeSet<KeyCode> {
    (1..=255).chain(0x160..=0x2ff).map(KeyCode::new).collect()
}

fn build_keyboard() -> io::Result<VirtualDevice> {
    let keys = keyboard_keys();
    VirtualDevice::builder()?
        .name("Limina virtual keyboard")
        .with_keys(&keys)?
        .build()
}

/// Buttons advertised by the virtual pointer/warp device, including mouse
/// side/forward/back/task buttons (BTN_SIDE..=BTN_TASK).
fn pointer_keys() -> AttributeSet<KeyCode> {
    (0x110..=0x117).map(KeyCode::new).collect()
}

fn build_warp_pointer() -> io::Result<VirtualDevice> {
    let abs_x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, AbsInfo::new(0, 0, 32_767, 0, 0, 0));
    let abs_y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, 0, 32_767, 0, 0, 0));
    let keys = pointer_keys();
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
    let keys = pointer_keys();
    VirtualDevice::builder()?
        .name("Limina virtual pointer")
        .with_keys(&keys)?
        .with_relative_axes(&pointer_relative_axes())?
        .build()
}

#[cfg(test)]
impl Capture {
    fn test_paused_with_pending(path: PathBuf) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut pending = BTreeSet::new();
        pending.insert(path);
        Self {
            shared: CaptureShared {
                tasks: Arc::new(StdMutex::new(Vec::new())),
                controls: Arc::new(StdMutex::new(Vec::new())),
                paused: Arc::new(AtomicBool::new(true)),
                closed: Arc::new(AtomicBool::new(false)),
                sender: Arc::new(tokio::sync::Mutex::new(Some(tx))),
                active: Arc::new(AtomicUsize::new(0)),
                known: Arc::new(StdMutex::new(BTreeSet::new())),
                pending: Arc::new(StdMutex::new(pending)),
                attach_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
            is_paused: true,
            events: Some(rx),
        }
    }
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
        assert!(!is_forwardable(&event(EV_SYN, crate::SYN_DROPPED, 0)));
        assert!(!is_forwardable(&event(EV_SYN, crate::SYN_MT_REPORT, 0)));
        assert!(!is_forwardable(&event(3, 0, 0)));
        assert!(!is_forwardable(&event(4, 4, 0)));
    }

    #[test]
    fn touchpad_without_relative_axes_is_not_a_pointer() {
        let mut keys = AttributeSet::<KeyCode>::new();
        keys.insert(KeyCode::BTN_LEFT);
        keys.insert(KeyCode::BTN_TOOL_FINGER);
        let mut absolute = AttributeSet::<AbsoluteAxisCode>::new();
        absolute.insert(AbsoluteAxisCode::ABS_MT_POSITION_X);
        assert_eq!(
            classify_capabilities(Some(&keys), None, Some(&absolute)),
            DeviceClass::Other
        );

        let mut relative = AttributeSet::<RelativeAxisCode>::new();
        relative.insert(RelativeAxisCode::REL_X);
        relative.insert(RelativeAxisCode::REL_Y);
        assert_eq!(
            classify_capabilities(Some(&keys), Some(&relative), Some(&absolute)),
            DeviceClass::Pointer
        );
        let mut mouse_keys = AttributeSet::<KeyCode>::new();
        mouse_keys.insert(KeyCode::BTN_LEFT);
        assert_eq!(
            classify_capabilities(Some(&mouse_keys), Some(&relative), None),
            DeviceClass::Pointer
        );
    }

    #[test]
    fn consumer_control_subdevice_is_classified_as_keyboard() {
        let mut media = AttributeSet::<KeyCode>::new();
        media.insert(KeyCode::KEY_VOLUMEUP);
        media.insert(KeyCode::KEY_PLAYPAUSE);
        assert_eq!(
            classify_capabilities(Some(&media), None, None),
            DeviceClass::Keyboard
        );
        let mut keyboard = AttributeSet::<KeyCode>::new();
        keyboard.insert(KeyCode::KEY_A);
        keyboard.insert(KeyCode::KEY_SPACE);
        assert_eq!(
            classify_capabilities(Some(&keyboard), None, None),
            DeviceClass::Keyboard
        );
    }

    #[test]
    fn uinput_virtual_pointer_advertises_side_buttons() {
        let keys = pointer_keys();
        for code in [
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
            KeyCode::BTN_EXTRA,
            KeyCode::BTN_FORWARD,
            KeyCode::BTN_BACK,
            KeyCode::BTN_TASK,
        ] {
            assert!(keys.contains(code), "missing virtual pointer key {code:?}");
        }
    }

    #[test]
    fn uinput_keyboard_advertises_extended_keys_and_allows_lock_keys() {
        let keys = keyboard_keys();
        assert!(keys.contains(KeyCode::KEY_FN));
        assert!(keys.contains(KeyCode::KEY_BRIGHTNESS_CYCLE));
        assert!(keys.contains(KeyCode::KEY_CAPSLOCK));
        assert!(keys.contains(KeyCode::KEY_NUMLOCK));
        for code in [KeyCode::KEY_CAPSLOCK.0, KeyCode::KEY_NUMLOCK.0] {
            let press = event(EV_KEY, code, 1);
            assert!(is_forwardable(&press));
            assert!(
                !is_blocked_key(&press, &HeldInput::default()),
                "lock keys follow ordinary toggle forwarding policy"
            );
        }
    }

    #[test]
    fn syn_dropped_reconciles_lost_key_releases_without_forwarding_marker() {
        let key_a = KeyCode::KEY_A.0;
        let key_b = KeyCode::KEY_B.0;
        let mut held: BTreeSet<u16> = [key_a, key_b].into_iter().collect();
        let mut kernel = AttributeSet::<KeyCode>::new();
        kernel.insert(KeyCode::KEY_B);
        let events = reconcile_key_state(&mut held, &kernel);
        assert_eq!(
            events,
            vec![event(EV_KEY, key_a, 0), event(EV_SYN, SYN_REPORT, 0)]
        );
        assert!(!events.iter().any(|ev| !is_forwardable(ev)));
        assert_eq!(held.into_iter().collect::<Vec<_>>(), vec![key_b]);
    }

    #[test]
    fn capture_pause_clears_pending_and_key_frame() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let initial = event(EV_SYN, SYN_REPORT, 0);
        tx.try_send(initial).expect("fill capture channel");
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &tx,
            event(EV_KEY, KeyCode::KEY_A.0, 1)
        ));
        assert!(!pending.is_empty());
        assert!(frame_has_key);
        clear_capture_buffer(&mut pending, &mut frame_has_key);
        assert!(pending.is_empty());
        assert!(!frame_has_key);
    }

    #[tokio::test]
    async fn capture_resume_consumes_pending_hotplug_devices() {
        let missing = PathBuf::from("/nonexistent/limina-resume-test-event");
        let mut capture = Capture::test_paused_with_pending(missing);
        assert!(capture.is_paused());
        assert!(
            !capture
                .shared
                .pending
                .lock()
                .expect("pending mutex")
                .is_empty()
        );
        capture.resume().await.expect("resume");
        assert!(!capture.is_paused());
        assert!(
            capture
                .shared
                .pending
                .lock()
                .expect("pending mutex")
                .is_empty(),
            "resume must consume queued hotplug devices"
        );
    }

    #[test]
    fn device_event_filter_accepts_permissions_and_ignores_unrelated_nodes() {
        let event_name = c"event5";
        assert!(device_dir_event_relevant(
            ReadFlags::CREATE,
            Some(event_name)
        ));
        assert!(device_dir_event_relevant(
            ReadFlags::ATTRIB,
            Some(event_name)
        ));
        let mouse_name = c"mouse0";
        assert!(!device_dir_event_relevant(
            ReadFlags::CREATE,
            Some(mouse_name)
        ));
        assert!(!device_dir_event_relevant(ReadFlags::DELETE, None));
        assert!(device_dir_event_relevant(ReadFlags::QUEUE_OVERFLOW, None));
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
