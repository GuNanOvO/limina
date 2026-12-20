//! Linux `evdev` capture and `uinput` injection implementation.
//! The platform-neutral API and traits live in the crate root. This module is
//! compiled only on Linux and keeps the hot-path device handles, readers, and
//! virtual devices together.

#![allow(clippy::module_name_repetitions)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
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
    pointer_button_bit, relative_pointer_delta,
};

/// Enumerate monitorable input devices currently present.
///
/// Touchpads and pure absolute pointers are included so [`LocalMonitor`] can
/// watch them for activity; [`Capture::prepare`] and [`Capture::start`] skip
/// non-capturable classes. Absolute-only devices are never grabbed because
/// capture forwards relative axes only.
pub fn discover() -> io::Result<Vec<DeviceInfo>> {
    let mut devices = Vec::new();
    for (path, device) in evdev::enumerate() {
        let class = classify(&device);
        if !class.is_monitorable() {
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
        || has_key(KeyCode::BTN_TOUCH)
        || absolute.is_some_and(|axes| {
            axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X)
                || axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y)
                || axes.contains(AbsoluteAxisCode::ABS_X)
                || axes.contains(AbsoluteAxisCode::ABS_Y)
        });
    if is_touchpad && !has_relative {
        return DeviceClass::Touchpad;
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

/// True when an inotify event on `/dev/input` can add, update, or remove an
/// evdev node. `IN_ATTRIB` fires again after udev applies the uaccess
/// permissions, so a create event that arrives before the node is openable is
/// retried without polling. Queue overflow requires a full rescan because
/// individual events were lost.
fn device_dir_event_relevant(flags: ReadFlags, name: Option<&CStr>) -> bool {
    if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
        return true;
    }
    if !flags.intersects(
        ReadFlags::CREATE
            | ReadFlags::ATTRIB
            | ReadFlags::MOVED_TO
            | ReadFlags::DELETE
            | ReadFlags::MOVED_FROM,
    ) {
        return false;
    }
    name.and_then(|name| name.to_str().ok())
        .is_some_and(|name| name.starts_with("event"))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DeviceWatchBatch {
    rescan: bool,
    overflow: bool,
    removed: BTreeSet<PathBuf>,
}

impl DeviceWatchBatch {
    fn has_events(&self) -> bool {
        self.rescan || self.overflow || !self.removed.is_empty()
    }
}

fn read_inotify_device_events(
    fd: &OwnedFd,
    dir: &Path,
    batch: &mut DeviceWatchBatch,
) -> io::Result<()> {
    let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    loop {
        match reader.next() {
            Ok(event) => {
                let flags = event.events();
                let name = event.file_name();
                if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                    batch.rescan = true;
                    batch.overflow = true;
                    continue;
                }
                if !device_dir_event_relevant(flags, name) {
                    continue;
                }
                if flags.intersects(ReadFlags::CREATE | ReadFlags::ATTRIB | ReadFlags::MOVED_TO) {
                    batch.rescan = true;
                }
                if flags.intersects(ReadFlags::DELETE | ReadFlags::MOVED_FROM) {
                    batch.rescan = true;
                    if let Some(name) = name.and_then(|name| name.to_str().ok()) {
                        batch.removed.insert(dir.join(name));
                    }
                }
            }
            Err(err) if err == rustix::io::Errno::AGAIN || err == rustix::io::Errno::WOULDBLOCK => {
                break;
            }
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(())
}

/// Event-driven watcher for `/dev/input` changes. It never polls: a task waits
/// on the inotify fd and only rescans after the kernel reports a node change.
struct DeviceWatcher {
    watch: AsyncFd<OwnedFd>,
    dir: PathBuf,
}

impl DeviceWatcher {
    #[allow(deprecated)]
    fn open() -> io::Result<Self> {
        Self::open_dir(Path::new(INPUT_DIR))
    }

    #[allow(deprecated)]
    fn open_dir(dir: &Path) -> io::Result<Self> {
        let fd =
            inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).map_err(io::Error::from)?;
        inotify::add_watch(
            &fd,
            dir,
            WatchFlags::CREATE
                | WatchFlags::ATTRIB
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM,
        )
        .map_err(io::Error::from)?;
        let watch = AsyncFd::new(fd)?;
        Ok(Self {
            watch,
            dir: dir.to_path_buf(),
        })
    }

    async fn wait(&self) -> io::Result<DeviceWatchBatch> {
        loop {
            let mut guard = self.watch.readable().await?;
            let mut batch = DeviceWatchBatch::default();
            let outcome = guard.try_io(|inner| {
                read_inotify_device_events(inner.get_ref(), &self.dir, &mut batch)?;
                // Readiness must be cleared whenever the fd was drained, even
                // when every event was irrelevant. Returning WouldBlock makes
                // tokio clear the readiness flag; returning Ok would leave it
                // set and make the next `readable().await` complete forever.
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            });
            match outcome {
                Ok(Err(err)) => return Err(err),
                Ok(Ok(())) => unreachable!("readiness closure only returns WouldBlock"),
                Err(_would_block) => {
                    if batch.has_events() {
                        return Ok(batch);
                    }
                }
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
    /// Unthrottled relative displacement from one physical event. Emitted
    /// only while push tracking is armed so an idle monitor costs nothing.
    PointerMotion {
        dx: i32,
        dy: i32,
    },
    /// Left/right/middle button state changed. Sent on every transition so
    /// the daemon can suppress edge crossings for window drags and resizes.
    PointerButtons {
        buttons: u8,
    },
    /// Whether a relative pointer device is currently watched. Absolute-only
    /// touchpads cannot report post-edge displacement, so the daemon must not
    /// require a push they cannot deliver.
    PushSource {
        available: bool,
    },
    /// The set of watched physical devices changed. The activity channel stays
    /// live across hotplug, so listeners update presence without reinstalling
    /// the monitor or polling `/dev/input`.
    DevicesChanged {
        present: bool,
    },
}

pub struct LocalMonitor {
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
    buttons: Arc<AtomicU8>,
    push_available: Arc<AtomicBool>,
    push_track: Arc<AtomicBool>,
    activity: Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>>,
}

#[derive(Debug, Default)]
struct MonitorPresence {
    active: usize,
    present: bool,
}

#[derive(Clone)]
struct MonitorShared {
    /// The sender lives behind a single optional slot so a watcher failure can
    /// close the activity channel even while stream tasks still exist.
    sender: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<LocalMonitorEvent>>>>,
    presence: Arc<tokio::sync::Mutex<MonitorPresence>>,
    pointer_activity: Arc<StdMutex<Option<Instant>>>,
    /// Left/right/middle buttons held across every watched pointer device.
    buttons: Arc<AtomicU8>,
    /// Number of watched devices that report relative axes.
    relative_streams: Arc<AtomicUsize>,
    push_available: Arc<AtomicBool>,
    push_track: Arc<AtomicBool>,
    last_relative_motion: Arc<StdMutex<Option<Instant>>>,
    last_absolute_motion: Arc<StdMutex<Option<Instant>>>,
    known: Arc<StdMutex<BTreeMap<PathBuf, u64>>>,
    next_token: Arc<AtomicU64>,
    rescan: Arc<tokio::sync::Notify>,
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
}

async fn send_monitor_event(shared: &MonitorShared, event: LocalMonitorEvent) -> bool {
    let sender = shared.sender.lock().await;
    let Some(sender) = sender.as_ref() else {
        return false;
    };
    sender.send(event).await.is_ok()
}

async fn monitor_sender_open(shared: &MonitorShared) -> bool {
    shared.sender.lock().await.is_some()
}

async fn fail_monitor(shared: &MonitorShared) {
    let mut sender = shared.sender.lock().await;
    sender.take();
}

async fn monitor_stream_added(
    shared: &MonitorShared,
    path: PathBuf,
    relative: bool,
    announce: bool,
) -> u64 {
    let token = shared
        .next_token
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    shared
        .known
        .lock()
        .expect("monitor paths mutex")
        .insert(path, token);
    if relative {
        shared.relative_streams.fetch_add(1, Ordering::AcqRel);
        let previous = shared.push_available.swap(true, Ordering::AcqRel);
        if announce && !previous {
            let _ =
                send_monitor_event(shared, LocalMonitorEvent::PushSource { available: true }).await;
        }
    }
    let mut presence = shared.presence.lock().await;
    presence.active += 1;
    if !presence.present {
        presence.present = true;
        if announce {
            let _ = send_monitor_event(shared, LocalMonitorEvent::DevicesChanged { present: true })
                .await;
        }
    }
    drop(presence);
    token
}

async fn monitor_stream_finished(
    shared: &MonitorShared,
    path: &PathBuf,
    token: u64,
    relative: bool,
) {
    {
        let mut known = shared
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.get(path) == Some(&token) {
            known.remove(path);
        }
    }
    if relative {
        let previous = shared.relative_streams.fetch_sub(1, Ordering::AcqRel);
        if previous <= 1 && shared.push_available.swap(false, Ordering::AcqRel) {
            let _ = send_monitor_event(shared, LocalMonitorEvent::PushSource { available: false })
                .await;
        }
    }
    let mut presence = shared.presence.lock().await;
    presence.active = presence.active.saturating_sub(1);
    if presence.active == 0 && presence.present {
        presence.present = false;
        let _ =
            send_monitor_event(shared, LocalMonitorEvent::DevicesChanged { present: false }).await;
    }
    drop(presence);
    shared.rescan.notify_one();
}

fn reports_relative_motion(device: &Device) -> bool {
    device.supported_relative_axes().is_some_and(|axes| {
        axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y)
    })
}

fn refresh_push_availability(shared: &MonitorShared) -> Option<bool> {
    let relative = shared.relative_streams.load(Ordering::Acquire) > 0;
    let last_relative = *shared
        .last_relative_motion
        .lock()
        .expect("relative motion mutex");
    let last_absolute = *shared
        .last_absolute_motion
        .lock()
        .expect("absolute motion mutex");
    let available = relative
        && last_relative.is_none_or(|last| last_absolute.is_none_or(|absolute| last >= absolute));
    (shared.push_available.swap(available, Ordering::AcqRel) != available).then_some(available)
}

fn pointer_mask_from_state(keys: &AttributeSetRef<KeyCode>) -> u8 {
    let mut mask = 0;
    for (bit, code) in [
        (1u8, KeyCode::BTN_LEFT),
        (2u8, KeyCode::BTN_RIGHT),
        (4u8, KeyCode::BTN_MIDDLE),
    ] {
        if keys.contains(code) {
            mask |= bit;
        }
    }
    mask
}

fn spawn_local_monitor_stream(
    stream: evdev::EventStream,
    path: PathBuf,
    relative: bool,
    shared: MonitorShared,
    token: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = stream;
        let mut owned = stream
            .device()
            .get_key_state()
            .map(|keys| pointer_mask_from_state(&keys))
            .unwrap_or(0);
        if owned != 0 {
            shared.buttons.fetch_or(owned, Ordering::AcqRel);
            let _ = send_monitor_event(
                &shared,
                LocalMonitorEvent::PointerButtons {
                    buttons: shared.buttons.load(Ordering::Acquire),
                },
            )
            .await;
        }
        let mut dropped = false;
        while let Ok(event) = stream.next_event().await {
            let wire = to_wire(&event);
            if wire.kind == EV_SYN {
                if wire.code == SYN_DROPPED {
                    dropped = true;
                } else if wire.code == SYN_REPORT && dropped {
                    dropped = false;
                    let fresh = stream
                        .device()
                        .get_key_state()
                        .map(|keys| pointer_mask_from_state(&keys))
                        .unwrap_or(owned);
                    shared.buttons.fetch_and(!owned, Ordering::AcqRel);
                    shared.buttons.fetch_or(fresh, Ordering::AcqRel);
                    owned = fresh;
                    if !send_monitor_event(
                        &shared,
                        LocalMonitorEvent::PointerButtons {
                            buttons: shared.buttons.load(Ordering::Acquire),
                        },
                    )
                    .await
                    {
                        break;
                    }
                }
                continue;
            }
            match wire.kind {
                EV_KEY => {
                    if let Some(bit) = pointer_button_bit(wire.code) {
                        if wire.value == 0 {
                            owned &= !bit;
                            shared.buttons.fetch_and(!bit, Ordering::AcqRel);
                        } else {
                            owned |= bit;
                            shared.buttons.fetch_or(bit, Ordering::AcqRel);
                        }
                        let buttons = shared.buttons.load(Ordering::Acquire);
                        if !send_monitor_event(
                            &shared,
                            LocalMonitorEvent::PointerButtons { buttons },
                        )
                        .await
                        {
                            break;
                        }
                    } else if !send_monitor_event(&shared, LocalMonitorEvent::Key(wire)).await {
                        break;
                    }
                    continue;
                }
                EV_REL => {
                    if relative {
                        *shared
                            .last_relative_motion
                            .lock()
                            .expect("relative motion mutex") = Some(Instant::now());
                    }
                    if shared.push_track.load(Ordering::Acquire)
                        && let Some((dx, dy)) = relative_pointer_delta(wire.code, wire.value)
                        && (dx != 0 || dy != 0)
                        && !send_monitor_event(&shared, LocalMonitorEvent::PointerMotion { dx, dy })
                            .await
                    {
                        break;
                    }
                }
                // Absolute pointers (tablets, touchpads) count as local
                // pointer activity too; `is_pointer_motion` treats EV_ABS the
                // same way for remote injection.
                EV_ABS => {
                    *shared
                        .last_absolute_motion
                        .lock()
                        .expect("absolute motion mutex") = Some(Instant::now());
                }
                _ => continue,
            }
            if let Some(available) = refresh_push_availability(&shared)
                && !send_monitor_event(&shared, LocalMonitorEvent::PushSource { available }).await
            {
                break;
            }
            let due = {
                let now = Instant::now();
                let mut last = shared
                    .pointer_activity
                    .lock()
                    .expect("pointer activity mutex");
                if pointer_activity_due(*last, now) {
                    *last = Some(now);
                    true
                } else {
                    false
                }
            };
            if due && !send_monitor_event(&shared, LocalMonitorEvent::Pointer).await {
                break;
            }
        }
        if owned != 0 {
            shared.buttons.fetch_and(!owned, Ordering::AcqRel);
            let _ = send_monitor_event(
                &shared,
                LocalMonitorEvent::PointerButtons {
                    buttons: shared.buttons.load(Ordering::Acquire),
                },
            )
            .await;
        }
        monitor_stream_finished(&shared, &path, token, relative).await;
    })
}

async fn add_local_monitor_stream(
    stream: evdev::EventStream,
    path: PathBuf,
    relative: bool,
    shared: MonitorShared,
    announce: bool,
) -> tokio::task::JoinHandle<()> {
    let token = monitor_stream_added(&shared, path.clone(), relative, announce).await;
    spawn_local_monitor_stream(stream, path, relative, shared, token)
}

async fn monitor_rescan(shared: &MonitorShared, removed: &BTreeSet<PathBuf>, reconcile: bool) {
    if !monitor_sender_open(shared).await {
        return;
    }
    if !removed.is_empty() {
        let mut known = shared
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for path in removed {
            known.remove(path);
        }
    }
    let Ok(Ok(devices)) = tokio::task::spawn_blocking(discover).await else {
        return;
    };
    let discovered: BTreeSet<PathBuf> = devices.iter().map(|info| info.path.clone()).collect();
    if reconcile {
        let mut known = shared
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.retain(|path, _| discovered.contains(path));
    }
    for info in devices {
        if !info.class.is_monitorable() || !monitor_sender_open(shared).await {
            continue;
        }
        let path = info.path.clone();
        if shared
            .known
            .lock()
            .expect("monitor paths mutex")
            .contains_key(&path)
        {
            continue;
        }
        let open_path = path.clone();
        let opened = tokio::task::spawn_blocking(move || Device::open(&open_path)).await;
        let Ok(Ok(device)) = opened else {
            continue;
        };
        if device
            .name()
            .is_some_and(|name| name.starts_with("Limina "))
        {
            continue;
        }
        let relative = reports_relative_motion(&device);
        let Ok(stream) = device.into_event_stream() else {
            continue;
        };
        if shared
            .known
            .lock()
            .expect("monitor paths mutex")
            .contains_key(&info.path)
        {
            continue;
        }
        let handle =
            add_local_monitor_stream(stream, info.path, relative, shared.clone(), true).await;
        shared
            .tasks
            .lock()
            .expect("monitor tasks mutex")
            .push(handle);
    }
}

async fn monitor_hotplug_loop(watcher: DeviceWatcher, shared: MonitorShared) {
    loop {
        tokio::select! {
            biased;
            _ = shared.rescan.notified() => {
                monitor_rescan(&shared, &BTreeSet::new(), false).await;
            }
            batch = watcher.wait() => {
                match batch {
                    Ok(batch) => {
                        monitor_rescan(&shared, &batch.removed, batch.overflow).await;
                    }
                    Err(_) => {
                        fail_monitor(&shared).await;
                        return;
                    }
                }
            }
        }
    }
}

impl LocalMonitor {
    pub async fn start(infos: &[DeviceInfo]) -> io::Result<Self> {
        let (activity, receiver) = tokio::sync::mpsc::channel::<LocalMonitorEvent>(32);
        // Install the watch before opening streams so any device that appears
        // during startup is caught by the post-watch scan instead of falling
        // into the discover-to-watch gap.
        let watcher = DeviceWatcher::open()?;
        let shared = MonitorShared {
            sender: Arc::new(tokio::sync::Mutex::new(Some(activity))),
            presence: Arc::new(tokio::sync::Mutex::new(MonitorPresence::default())),
            pointer_activity: Arc::new(StdMutex::new(None::<Instant>)),
            buttons: Arc::new(AtomicU8::new(0)),
            relative_streams: Arc::new(AtomicUsize::new(0)),
            push_available: Arc::new(AtomicBool::new(false)),
            push_track: Arc::new(AtomicBool::new(false)),
            last_relative_motion: Arc::new(StdMutex::new(None)),
            last_absolute_motion: Arc::new(StdMutex::new(None)),
            known: Arc::new(StdMutex::new(BTreeMap::new())),
            next_token: Arc::new(AtomicU64::new(0)),
            rescan: Arc::new(tokio::sync::Notify::new()),
            tasks: Arc::new(StdMutex::new(Vec::with_capacity(infos.len() + 1))),
        };
        for info in infos {
            let device = Device::open(&info.path)?;
            let relative = reports_relative_motion(&device);
            let stream = device.into_event_stream()?;
            let handle = add_local_monitor_stream(
                stream,
                info.path.clone(),
                relative,
                shared.clone(),
                false,
            )
            .await;
            shared
                .tasks
                .lock()
                .expect("monitor tasks mutex")
                .push(handle);
        }
        // Close the gap between the caller's discover snapshot and the watch
        // installation with one scan while the watcher is already armed.
        monitor_rescan(&shared, &BTreeSet::new(), false).await;
        let handle = tokio::spawn(monitor_hotplug_loop(watcher, shared.clone()));
        shared
            .tasks
            .lock()
            .expect("monitor tasks mutex")
            .push(handle);
        Ok(Self {
            tasks: shared.tasks.clone(),
            buttons: shared.buttons,
            push_available: shared.push_available,
            push_track: shared.push_track,
            activity: Some(receiver),
        })
    }

    pub fn take_activity(&mut self) -> Option<tokio::sync::mpsc::Receiver<LocalMonitorEvent>> {
        self.activity.take()
    }

    /// Arm or disarm unthrottled relative-displacement reporting. Button
    /// transitions are always delivered; displacement is only sampled while
    /// a push-through barrier is waiting for it.
    pub fn set_push_tracking(&self, enabled: bool) {
        self.push_track.store(enabled, Ordering::Release);
    }

    /// Whether a watched physical device reports relative axes.
    pub fn push_available(&self) -> bool {
        self.push_available.load(Ordering::Acquire)
    }

    /// Left/right/middle buttons currently held on watched pointer devices.
    pub fn buttons(&self) -> u8 {
        self.buttons.load(Ordering::Acquire)
    }

    pub fn stop(&mut self) {
        let handles: Vec<_> = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

#[cfg(any(test, feature = "test-support"))]
impl LocalMonitor {
    /// Lightweight placeholder for helper unit tests that only need a live
    /// monitor marker without touching `/dev/input`.
    pub fn test_noop() -> Self {
        Self {
            tasks: Arc::new(StdMutex::new(Vec::new())),
            buttons: Arc::new(AtomicU8::new(0)),
            push_available: Arc::new(AtomicBool::new(false)),
            push_track: Arc::new(AtomicBool::new(false)),
            activity: None,
        }
    }
}

/// Event capture from one or more grabbed devices.
pub struct Capture {
    shared: CaptureShared,
    is_paused: bool,
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
}

#[derive(Clone)]
struct CaptureControl {
    token: u64,
    sender: tokio::sync::mpsc::UnboundedSender<CaptureCommand>,
}

#[derive(Clone)]
struct CaptureShared {
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
    controls: Arc<StdMutex<BTreeMap<PathBuf, CaptureControl>>>,
    paused: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    sender: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<WireEvent>>>>,
    active: Arc<AtomicUsize>,
    known: Arc<StdMutex<BTreeMap<PathBuf, u64>>>,
    pending: Arc<StdMutex<BTreeSet<PathBuf>>>,
    attach_lock: Arc<tokio::sync::Mutex<()>>,
    next_token: Arc<AtomicU64>,
    rescan: Arc<tokio::sync::Notify>,
}

enum CaptureCommand {
    Pause(tokio::sync::oneshot::Sender<()>),
    Resume(tokio::sync::oneshot::Sender<io::Result<()>>),
    Detach,
    Stop,
}

/// Register a hotplugged device control only while capture is not paused.
/// The check and insertion share the controls mutex so `pause()` cannot
/// snapshot the old list and later overwrite a concurrently added sender.
fn register_control(
    controls: &StdMutex<BTreeMap<PathBuf, CaptureControl>>,
    paused: &AtomicBool,
    path: PathBuf,
    token: u64,
) -> Option<tokio::sync::mpsc::UnboundedReceiver<CaptureCommand>> {
    let mut controls = controls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if paused.load(Ordering::Acquire) || controls.contains_key(&path) {
        return None;
    }
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
    controls.insert(
        path,
        CaptureControl {
            token,
            sender: control_tx,
        },
    );
    Some(control_rx)
}

const PENDING_CAPTURE_LIMIT: usize = 8192;
const RELEASE_SEND_TIMEOUT: Duration = Duration::from_millis(100);

fn note_delivered_key(delivered: &mut BTreeSet<u16>, event: &WireEvent) {
    if event.kind != EV_KEY {
        return;
    }
    if event.value == 0 {
        delivered.remove(&event.code);
    } else {
        delivered.insert(event.code);
    }
}

fn enqueue_capture_event(
    pending: &mut std::collections::VecDeque<WireEvent>,
    frame_has_key: &mut bool,
    delivered: &mut BTreeSet<u16>,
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
                Ok(()) => note_delivered_key(delivered, &event),
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(_)) => return false,
            }
        }
        return true;
    }
    if pending.is_empty() {
        match event_tx.try_send(event) {
            Ok(()) => {
                note_delivered_key(delivered, &event);
                return true;
            }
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

const RELATIVE_COALESCE_WINDOW: Duration = Duration::from_millis(3);

#[derive(Debug, Default)]
struct RelativeCoalescer {
    dx: i32,
    dy: i32,
    deadline: Option<tokio::time::Instant>,
}

impl RelativeCoalescer {
    fn push(&mut self, dx: i32, dy: i32, now: tokio::time::Instant) {
        self.dx = self.dx.saturating_add(dx);
        self.dy = self.dy.saturating_add(dy);
        self.deadline.get_or_insert(now + RELATIVE_COALESCE_WINDOW);
    }

    fn take(&mut self) -> Option<(i32, i32)> {
        if self.dx == 0 && self.dy == 0 {
            self.deadline = None;
            return None;
        }
        let motion = (self.dx, self.dy);
        self.dx = 0;
        self.dy = 0;
        self.deadline = None;
        Some(motion)
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.deadline
    }
}

fn is_relative_motion(event: &WireEvent) -> bool {
    event.kind == EV_REL
        && matches!(event.code, code if code == RelativeAxisCode::REL_X.0 || code == RelativeAxisCode::REL_Y.0)
}

fn flush_relative_motion(
    coalescer: &mut RelativeCoalescer,
    pending: &mut std::collections::VecDeque<WireEvent>,
    frame_has_key: &mut bool,
    delivered: &mut BTreeSet<u16>,
    event_tx: &tokio::sync::mpsc::Sender<WireEvent>,
) -> bool {
    let Some((dx, dy)) = coalescer.take() else {
        return true;
    };
    if dx != 0
        && !enqueue_capture_event(
            pending,
            frame_has_key,
            delivered,
            event_tx,
            WireEvent {
                kind: EV_REL,
                code: RelativeAxisCode::REL_X.0,
                value: dx,
            },
        )
    {
        return false;
    }
    if dy != 0
        && !enqueue_capture_event(
            pending,
            frame_has_key,
            delivered,
            event_tx,
            WireEvent {
                kind: EV_REL,
                code: RelativeAxisCode::REL_Y.0,
                value: dy,
            },
        )
    {
        return false;
    }
    enqueue_capture_event(
        pending,
        frame_has_key,
        delivered,
        event_tx,
        WireEvent {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        },
    )
}

fn clear_capture_buffer(
    pending: &mut std::collections::VecDeque<WireEvent>,
    frame_has_key: &mut bool,
) {
    pending.clear();
    *frame_has_key = false;
}

fn release_key_events(codes: impl IntoIterator<Item = u16>) -> Vec<WireEvent> {
    let codes: BTreeSet<u16> = codes.into_iter().collect();
    if codes.is_empty() {
        return Vec::new();
    }
    let mut events = Vec::with_capacity(codes.len() + 1);
    for code in codes {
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

/// Reconcile locally forwarded keys with the kernel key bitmap after a
/// `SYN_DROPPED` overflow or pause resume. Keys the kernel has already
/// released but whose release event was lost are synthesized as `value = 0`
/// and terminated by a single `SYN_REPORT`. Keys pressed during the gap that
/// were never observed are intentionally not invented: synthesizing a press
/// could type an unintended character, while omitting a release would leave a
/// stuck key.
///
/// `observed` tracks the device state read from evdev; `delivered` tracks keys
/// whose press actually entered the outbound channel and whose release has
/// not yet been sent. Reconciliation clears `observed` missing keys
/// immediately, while `delivered` entries stay until their release is really
/// sent (`note_delivered_key`) so a later pause cannot lose them.
fn reconcile_key_state(
    observed: &mut BTreeSet<u16>,
    delivered: &mut BTreeSet<u16>,
    kernel: &AttributeSet<KeyCode>,
) -> Vec<WireEvent> {
    let missing: BTreeSet<u16> = observed
        .iter()
        .chain(delivered.iter())
        .copied()
        .filter(|code| !kernel.contains(KeyCode::new(*code)))
        .collect();
    observed.retain(|code| kernel.contains(KeyCode::new(*code)));
    release_key_events(missing)
}

fn release_all_pressed(
    observed: &mut BTreeSet<u16>,
    delivered: &mut BTreeSet<u16>,
) -> Vec<WireEvent> {
    let codes: BTreeSet<u16> = observed.union(delivered).copied().collect();
    observed.clear();
    release_key_events(codes)
}

fn exit_release_events(
    observed: &mut BTreeSet<u16>,
    delivered: &mut BTreeSet<u16>,
) -> Vec<WireEvent> {
    let codes: BTreeSet<u16> = observed.union(delivered).copied().collect();
    observed.clear();
    delivered.clear();
    release_key_events(codes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureInputAction {
    Forward,
    Drop,
    Reconcile,
}

/// Linux evdev requires clients to ignore every event through the next
/// `SYN_REPORT` after `SYN_DROPPED`. Reconcile only at that terminating sync.
fn classify_capture_event(wire: &WireEvent, dropping: &mut bool) -> CaptureInputAction {
    if *dropping {
        if wire.kind == EV_SYN && wire.code == SYN_REPORT {
            *dropping = false;
            return CaptureInputAction::Reconcile;
        }
        return CaptureInputAction::Drop;
    }
    if wire.kind == EV_SYN && wire.code == SYN_DROPPED {
        *dropping = true;
        return CaptureInputAction::Drop;
    }
    if !is_forwardable(wire) {
        return CaptureInputAction::Drop;
    }
    CaptureInputAction::Forward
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

async fn send_releases_best_effort(
    event_tx: &tokio::sync::mpsc::Sender<WireEvent>,
    observed: &mut BTreeSet<u16>,
    delivered: &mut BTreeSet<u16>,
) {
    for event in exit_release_events(observed, delivered) {
        let _ = tokio::time::timeout(RELEASE_SEND_TIMEOUT, event_tx.send(event)).await;
    }
}

fn cleanup_capture_reader(shared: &CaptureShared, path: &PathBuf, token: u64) {
    {
        let mut known = shared
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.get(path) == Some(&token) {
            known.remove(path);
        }
    }
    {
        let mut controls = shared
            .controls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if controls
            .get(path)
            .is_some_and(|control| control.token == token)
        {
            controls.remove(path);
        }
    }
    shared.active.fetch_sub(1, Ordering::AcqRel);
    shared.rescan.notify_one();
}

fn spawn_capture_reader(
    stream: RawEventStream,
    path: PathBuf,
    token: u64,
    shared: CaptureShared,
    mut control: tokio::sync::mpsc::UnboundedReceiver<CaptureCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = stream;
        let mut observed_keys = BTreeSet::new();
        let mut delivered_keys = BTreeSet::new();
        let event_tx = shared.sender.lock().await.clone();
        let Some(event_tx) = event_tx else {
            cleanup_capture_reader(&shared, &path, token);
            return;
        };
        let reserve_tx = event_tx.clone();
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut dropped = false;
        let mut paused = false;
        let mut relative = RelativeCoalescer::default();
        'outer: loop {
            while let Some(event) = pending.pop_front() {
                use tokio::sync::mpsc::error::TrySendError;
                match event_tx.try_send(event) {
                    Ok(()) => note_delivered_key(&mut delivered_keys, &event),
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
                        if !flush_relative_motion(
                            &mut relative,
                            &mut pending,
                            &mut frame_has_key,
                            &mut delivered_keys,
                            &event_tx,
                        ) {
                            break 'outer;
                        }
                        match command {
                            Some(CaptureCommand::Resume(ack)) => {
                                let result = resume_stream(&mut stream).await;
                                let ok = result.is_ok();
                                let _ = ack.send(result);
                                if !ok {
                                    send_releases_best_effort(
                                        &event_tx,
                                        &mut observed_keys,
                                        &mut delivered_keys,
                                    )
                                    .await;
                                    break 'outer;
                                }
                                paused = false;
                                let reconciled = match stream.device().get_key_state() {
                                    Ok(kernel) => reconcile_key_state(
                                        &mut observed_keys,
                                        &mut delivered_keys,
                                        &kernel,
                                    ),
                                    Err(_) => release_all_pressed(
                                        &mut observed_keys,
                                        &mut delivered_keys,
                                    ),
                                };
                                for event in reconciled {
                                    if !enqueue_capture_event(
                                        &mut pending,
                                        &mut frame_has_key,
                                        &mut delivered_keys,
                                        &event_tx,
                                        event,
                                    ) {
                                        break 'outer;
                                    }
                                }
                            }
                            Some(CaptureCommand::Pause(ack)) => {
                                clear_capture_buffer(&mut pending, &mut frame_has_key);
                                let _ = ack.send(());
                            }
                            Some(CaptureCommand::Detach) => {
                                send_releases_best_effort(
                                    &event_tx,
                                    &mut observed_keys,
                                    &mut delivered_keys,
                                )
                                .await;
                                break 'outer;
                            }
                            Some(CaptureCommand::Stop) | None => break 'outer,
                        }
                    }
                    permit = reserve_tx.reserve(), if !pending.is_empty() => {
                        let Ok(permit) = permit else { break 'outer; };
                        if let Some(event) = pending.pop_front() {
                            note_delivered_key(&mut delivered_keys, &event);
                            permit.send(event);
                        }
                    }
                }
                continue;
            }
            let relative_deadline = relative.deadline();
            tokio::select! {
                biased;
                _ = async move {
                    match relative_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if relative_deadline.is_some() => {
                    if !flush_relative_motion(
                        &mut relative,
                        &mut pending,
                        &mut frame_has_key,
                        &mut delivered_keys,
                        &event_tx,
                    ) {
                        break 'outer;
                    }
                    continue;
                }
                command = control.recv() => {
                    if !flush_relative_motion(
                        &mut relative,
                        &mut pending,
                        &mut frame_has_key,
                        &mut delivered_keys,
                        &event_tx,
                    ) {
                        break 'outer;
                    }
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
                        Some(CaptureCommand::Detach) => {
                            send_releases_best_effort(
                                &event_tx,
                                &mut observed_keys,
                                &mut delivered_keys,
                            )
                            .await;
                            break 'outer;
                        }
                        Some(CaptureCommand::Stop) | None => break 'outer,
                    }
                }
                permit = reserve_tx.reserve(), if !pending.is_empty() => {
                    let Ok(permit) = permit else { break 'outer; };
                    if let Some(event) = pending.pop_front() {
                        note_delivered_key(&mut delivered_keys, &event);
                        permit.send(event);
                    }
                }
                event = stream.next_event() => {
                    let Ok(event) = event else { break 'outer };
                    let wire = to_wire(&event);
                    let action = classify_capture_event(&wire, &mut dropped);
                    if matches!(action, CaptureInputAction::Forward)
                        && is_relative_motion(&wire)
                    {
                        if wire.value != 0 {
                            let (dx, dy) = if wire.code == RelativeAxisCode::REL_X.0 {
                                (wire.value, 0)
                            } else {
                                (0, wire.value)
                            };
                            relative.push(dx, dy, tokio::time::Instant::now());
                        }
                        continue;
                    }
                    if matches!(action, CaptureInputAction::Forward)
                        && wire.kind == EV_SYN
                        && wire.code == SYN_REPORT
                        && relative.deadline().is_some()
                    {
                        continue;
                    }
                    if relative.deadline().is_some()
                        && !flush_relative_motion(
                            &mut relative,
                            &mut pending,
                            &mut frame_has_key,
                            &mut delivered_keys,
                            &event_tx,
                        )
                    {
                        break 'outer;
                    }
                    match action {
                        CaptureInputAction::Drop => continue,
                        CaptureInputAction::Reconcile => {
                            let reconciled = match stream.device().get_key_state() {
                                Ok(kernel) => reconcile_key_state(
                                    &mut observed_keys,
                                    &mut delivered_keys,
                                    &kernel,
                                ),
                                Err(_) => release_all_pressed(
                                    &mut observed_keys,
                                    &mut delivered_keys,
                                ),
                            };
                            for event in reconciled {
                                if !enqueue_capture_event(
                                    &mut pending,
                                    &mut frame_has_key,
                                    &mut delivered_keys,
                                    &event_tx,
                                    event,
                                ) {
                                    break 'outer;
                                }
                            }
                        }
                        CaptureInputAction::Forward => {
                            if wire.kind == EV_KEY {
                                if wire.value == 0 {
                                    observed_keys.remove(&wire.code);
                                } else {
                                    observed_keys.insert(wire.code);
                                }
                            }
                            if !enqueue_capture_event(
                                &mut pending,
                                &mut frame_has_key,
                                &mut delivered_keys,
                                &event_tx,
                                wire,
                            ) {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        let _ = flush_relative_motion(
            &mut relative,
            &mut pending,
            &mut frame_has_key,
            &mut delivered_keys,
            &event_tx,
        );
        // Any reader exit that was not an explicit Stop may strand keys that
        // were delivered before the device vanished; best-effort releases keep
        // the remote target from holding them down indefinitely.
        send_releases_best_effort(&event_tx, &mut observed_keys, &mut delivered_keys).await;
        cleanup_capture_reader(&shared, &path, token);
    })
}

fn take_pending_capture_paths(pending: &StdMutex<BTreeSet<PathBuf>>) -> Vec<PathBuf> {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::take(&mut *pending).into_iter().collect()
}

fn detach_capture_path(shared: &CaptureShared, path: &PathBuf) {
    shared
        .known
        .lock()
        .expect("capture paths mutex")
        .remove(path);
    shared
        .pending
        .lock()
        .expect("capture pending mutex")
        .remove(path);
    let control = shared
        .controls
        .lock()
        .expect("capture controls mutex")
        .remove(path);
    if let Some(control) = control {
        let _ = control.sender.send(CaptureCommand::Detach);
    }
}

async fn try_attach_capture_paths(
    shared: &CaptureShared,
    paths: impl IntoIterator<Item = PathBuf>,
) -> usize {
    let mut attached = 0usize;
    for path in paths {
        if shared.closed.load(Ordering::Acquire) {
            break;
        }
        if shared.paused.load(Ordering::Acquire) {
            shared
                .pending
                .lock()
                .expect("capture pending mutex")
                .insert(path);
            continue;
        }
        if shared
            .known
            .lock()
            .expect("capture paths mutex")
            .contains_key(&path)
        {
            continue;
        }
        if attach_capture_device(shared, path.clone()).await {
            attached += 1;
        } else if !shared.closed.load(Ordering::Acquire)
            && !shared
                .known
                .lock()
                .expect("capture paths mutex")
                .contains_key(&path)
        {
            shared
                .pending
                .lock()
                .expect("capture pending mutex")
                .insert(path);
        }
    }
    attached
}

async fn consume_pending_capture_devices(shared: &CaptureShared) -> usize {
    let paths = take_pending_capture_paths(&shared.pending);
    try_attach_capture_paths(shared, paths).await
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
        .contains_key(&path)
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
    let token = shared
        .next_token
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let Some(control_rx) = register_control(&shared.controls, &shared.paused, path.clone(), token)
    else {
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
        .insert(path.clone(), token);
    shared.active.fetch_add(1, Ordering::AcqRel);
    let handle = spawn_capture_reader(stream, path, token, shared.clone(), control_rx);
    shared
        .tasks
        .lock()
        .expect("capture tasks mutex")
        .push(handle);
    true
}

async fn rescan_capture(shared: &CaptureShared, removed: &BTreeSet<PathBuf>, reconcile: bool) {
    if shared.closed.load(Ordering::Acquire) {
        return;
    }
    for path in removed {
        detach_capture_path(shared, path);
    }
    let taking_pending = !shared.paused.load(Ordering::Acquire);
    let pending_paths = if taking_pending {
        take_pending_capture_paths(&shared.pending)
    } else {
        Vec::new()
    };
    let discovered = match tokio::task::spawn_blocking(discover).await {
        Ok(Ok(devices)) => devices,
        _ => {
            if !pending_paths.is_empty() && !shared.paused.load(Ordering::Acquire) {
                let mut pending = shared
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending.extend(pending_paths);
            }
            return;
        }
    };
    let discovered_capturable: Vec<DeviceInfo> = discovered
        .into_iter()
        .filter(|info| info.class.is_capturable())
        .collect();
    let discovered_paths: BTreeSet<PathBuf> = discovered_capturable
        .iter()
        .map(|info| info.path.clone())
        .collect();
    if reconcile {
        let stale: Vec<PathBuf> = {
            let known = shared
                .known
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            known
                .keys()
                .filter(|path| !discovered_paths.contains(*path))
                .cloned()
                .collect()
        };
        for path in stale {
            detach_capture_path(shared, &path);
        }
        shared
            .pending
            .lock()
            .expect("capture pending mutex")
            .retain(|path| discovered_paths.contains(path));
    }
    let mut candidates: BTreeSet<PathBuf> = pending_paths
        .into_iter()
        .filter(|path| !reconcile || discovered_paths.contains(path))
        .collect();
    for info in discovered_capturable {
        if !shared
            .known
            .lock()
            .expect("capture paths mutex")
            .contains_key(&info.path)
        {
            candidates.insert(info.path);
        }
    }
    if shared.paused.load(Ordering::Acquire) {
        let mut pending = shared
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for path in candidates {
            if !shared
                .known
                .lock()
                .expect("capture paths mutex")
                .contains_key(&path)
            {
                pending.insert(path);
            }
        }
        return;
    }
    try_attach_capture_paths(shared, candidates).await;
}

async fn capture_hotplug_loop(watcher: DeviceWatcher, shared: CaptureShared) {
    loop {
        tokio::select! {
            biased;
            _ = shared.rescan.notified() => {
                rescan_capture(&shared, &BTreeSet::new(), false).await;
            }
            batch = watcher.wait() => {
                match batch {
                    Ok(batch) => {
                        rescan_capture(&shared, &batch.removed, batch.overflow).await;
                    }
                    Err(_) => {
                        return;
                    }
                }
            }
        }
        if shared.closed.load(Ordering::Acquire) {
            return;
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
            if !info.class.is_capturable() {
                continue;
            }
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
        let watcher = DeviceWatcher::open().ok();
        let shared = CaptureShared {
            tasks: Arc::new(StdMutex::new(Vec::with_capacity(streams.len() + 2))),
            controls: Arc::new(StdMutex::new(BTreeMap::new())),
            paused: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            sender: Arc::new(tokio::sync::Mutex::new(Some(events))),
            active: Arc::new(AtomicUsize::new(0)),
            known: Arc::new(StdMutex::new(BTreeMap::new())),
            pending: Arc::new(StdMutex::new(BTreeSet::new())),
            attach_lock: Arc::new(tokio::sync::Mutex::new(())),
            next_token: Arc::new(AtomicU64::new(0)),
            rescan: Arc::new(tokio::sync::Notify::new()),
        };
        for (path, stream) in streams {
            let token = shared
                .next_token
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            let Some(control_rx) =
                register_control(&shared.controls, &shared.paused, path.clone(), token)
            else {
                let mut stream = stream;
                let _ = stream.device_mut().ungrab();
                continue;
            };
            shared
                .known
                .lock()
                .expect("capture paths mutex")
                .insert(path.clone(), token);
            shared.active.fetch_add(1, Ordering::AcqRel);
            let handle = spawn_capture_reader(stream, path, token, shared.clone(), control_rx);
            shared
                .tasks
                .lock()
                .expect("capture tasks mutex")
                .push(handle);
        }
        if let Some(watcher) = watcher {
            // One scan after the watch is armed closes the discover/prepare
            // to watcher-install gap for both initial and prepared captures.
            rescan_capture(&shared, &BTreeSet::new(), false).await;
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
        let controls: Vec<(PathBuf, CaptureControl)> = self
            .shared
            .controls
            .lock()
            .expect("capture controls mutex")
            .iter()
            .map(|(path, control)| (path.clone(), control.clone()))
            .collect();
        let mut alive = BTreeMap::new();
        let mut acks = Vec::with_capacity(controls.len());
        for (path, control) in controls {
            let (ack, receiver) = tokio::sync::oneshot::channel();
            if control.sender.send(CaptureCommand::Pause(ack)).is_ok() {
                alive.insert(path, control.token);
                acks.push(receiver);
            }
        }
        for ack in acks {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(250), ack).await;
        }
        let mut controls = self
            .shared
            .controls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        controls.retain(|path, control| alive.get(path) == Some(&control.token));
        Ok(())
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        if !self.is_paused {
            let _ = consume_pending_capture_devices(&self.shared).await;
            return Ok(());
        }
        let controls: Vec<(PathBuf, CaptureControl)> = self
            .shared
            .controls
            .lock()
            .expect("capture controls mutex")
            .iter()
            .map(|(path, control)| (path.clone(), control.clone()))
            .collect();
        let mut pending = Vec::with_capacity(controls.len());
        for (path, control) in controls {
            let (ack, receiver) = tokio::sync::oneshot::channel();
            if control.sender.send(CaptureCommand::Resume(ack)).is_ok() {
                pending.push((path, control, receiver));
            }
        }
        let mut alive: BTreeMap<PathBuf, u64> = BTreeMap::new();
        let mut first_error = None;
        let mut succeeded = 0usize;
        for (path, control, ack) in pending {
            match tokio::time::timeout(std::time::Duration::from_millis(500), ack).await {
                Ok(Ok(Ok(()))) => {
                    alive.insert(path, control.token);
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
        {
            let mut controls = self
                .shared
                .controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controls.retain(|path, control| alive.get(path) == Some(&control.token));
        }
        if succeeded == 0 {
            // The previously grabbed devices could not resume, or there were
            // no readers left. A device that hotplugged while paused can still
            // rescue the capture pool.
            self.shared.paused.store(false, Ordering::Release);
            let attached = consume_pending_capture_devices(&self.shared).await;
            let live_controls = !self
                .shared
                .controls
                .lock()
                .expect("capture controls mutex")
                .is_empty();
            if attached > 0 || live_controls {
                self.is_paused = false;
                return Ok(());
            }
            self.shared.paused.store(true, Ordering::Release);
            return Err(first_error.unwrap_or_else(|| io::Error::other("no capture devices")));
        }
        self.is_paused = false;
        self.shared.paused.store(false, Ordering::Release);
        let _ = consume_pending_capture_devices(&self.shared).await;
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

    fn signal_stop(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.paused.store(true, Ordering::Release);
        let mut controls = self
            .shared
            .controls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for control in controls.values() {
            let _ = control.sender.send(CaptureCommand::Stop);
        }
        controls.clear();
    }

    fn abort_tasks(&self) -> Vec<tokio::task::JoinHandle<()>> {
        let mut tasks = self
            .shared
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let handles = std::mem::take(&mut *tasks);
        for task in &handles {
            task.abort();
        }
        handles
    }

    pub fn stop(&mut self) {
        self.is_paused = true;
        self.signal_stop();
        drop(self.abort_tasks());
    }

    /// Abort readers and await their JoinHandles so every device fd is closed
    /// before a later grab attempt. This avoids the old 2 ms timing guess.
    pub async fn stop_and_drain(&mut self) {
        self.is_paused = true;
        self.signal_stop();
        for task in self.abort_tasks() {
            let _ = task.await;
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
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
            shared: test_capture_shared(Arc::new(tokio::sync::Mutex::new(Some(tx))), pending),
            is_paused: true,
            events: Some(rx),
        }
    }
}

#[cfg(test)]
fn test_capture_shared(
    sender: Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<WireEvent>>>>,
    pending: BTreeSet<PathBuf>,
) -> CaptureShared {
    CaptureShared {
        tasks: Arc::new(StdMutex::new(Vec::new())),
        controls: Arc::new(StdMutex::new(BTreeMap::new())),
        paused: Arc::new(AtomicBool::new(true)),
        closed: Arc::new(AtomicBool::new(false)),
        sender,
        active: Arc::new(AtomicUsize::new(0)),
        known: Arc::new(StdMutex::new(BTreeMap::new())),
        pending: Arc::new(StdMutex::new(pending)),
        attach_lock: Arc::new(tokio::sync::Mutex::new(())),
        next_token: Arc::new(AtomicU64::new(0)),
        rescan: Arc::new(tokio::sync::Notify::new()),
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
            DeviceClass::Touchpad
        );
        assert!(!DeviceClass::Touchpad.is_capturable());
        assert!(DeviceClass::Touchpad.is_monitorable());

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
    fn capture_prepare_skips_touchpad_and_other_devices() {
        let touchpad = DeviceInfo {
            path: PathBuf::from("/nonexistent/limina-touchpad"),
            name: "touchpad".to_owned(),
            class: DeviceClass::Touchpad,
        };
        let other = DeviceInfo {
            path: PathBuf::from("/nonexistent/limina-other"),
            name: "other".to_owned(),
            class: DeviceClass::Other,
        };
        let prepared = Capture::prepare(&[touchpad, other]).expect("no capturable devices to open");
        assert!(prepared.devices.is_empty());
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
        let mut observed: BTreeSet<u16> = [key_a, key_b].into_iter().collect();
        let mut delivered: BTreeSet<u16> = [key_a, key_b].into_iter().collect();
        let mut kernel = AttributeSet::<KeyCode>::new();
        kernel.insert(KeyCode::KEY_B);
        let events = reconcile_key_state(&mut observed, &mut delivered, &kernel);
        assert_eq!(
            events,
            vec![event(EV_KEY, key_a, 0), event(EV_SYN, SYN_REPORT, 0)]
        );
        assert!(!events.iter().any(|ev| !is_forwardable(ev)));
        assert_eq!(observed.into_iter().collect::<Vec<_>>(), vec![key_b]);
        note_delivered_key(&mut delivered, &events[0]);
        assert_eq!(delivered.into_iter().collect::<Vec<_>>(), vec![key_b]);

        // A release that was only queued in `pending` and dropped by pause
        // must remain in the delivered set so resume synthesizes it.
        let mut observed = BTreeSet::new();
        let mut delivered: BTreeSet<u16> = [key_a].into_iter().collect();
        let empty = AttributeSet::<KeyCode>::new();
        let events = reconcile_key_state(&mut observed, &mut delivered, &empty);
        assert_eq!(
            events,
            vec![event(EV_KEY, key_a, 0), event(EV_SYN, SYN_REPORT, 0)]
        );
        assert!(delivered.contains(&key_a));
    }

    #[test]
    fn syn_dropped_discards_partial_frame_until_next_report() {
        let mut dropping = false;
        let dropped = event(EV_SYN, SYN_DROPPED, 0);
        assert_eq!(
            classify_capture_event(&dropped, &mut dropping),
            CaptureInputAction::Drop
        );
        assert!(dropping);
        assert_eq!(
            classify_capture_event(&event(EV_KEY, 30, 1), &mut dropping),
            CaptureInputAction::Drop
        );
        assert_eq!(
            classify_capture_event(&event(EV_REL, 0, 5), &mut dropping),
            CaptureInputAction::Drop
        );
        assert_eq!(
            classify_capture_event(&event(EV_SYN, SYN_REPORT, 0), &mut dropping),
            CaptureInputAction::Reconcile
        );
        assert!(!dropping);
        assert_eq!(
            classify_capture_event(&event(EV_KEY, 31, 1), &mut dropping),
            CaptureInputAction::Forward
        );
        assert_eq!(
            classify_capture_event(&event(EV_SYN, crate::SYN_MT_REPORT, 0), &mut dropping),
            CaptureInputAction::Drop
        );
    }

    #[test]
    fn reconcile_failure_releases_all_remembered_keys() {
        let mut observed: BTreeSet<u16> = [30].into_iter().collect();
        let mut delivered: BTreeSet<u16> = [30, 31].into_iter().collect();
        let events = release_all_pressed(&mut observed, &mut delivered);
        assert_eq!(
            events,
            vec![
                event(EV_KEY, 30, 0),
                event(EV_KEY, 31, 0),
                event(EV_SYN, SYN_REPORT, 0)
            ]
        );
        assert!(observed.is_empty());
        note_delivered_key(&mut delivered, &events[0]);
        note_delivered_key(&mut delivered, &events[1]);
        assert!(delivered.is_empty());
    }

    #[test]
    fn unexpected_reader_exit_releases_observed_and_delivered_keys() {
        let mut observed: BTreeSet<u16> = [30].into_iter().collect();
        let mut delivered: BTreeSet<u16> = [30, 31].into_iter().collect();
        let events = exit_release_events(&mut observed, &mut delivered);
        assert_eq!(
            events,
            vec![
                event(EV_KEY, 30, 0),
                event(EV_KEY, 31, 0),
                event(EV_SYN, SYN_REPORT, 0)
            ]
        );
        assert!(observed.is_empty());
        assert!(delivered.is_empty());
    }

    #[test]
    fn capture_pause_clears_pending_and_key_frame() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let initial = event(EV_SYN, SYN_REPORT, 0);
        tx.try_send(initial).expect("fill capture channel");
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut delivered = BTreeSet::new();
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            event(EV_KEY, KeyCode::KEY_A.0, 1)
        ));
        assert!(!pending.is_empty());
        assert!(frame_has_key);
        clear_capture_buffer(&mut pending, &mut frame_has_key);
        assert!(pending.is_empty());
        assert!(!frame_has_key);
    }

    #[test]
    fn pause_drops_queued_release_but_keeps_delivered_key_for_resume() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut delivered = BTreeSet::new();
        let press = event(EV_KEY, 30, 1);
        let release = event(EV_KEY, 30, 0);
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            press
        ));
        assert!(delivered.contains(&30));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            release
        ));
        assert!(
            delivered.contains(&30),
            "unsent release must not clear delivered"
        );
        assert_eq!(pending.len(), 1);
        clear_capture_buffer(&mut pending, &mut frame_has_key);
        let mut observed = BTreeSet::new();
        let kernel = AttributeSet::<KeyCode>::new();
        let reconciled = reconcile_key_state(&mut observed, &mut delivered, &kernel);
        assert_eq!(
            reconciled,
            vec![event(EV_KEY, 30, 0), event(EV_SYN, SYN_REPORT, 0)]
        );
    }

    #[tokio::test]
    async fn capture_resume_reports_zero_devices_and_requeues_pending() {
        let missing = PathBuf::from("/nonexistent/limina-resume-test-event");
        let mut capture = Capture::test_paused_with_pending(missing.clone());
        assert!(capture.is_paused());
        assert!(
            !capture
                .shared
                .pending
                .lock()
                .expect("pending mutex")
                .is_empty()
        );
        let err = capture.resume().await.expect_err("no device attached");
        assert!(err.to_string().contains("no capture devices"), "{err}");
        assert!(capture.is_paused(), "failed resume must keep pool paused");
        assert!(capture.shared.paused.load(Ordering::Acquire));
        assert!(
            capture
                .shared
                .pending
                .lock()
                .expect("pending mutex")
                .contains(&missing),
            "failed pending path must be requeued, not dropped"
        );
    }

    #[tokio::test]
    async fn capture_resume_with_no_readers_and_no_pending_errors() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let shared =
            test_capture_shared(Arc::new(tokio::sync::Mutex::new(Some(tx))), BTreeSet::new());
        let mut capture = Capture {
            shared,
            is_paused: true,
            events: Some(rx),
        };
        let err = capture.resume().await.expect_err("zero devices");
        assert!(err.to_string().contains("no capture devices"), "{err}");
        assert!(capture.is_paused());
    }

    #[test]
    fn device_event_filter_accepts_permissions_and_removal_events() {
        let event_name = c"event5";
        assert!(device_dir_event_relevant(
            ReadFlags::CREATE,
            Some(event_name)
        ));
        assert!(device_dir_event_relevant(
            ReadFlags::ATTRIB,
            Some(event_name)
        ));
        assert!(device_dir_event_relevant(
            ReadFlags::DELETE,
            Some(event_name)
        ));
        assert!(device_dir_event_relevant(
            ReadFlags::MOVED_FROM,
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
    fn watcher_clears_readiness_without_busy_spin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
                .expect("runtime");
            let result = rt.block_on(async {
                let watcher = DeviceWatcher::open_dir(&dir_path).expect("watcher");
                std::fs::write(dir_path.join("mouse0"), b"x").expect("mouse node");
                tokio::time::sleep(Duration::from_millis(50)).await;
                tokio::time::timeout(Duration::from_millis(150), watcher.wait())
                    .await
                    .is_err()
            });
            let _ = tx.send(result);
        });
        let completed = rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false);
        if completed {
            handle.join().expect("watcher test thread");
        }
        assert!(
            completed,
            "irrelevant inotify event left readiness set and busy-spun"
        );
    }

    #[tokio::test]
    async fn watcher_reports_create_and_delete_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let watcher = DeviceWatcher::open_dir(dir.path()).expect("watcher");
        let event_path = dir.path().join("event9");
        std::fs::write(&event_path, b"x").expect("create event node");
        let batch = tokio::time::timeout(Duration::from_secs(1), watcher.wait())
            .await
            .expect("create wake")
            .expect("create batch");
        assert!(batch.rescan);
        assert!(!batch.removed.contains(&event_path));

        std::fs::remove_file(&event_path).expect("remove event node");
        let batch = tokio::time::timeout(Duration::from_secs(1), watcher.wait())
            .await
            .expect("delete wake")
            .expect("delete batch");
        assert!(batch.rescan);
        assert!(
            batch.removed.contains(&event_path),
            "DELETE must report the removed node path"
        );
    }

    #[tokio::test]
    async fn monitor_failure_closes_activity_channel_and_presence_is_serialized() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let shared = MonitorShared {
            sender: Arc::new(tokio::sync::Mutex::new(Some(tx))),
            presence: Arc::new(tokio::sync::Mutex::new(MonitorPresence::default())),
            pointer_activity: Arc::new(StdMutex::new(None)),
            buttons: Arc::new(AtomicU8::new(0)),
            relative_streams: Arc::new(AtomicUsize::new(0)),
            push_available: Arc::new(AtomicBool::new(false)),
            push_track: Arc::new(AtomicBool::new(false)),
            last_relative_motion: Arc::new(StdMutex::new(None)),
            last_absolute_motion: Arc::new(StdMutex::new(None)),
            known: Arc::new(StdMutex::new(BTreeMap::new())),
            next_token: Arc::new(AtomicU64::new(0)),
            rescan: Arc::new(tokio::sync::Notify::new()),
            tasks: Arc::new(StdMutex::new(Vec::new())),
        };
        let path = PathBuf::from("/dev/input/event0");
        let first = monitor_stream_added(&shared, path.clone(), false, true).await;
        assert_eq!(
            rx.recv().await,
            Some(LocalMonitorEvent::DevicesChanged { present: true })
        );
        let second = monitor_stream_added(&shared, path.clone(), false, false).await;
        assert!(rx.try_recv().is_err());
        monitor_stream_finished(&shared, &path, first, false).await;
        assert!(rx.try_recv().is_err(), "still one live stream");
        monitor_stream_finished(&shared, &path, second, false).await;
        assert_eq!(
            rx.recv().await,
            Some(LocalMonitorEvent::DevicesChanged { present: false })
        );
        assert!(!shared.presence.lock().await.present);

        fail_monitor(&shared).await;
        assert_eq!(
            rx.recv().await,
            None,
            "watcher failure must close the activity channel"
        );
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
    fn relative_coalescer_sums_axes_and_saturates() {
        let now = tokio::time::Instant::now();
        let mut coalescer = RelativeCoalescer::default();
        coalescer.push(3, -2, now);
        coalescer.push(i32::MAX, 4, now);
        assert_eq!(coalescer.take(), Some((i32::MAX, 2)));
        assert_eq!(coalescer.take(), None);
        assert!(coalescer.deadline().is_none());
    }

    #[tokio::test]
    async fn capture_stop_and_drain_awaits_aborted_tasks() {
        let mut capture = Capture::test_paused_with_pending(PathBuf::from("/dev/input/event0"));
        let dropped = Arc::new(AtomicBool::new(false));
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let guard = SetOnDrop(Arc::clone(&dropped));
        let handle = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        capture
            .shared
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
        capture.stop_and_drain().await;
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn capture_drop_recovers_from_poisoned_control_mutex() {
        let capture = Capture::test_paused_with_pending(PathBuf::from("/dev/input/event0"));
        let controls = Arc::clone(&capture.shared.controls);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = controls.lock().expect("poison control mutex for test");
            panic!("poison the capture mutex");
        }));
        assert!(poisoned.is_err());
        assert!(controls.is_poisoned());
        drop(capture);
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
        let controls = Arc::new(StdMutex::new(BTreeMap::new()));
        let paused = Arc::new(AtomicBool::new(false));
        let path = PathBuf::from("/dev/input/event0");
        let _rx = register_control(&controls, &paused, path.clone(), 1)
            .expect("register initial control");
        assert_eq!(
            controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        paused.store(true, Ordering::Release);
        let controls_for_thread = Arc::clone(&controls);
        let paused_for_thread = Arc::clone(&paused);
        let path_for_thread = path.clone();
        let registered = std::thread::spawn(move || {
            register_control(&controls_for_thread, &paused_for_thread, path_for_thread, 2).is_some()
        })
        .join()
        .expect("registration thread");
        assert!(
            !registered,
            "a hotplug device must not register during pause"
        );
        assert_eq!(
            controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn detached_path_clears_known_pending_and_control() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let path = PathBuf::from("/dev/input/event3");
        let mut pending = BTreeSet::new();
        pending.insert(path.clone());
        let shared = test_capture_shared(Arc::new(tokio::sync::Mutex::new(Some(tx))), pending);
        shared.paused.store(false, Ordering::Release);
        shared.known.lock().unwrap().insert(path.clone(), 7);
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        shared.controls.lock().unwrap().insert(
            path.clone(),
            CaptureControl {
                token: 7,
                sender: control_tx,
            },
        );
        detach_capture_path(&shared, &path);
        assert!(!shared.known.lock().unwrap().contains_key(&path));
        assert!(!shared.pending.lock().unwrap().contains(&path));
        assert!(!shared.controls.lock().unwrap().contains_key(&path));
        assert!(matches!(control_rx.try_recv(), Ok(CaptureCommand::Detach)));

        // A late cleanup from an old reader must not remove a replacement
        // reader that reused the same path.
        shared.known.lock().unwrap().insert(path.clone(), 8);
        shared.active.store(2, Ordering::Release);
        cleanup_capture_reader(&shared, &path, 7);
        assert_eq!(shared.known.lock().unwrap().get(&path), Some(&8));
        cleanup_capture_reader(&shared, &path, 8);
        assert!(!shared.known.lock().unwrap().contains_key(&path));
        assert_eq!(shared.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn paused_rescan_queues_discovered_devices_without_opening() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let shared =
            test_capture_shared(Arc::new(tokio::sync::Mutex::new(Some(tx))), BTreeSet::new());
        rescan_capture(&shared, &BTreeSet::new(), false).await;
        // The current host's monitorable input set (possibly empty) must only
        // be queued while paused, never opened or grabbed.
        assert!(shared.known.lock().unwrap().is_empty());
    }

    #[test]
    fn capture_backlog_preserves_key_frames_and_drops_motion_when_full() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let initial = event(EV_SYN, 0, 0);
        tx.try_send(initial).expect("fill capture channel");
        let mut pending = std::collections::VecDeque::new();
        let mut frame_has_key = false;
        let mut delivered = BTreeSet::new();
        let down = event(EV_KEY, 30, 1);
        let sync = event(EV_SYN, 0, 0);
        let up = event(EV_KEY, 30, 0);

        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            down
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            event(EV_REL, 0, 3)
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            sync
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
            &tx,
            up
        ));
        assert!(enqueue_capture_event(
            &mut pending,
            &mut frame_has_key,
            &mut delivered,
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
    #[test]
    fn push_availability_follows_the_latest_pointer_source() {
        let shared = MonitorShared {
            sender: Arc::new(tokio::sync::Mutex::new(None)),
            presence: Arc::new(tokio::sync::Mutex::new(MonitorPresence::default())),
            pointer_activity: Arc::new(StdMutex::new(None)),
            buttons: Arc::new(AtomicU8::new(0)),
            relative_streams: Arc::new(AtomicUsize::new(1)),
            push_available: Arc::new(AtomicBool::new(true)),
            push_track: Arc::new(AtomicBool::new(false)),
            last_relative_motion: Arc::new(StdMutex::new(None)),
            last_absolute_motion: Arc::new(StdMutex::new(None)),
            known: Arc::new(StdMutex::new(BTreeMap::new())),
            next_token: Arc::new(AtomicU64::new(0)),
            rescan: Arc::new(tokio::sync::Notify::new()),
            tasks: Arc::new(StdMutex::new(Vec::new())),
        };
        let base = Instant::now();
        *shared
            .last_relative_motion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(base + Duration::from_millis(10));
        *shared
            .last_absolute_motion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(base + Duration::from_millis(20));
        assert_eq!(refresh_push_availability(&shared), Some(false));
        *shared
            .last_relative_motion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(base + Duration::from_millis(30));
        assert_eq!(refresh_push_availability(&shared), Some(true));
        shared.relative_streams.store(0, Ordering::Release);
        assert_eq!(refresh_push_availability(&shared), Some(false));
    }
}
