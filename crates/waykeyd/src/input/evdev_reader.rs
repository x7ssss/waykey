use evdev::{AbsoluteAxisType, AttributeSetRef, Device, EventType, Key, RelativeAxisType};
use notify::{
    Config as NotifyConfig, Event as NotifyEvent, EventKind, RecommendedWatcher, RecursiveMode,
    Watcher,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use waykey_core::io::BoxFuture;
use waykey_core::{
    should_grab_device_with_options, DeviceInfo, InputError, InputEvent, InputSource, KeyCode,
    KeyState, KillSwitchDetector,
};

const DEV_INPUT_DIR: &str = "/dev/input";

/// Interval between `EVIOCGKEY` polls while waiting for all physical keys to be released.
pub const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Maximum time to wait for held physical keys to be released before grabbing a device.
pub const IDLE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of stale events drained immediately after `EVIOCGRAB`.
const MAX_STALE_DRAIN_EVENTS: usize = 256;

/// Maximum number of raw `evdev` events drained per epoll wakeup batch.
const MAX_READ_BATCH_EVENTS: usize = 256;

/// Retry backoff delays when opening a hotplugged `/dev/input/event*` node fails with
/// `PermissionDenied` while udev is still applying `input` group permissions (~500ms total).
pub const HOTPLUG_OPEN_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(50),
    Duration::from_millis(75),
    Duration::from_millis(100),
    Duration::from_millis(125),
    Duration::from_millis(150),
];

/// Retry `opener` with backoff when it fails with [`std::io::ErrorKind::PermissionDenied`].
///
/// Used during `/dev/input` hotplug to ride out the race between kernel device node creation
/// and udev applying `input`-group ACLs/permissions.
pub async fn open_with_permission_retry<T, F>(
    mut opener: F,
    retry_delays: &[Duration],
    cancel: &CancellationToken,
) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    let mut attempt = 0;
    loop {
        match opener() {
            Ok(val) => return Ok(val),
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < retry_delays.len() =>
            {
                let delay = retry_delays[attempt];
                attempt += 1;
                tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "cancelled while retrying device open",
                        ));
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Tracks which keys are currently held down on a single physical `evdev` device so that
/// if the device disconnects or its reader task exits unexpectedly, synthetic key-up events
/// can be emitted immediately to prevent stuck keys and stale hotkey modifier state.
#[derive(Debug, Default)]
pub struct DeviceKeyTracker {
    held_keys: HashSet<KeyCode>,
    held_raw_keys: HashSet<u16>,
}

impl DeviceKeyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update held key tracking from a normalized event produced by this physical device.
    pub fn record_event(&mut self, event: InputEvent) {
        match event {
            InputEvent::Key {
                code,
                state: KeyState::Pressed | KeyState::Repeat,
            } => {
                self.held_keys.insert(code);
            }
            InputEvent::Key {
                code,
                state: KeyState::Released,
            } => {
                self.held_keys.remove(&code);
            }
            InputEvent::Raw {
                event_type,
                code,
                value,
            } if event_type == EventType::KEY.0 => match value {
                1 | 2 => {
                    self.held_raw_keys.insert(code);
                }
                0 => {
                    self.held_raw_keys.remove(&code);
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Returns `true` if no keys are currently tracked as held on this device.
    pub fn is_empty(&self) -> bool {
        self.held_keys.is_empty() && self.held_raw_keys.is_empty()
    }

    /// Drain all currently held keys into synthetic key-up [`InputEvent`]s followed by `Sync`.
    pub fn drain_release_events(&mut self) -> Vec<InputEvent> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut keys: Vec<KeyCode> = self.held_keys.drain().collect();
        keys.sort();
        let mut raw_keys: Vec<u16> = self.held_raw_keys.drain().collect();
        raw_keys.sort();

        let mut out = Vec::with_capacity(keys.len() + raw_keys.len() + 1);
        for code in keys {
            out.push(InputEvent::key_up(code));
        }
        for code in raw_keys {
            out.push(InputEvent::Raw {
                event_type: EventType::KEY.0,
                code,
                value: 0,
            });
        }
        out.push(InputEvent::Sync);
        out
    }
}

/// Outcome of waiting for a device's physical key state (`EVIOCGKEY`) to become idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleWaitOutcome {
    /// No keys are currently held down on the device.
    Idle,
    /// Timeout expired while one or more key codes remained held down.
    TimedOut(Vec<u16>),
    /// Wait was aborted because shutdown/cancellation was requested.
    Cancelled,
}

/// Poll `poll_held_keys` every `poll_interval` until it returns an empty slice or `timeout` elapses.
///
/// Used before `EVIOCGRAB` to prevent splitting a press/release pair across the grab boundary
/// (which would otherwise leave a key stuck repeating in the compositor).
pub async fn wait_for_idle_keys<F>(
    mut poll_held_keys: F,
    poll_interval: Duration,
    timeout: Duration,
    cancel: &CancellationToken,
) -> IdleWaitOutcome
where
    F: FnMut() -> Vec<u16>,
{
    let deadline = Instant::now() + timeout;
    loop {
        let held = poll_held_keys();
        if held.is_empty() {
            return IdleWaitOutcome::Idle;
        }
        if Instant::now() >= deadline {
            return IdleWaitOutcome::TimedOut(held);
        }
        tokio::select! {
            _ = cancel.cancelled() => return IdleWaitOutcome::Cancelled,
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
}

/// Multi-device `evdev` reader with:
/// - Wait-for-idle-keys (`EVIOCGKEY`) + stale event drain before/after `EVIOCGRAB`
/// - Exclusive `EVIOCGRAB` grabbing with RAII `UngrabGuard`
/// - Unconditional virtual device loop filtering (`0x1209:0x574B` / `"WayKey Virtual"`)
/// - Optional skipping of pointer-only interfaces when no config rule intercepts pointer events
/// - Hardcoded raw emergency kill-switch (`LCtrl + Space + Esc`) evaluated directly in the `evdev` loop
/// - Dynamic `/dev/input` hotplugging via `notify` (`inotify`)
/// - Two-phase shutdown: raw kill-switch cancels `daemon_cancel` so virtual keys are flushed BEFORE
///   `ungrab_cancel` releases all `EVIOCGRAB` locks.
pub struct EvdevInputSource {
    rx: mpsc::UnboundedReceiver<InputEvent>,
    _watcher: RecommendedWatcher,
    manager_task: JoinHandle<()>,
}

impl EvdevInputSource {
    /// Start scanning `/dev/input/event*`, grabbing eligible devices, and watching for hotplugs.
    ///
    /// - `daemon_cancel`: cancelled immediately if the raw emergency kill-switch fires.
    /// - `ungrab_cancel`: cancelled by the caller AFTER virtual `uinput` keys have been released,
    ///   causing every device task to drop its `UngrabGuard` and release `EVIOCGRAB`.
    pub fn start(
        include_devices: Vec<String>,
        exclude_devices: Vec<String>,
        grab_pointer_devices: bool,
        custom_kill_switch: Option<Vec<KeyCode>>,
        daemon_cancel: CancellationToken,
        ungrab_cancel: CancellationToken,
    ) -> Result<Self, InputError> {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (hotplug_tx, mut hotplug_rx) = mpsc::unbounded_channel::<PathBuf>();

        let mut watcher = RecommendedWatcher::new(
            move |res: Result<NotifyEvent, notify::Error>| {
                if let Ok(event) = res {
                    if matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                        for path in event.paths {
                            if is_event_device_path(&path) {
                                let _ = hotplug_tx.send(path);
                            }
                        }
                    }
                }
            },
            NotifyConfig::default(),
        )
        .map_err(|e| InputError::Backend(format!("failed to initialize inotify watcher: {e}")))?;

        watcher
            .watch(Path::new(DEV_INPUT_DIR), RecursiveMode::NonRecursive)
            .map_err(|e| InputError::Backend(format!("failed to watch {DEV_INPUT_DIR}: {e}")))?;

        let grabbed_paths = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
        let raw_kill_switch = Arc::new(Mutex::new(KillSwitchDetector::new(custom_kill_switch)));

        let manager_task = tokio::spawn(async move {
            let mut device_tasks: Vec<JoinHandle<()>> = Vec::new();

            // Initial scan of existing /dev/input/event* devices (no permission retry needed).
            for path in scan_event_devices(Path::new(DEV_INPUT_DIR)) {
                if let Some(handle) = try_spawn_device_reader(
                    path,
                    include_devices.clone(),
                    exclude_devices.clone(),
                    grab_pointer_devices,
                    &[],
                    Arc::clone(&grabbed_paths),
                    Arc::clone(&raw_kill_switch),
                    event_tx.clone(),
                    daemon_cancel.clone(),
                    ungrab_cancel.clone(),
                ) {
                    device_tasks.push(handle);
                }
            }

            // Listen for hotplugged devices until ungrab_cancel triggers.
            loop {
                tokio::select! {
                    _ = ungrab_cancel.cancelled() => {
                        break;
                    }
                    maybe_path = hotplug_rx.recv() => {
                        let Some(path) = maybe_path else {
                            break;
                        };
                        if ungrab_cancel.is_cancelled() || daemon_cancel.is_cancelled() {
                            break;
                        }

                        // Prune completed device tasks (e.g. previously unplugged devices).
                        device_tasks.retain(|h| !h.is_finished());

                        // Retry opening with short backoff in case udev is still applying permissions.
                        if let Some(handle) = try_spawn_device_reader(
                            path,
                            include_devices.clone(),
                            exclude_devices.clone(),
                            grab_pointer_devices,
                            HOTPLUG_OPEN_RETRY_DELAYS,
                            Arc::clone(&grabbed_paths),
                            Arc::clone(&raw_kill_switch),
                            event_tx.clone(),
                            daemon_cancel.clone(),
                            ungrab_cancel.clone(),
                        ) {
                            device_tasks.push(handle);
                        }
                    }
                }
            }

            // Ensure every device task completes its explicit ungrab() before returning.
            for handle in device_tasks {
                let _ = handle.await;
            }
        });

        Ok(Self {
            rx: event_rx,
            _watcher: watcher,
            manager_task,
        })
    }

    /// Wait until all grabbed `evdev` device tasks have released their `EVIOCGRAB` locks.
    pub async fn shutdown(self) {
        let _ = self.manager_task.await;
    }
}

impl InputSource for EvdevInputSource {
    fn next_event(&mut self) -> BoxFuture<'_, Option<InputEvent>> {
        Box::pin(async move { self.rx.recv().await })
    }

    fn try_next_event(&mut self) -> Option<InputEvent> {
        self.rx.try_recv().ok()
    }
}

fn is_event_device_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("event"))
}

fn scan_event_devices(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        warn!(dir = %dir.display(), "unable to read input device directory");
        return paths;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_event_device_path(&path) {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

/// Standard alphanumeric keyboard keys required to classify a device as a real keyboard.
const REQUIRED_KEYBOARD_KEYS: &[Key] = &[
    Key::KEY_A,
    Key::KEY_B,
    Key::KEY_C,
    Key::KEY_D,
    Key::KEY_E,
    Key::KEY_F,
    Key::KEY_G,
    Key::KEY_H,
    Key::KEY_I,
    Key::KEY_J,
    Key::KEY_K,
    Key::KEY_L,
    Key::KEY_M,
    Key::KEY_N,
    Key::KEY_O,
    Key::KEY_P,
    Key::KEY_Q,
    Key::KEY_R,
    Key::KEY_S,
    Key::KEY_T,
    Key::KEY_U,
    Key::KEY_V,
    Key::KEY_W,
    Key::KEY_X,
    Key::KEY_Y,
    Key::KEY_Z,
    Key::KEY_ENTER,
    Key::KEY_SPACE,
];

/// Returns `true` if `keys` advertises standard alphanumeric keyboard keys
/// (`KEY_A`..`KEY_Z`, `KEY_ENTER`, and `KEY_SPACE`).
pub fn has_standard_keyboard_keys(keys: Option<&AttributeSetRef<Key>>) -> bool {
    let Some(keys) = keys else {
        return false;
    };
    REQUIRED_KEYBOARD_KEYS.iter().all(|&k| keys.contains(k))
}

/// Returns `true` if the device advertises `EV_ABS` axes characteristic of a touchpad,
/// touchscreen, drawing tablet, or gamepad/joystick.
pub fn has_abs_pointer_or_gamepad_axes(
    abs_axes: Option<&AttributeSetRef<AbsoluteAxisType>>,
    keys: Option<&AttributeSetRef<Key>>,
) -> bool {
    let Some(axes) = abs_axes else {
        return false;
    };
    if axes.iter().next().is_none() {
        return false;
    }

    // Multitouch touchpads and touchscreens advertise ABS_MT_POSITION_X / ABS_MT_POSITION_Y.
    if axes.contains(AbsoluteAxisType::ABS_MT_POSITION_X)
        || axes.contains(AbsoluteAxisType::ABS_MT_POSITION_Y)
    {
        return true;
    }

    let has_xy_or_stick = axes.contains(AbsoluteAxisType::ABS_X)
        || axes.contains(AbsoluteAxisType::ABS_Y)
        || axes.contains(AbsoluteAxisType::ABS_RX)
        || axes.contains(AbsoluteAxisType::ABS_RY)
        || axes.contains(AbsoluteAxisType::ABS_HAT0X)
        || axes.contains(AbsoluteAxisType::ABS_HAT0Y);

    if has_xy_or_stick {
        if let Some(keys) = keys {
            if keys.contains(Key::BTN_TOUCH)
                || keys.contains(Key::BTN_TOOL_FINGER)
                || keys.contains(Key::BTN_TOOL_PEN)
                || keys.contains(Key::BTN_STYLUS)
                || keys.contains(Key::BTN_SOUTH)
                || keys.contains(Key::BTN_TRIGGER)
                || keys.contains(Key::BTN_DPAD_UP)
            {
                return true;
            }
        }
    }

    false
}

fn inspect_device(path: &Path, device: &Device) -> DeviceInfo {
    let id = device.input_id();
    let name = device.name().unwrap_or("Unknown Device").to_string();
    let supported_keys = device.supported_keys();
    let supported_abs = device.supported_absolute_axes();
    let supports_keys = supported_keys.is_some_and(|keys| keys.iter().next().is_some());
    let supports_keyboard_keys = has_standard_keyboard_keys(supported_keys);
    let supports_relative = device
        .supported_relative_axes()
        .is_some_and(|axes| axes.iter().next().is_some());
    let supports_abs_pointer_or_gamepad =
        has_abs_pointer_or_gamepad_axes(supported_abs, supported_keys);

    DeviceInfo {
        path: path.to_path_buf(),
        name,
        vendor: id.vendor(),
        product: id.product(),
        supports_keys,
        supports_keyboard_keys,
        supports_relative,
        supports_abs_pointer_or_gamepad,
    }
}

#[allow(clippy::too_many_arguments)]
fn try_spawn_device_reader(
    path: PathBuf,
    include_devices: Vec<String>,
    exclude_devices: Vec<String>,
    grab_pointer_devices: bool,
    retry_delays: &'static [Duration],
    grabbed_paths: Arc<Mutex<HashSet<PathBuf>>>,
    raw_kill_switch: Arc<Mutex<KillSwitchDetector>>,
    event_tx: mpsc::UnboundedSender<InputEvent>,
    daemon_cancel: CancellationToken,
    ungrab_cancel: CancellationToken,
) -> Option<JoinHandle<()>> {
    // Reserve the path immediately so concurrent hotplug events don't double-open it while
    // we retry permissions or wait for idle keys.
    {
        let mut paths = grabbed_paths.lock();
        if paths.contains(&path) {
            return None;
        }
        paths.insert(path.clone());
    }

    Some(tokio::spawn(async move {
        let mut device = match open_with_permission_retry(
            || Device::open(&path),
            retry_delays,
            &ungrab_cancel,
        )
        .await
        {
            Ok(d) => d,
            Err(err) => {
                debug!(path = %path.display(), error = %err, "skipping unreadable evdev device");
                grabbed_paths.lock().remove(&path);
                return;
            }
        };

        let info = inspect_device(&path, &device);
        if !should_grab_device_with_options(
            &info,
            &include_devices,
            &exclude_devices,
            grab_pointer_devices,
        ) {
            debug!(
                path = %info.path.display(),
                name = %info.name,
                vendor = format_args!("{:#06x}", info.vendor),
                product = format_args!("{:#06x}", info.product),
                supports_keyboard_keys = info.supports_keyboard_keys,
                supports_relative = info.supports_relative,
                supports_abs_pointer_or_gamepad = info.supports_abs_pointer_or_gamepad,
                "filtered out evdev device"
            );
            grabbed_paths.lock().remove(&path);
            return;
        }

        // 1. Wait for all currently held keys on this device to be released (EVIOCGKEY)
        //    so we never split a press/release pair across EVIOCGRAB.
        let idle_result = wait_for_idle_keys(
            || match device.get_key_state() {
                Ok(keys) => keys.iter().map(|k| k.code()).collect(),
                Err(_) => Vec::new(),
            },
            IDLE_POLL_INTERVAL,
            IDLE_WAIT_TIMEOUT,
            &ungrab_cancel,
        )
        .await;

        match idle_result {
            IdleWaitOutcome::Idle => {
                debug!(path = %info.path.display(), name = %info.name, "device keys idle before grab");
            }
            IdleWaitOutcome::TimedOut(held) => {
                warn!(
                    path = %info.path.display(),
                    name = %info.name,
                    held_key_codes = ?held,
                    "timed out waiting for held keys to release before EVIOCGRAB; proceeding"
                );
            }
            IdleWaitOutcome::Cancelled => {
                grabbed_paths.lock().remove(&path);
                return;
            }
        }

        // 2. Exclusively grab the device.
        if let Err(err) = device.grab() {
            warn!(
                path = %info.path.display(),
                name = %info.name,
                error = %err,
                "failed to EVIOCGRAB device"
            );
            grabbed_paths.lock().remove(&path);
            return;
        }

        let stream = match device.into_event_stream() {
            Ok(s) => s,
            Err(err) => {
                warn!(
                    path = %info.path.display(),
                    name = %info.name,
                    error = %err,
                    "failed to create async evdev event stream"
                );
                grabbed_paths.lock().remove(&path);
                return;
            }
        };

        // RAII guard ensures EVIOCGRAB is ALWAYS released AND any keys held by this device
        // are emitted as synthetic key-up events on disconnect, task abort, or panic.
        let mut guard = UngrabGuard {
            stream,
            path: path.clone(),
            name: info.name.clone(),
            grabbed_paths,
            key_tracker: DeviceKeyTracker::new(),
            event_tx: event_tx.clone(),
            raw_kill_switch: Arc::clone(&raw_kill_switch),
            ungrab_cancel: ungrab_cancel.clone(),
        };

        // 3. Drain any stale pre-grab events sitting in the kernel ring buffer.
        let drained = drain_stale_events(&mut guard.stream).await;
        if drained > 0 {
            debug!(
                path = %guard.path.display(),
                name = %guard.name,
                drained,
                "drained stale queued evdev events after EVIOCGRAB"
            );
        }

        info!(
            path = %guard.path.display(),
            name = %guard.name,
            vendor = format_args!("{:#06x}", info.vendor),
            product = format_args!("{:#06x}", info.product),
            "grabbed input device"
        );

        // 4. Main event read loop: drain ALL available kernel events in a batch on every wakeup
        //    so fast typing bursts never fall behind or drop events.
        let mut batch: Vec<evdev::InputEvent> = Vec::with_capacity(64);
        'read_loop: loop {
            tokio::select! {
                _ = ungrab_cancel.cancelled() => {
                    break 'read_loop;
                }
                res = read_event_batch(&mut guard.stream, &mut batch) => {
                    match res {
                        Ok(()) => {
                            for raw_ev in batch.drain(..) {
                                // HARDCODED EMERGENCY KILL-SWITCH:
                                // Evaluated directly on raw evdev events BEFORE any config or engine logic.
                                // Never swallows individual component keys (LCtrl, Space, Esc) unless all
                                // keys in the chord are simultaneously held.
                                if raw_ev.event_type() == EventType::KEY {
                                    let triggered = raw_kill_switch
                                        .lock()
                                        .feed_raw_evdev(raw_ev.code(), raw_ev.value());
                                    if triggered {
                                        error!(
                                            "EMERGENCY KILL-SWITCH (LCtrl + Space + Esc) triggered in raw evdev loop — flushing virtual keys and releasing all grabs"
                                        );
                                        daemon_cancel.cancel();
                                        // Wait for daemon loop to flush virtual keys, then ungrab_cancel will fire.
                                        ungrab_cancel.cancelled().await;
                                        break 'read_loop;
                                    }
                                }

                                if let Some(normalized) = convert_evdev_event(raw_ev) {
                                    guard.key_tracker.record_event(normalized);
                                    if event_tx.send(normalized).is_err() {
                                        break 'read_loop;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            // ENODEV (19) is expected when a USB/Bluetooth device is unplugged.
                            if err.raw_os_error() == Some(19) {
                                info!(path = %guard.path.display(), name = %guard.name, "input device disconnected");
                            } else {
                                warn!(path = %guard.path.display(), name = %guard.name, error = %err, "evdev read error");
                            }
                            break 'read_loop;
                        }
                    }
                }
            }
        }
    }))
}

/// Wait until at least one `evdev` event is available, then non-blockingly drain all
/// remaining queued events from the kernel ring buffer in exact order (up to `MAX_READ_BATCH_EVENTS`).
async fn read_event_batch(
    stream: &mut evdev::EventStream,
    batch: &mut Vec<evdev::InputEvent>,
) -> std::io::Result<()> {
    batch.clear();
    std::future::poll_fn(|cx| loop {
        match stream.poll_event(cx) {
            Poll::Ready(Ok(ev)) => {
                batch.push(ev);
                if batch.len() >= MAX_READ_BATCH_EVENTS {
                    return Poll::Ready(Ok(()));
                }
            }
            Poll::Ready(Err(err)) => {
                if batch.is_empty() {
                    return Poll::Ready(Err(err));
                }
                return Poll::Ready(Ok(()));
            }
            Poll::Pending => {
                if batch.is_empty() {
                    return Poll::Pending;
                }
                return Poll::Ready(Ok(()));
            }
        }
    })
    .await
}

async fn drain_stale_events(stream: &mut evdev::EventStream) -> usize {
    let mut drained = 0usize;
    while drained < MAX_STALE_DRAIN_EVENTS {
        match tokio::time::timeout(Duration::from_millis(5), stream.next_event()).await {
            Ok(Ok(_)) => drained += 1,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    drained
}

struct UngrabGuard {
    stream: evdev::EventStream,
    path: PathBuf,
    name: String,
    grabbed_paths: Arc<Mutex<HashSet<PathBuf>>>,
    key_tracker: DeviceKeyTracker,
    event_tx: mpsc::UnboundedSender<InputEvent>,
    raw_kill_switch: Arc<Mutex<KillSwitchDetector>>,
    ungrab_cancel: CancellationToken,
}

impl Drop for UngrabGuard {
    fn drop(&mut self) {
        if let Err(err) = self.stream.device_mut().ungrab() {
            debug!(
                path = %self.path.display(),
                error = %err,
                "ungrab on drop returned error (device may already be disconnected)"
            );
        } else {
            info!(path = %self.path.display(), name = %self.name, "released EVIOCGRAB");
        }
        self.grabbed_paths.lock().remove(&self.path);

        let release_events = self.key_tracker.drain_release_events();
        if !release_events.is_empty() {
            {
                let mut ks = self.raw_kill_switch.lock();
                for ev in &release_events {
                    match *ev {
                        InputEvent::Key {
                            code,
                            state: KeyState::Released,
                        } => {
                            ks.feed_raw_evdev(code.to_evdev_code(), 0);
                        }
                        InputEvent::Raw {
                            event_type,
                            code,
                            value: 0,
                        } if event_type == EventType::KEY.0 => {
                            ks.feed_raw_evdev(code, 0);
                        }
                        _ => {}
                    }
                }
            }

            if !self.ungrab_cancel.is_cancelled() {
                warn!(
                    path = %self.path.display(),
                    name = %self.name,
                    released_count = release_events.len().saturating_sub(1),
                    "device disconnected with keys still held — emitting synthetic key-up events"
                );
                for ev in release_events {
                    if self.event_tx.send(ev).is_err() {
                        break;
                    }
                }
            }
        }
    }
}

/// Convert a raw Linux `evdev::InputEvent` into a normalized [`InputEvent`], preserving
/// `EV_REL` (including horizontal/hi-res scroll), `EV_ABS`, `EV_MSC`, unmapped `EV_KEY`,
/// and `SYN_REPORT` frames without silently dropping events from grabbed devices.
pub fn convert_evdev_event(raw: evdev::InputEvent) -> Option<InputEvent> {
    match raw.event_type() {
        EventType::KEY => {
            if let (Some(code), Some(state)) = (
                KeyCode::from_evdev_code(raw.code()),
                KeyState::from_evdev_value(raw.value()),
            ) {
                Some(InputEvent::Key { code, state })
            } else {
                Some(InputEvent::Raw {
                    event_type: raw.event_type().0,
                    code: raw.code(),
                    value: raw.value(),
                })
            }
        }
        EventType::RELATIVE => {
            let axis = RelativeAxisType(raw.code());
            match axis {
                RelativeAxisType::REL_X => Some(InputEvent::MouseMove {
                    dx: raw.value(),
                    dy: 0,
                }),
                RelativeAxisType::REL_Y => Some(InputEvent::MouseMove {
                    dx: 0,
                    dy: raw.value(),
                }),
                RelativeAxisType::REL_WHEEL => Some(InputEvent::MouseWheel { delta: raw.value() }),
                RelativeAxisType::REL_HWHEEL => {
                    Some(InputEvent::MouseHWheel { delta: raw.value() })
                }
                _ => Some(InputEvent::Raw {
                    event_type: raw.event_type().0,
                    code: raw.code(),
                    value: raw.value(),
                }),
            }
        }
        EventType::ABSOLUTE | EventType::MISC => Some(InputEvent::Raw {
            event_type: raw.event_type().0,
            code: raw.code(),
            value: raw.value(),
        }),
        EventType::SYNCHRONIZATION => Some(InputEvent::Sync),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn wait_for_idle_keys_waits_until_keys_released() {
        let calls = AtomicUsize::new(0);
        let cancel = CancellationToken::new();

        let outcome = wait_for_idle_keys(
            || {
                let n = calls.fetch_add(1, Ordering::Relaxed);
                if n < 3 {
                    vec![KeyCode::Y.to_evdev_code()]
                } else {
                    Vec::new()
                }
            },
            Duration::from_millis(5),
            Duration::from_millis(200),
            &cancel,
        )
        .await;

        assert_eq!(outcome, IdleWaitOutcome::Idle);
        assert!(calls.load(Ordering::Relaxed) >= 4);
    }

    #[tokio::test]
    async fn wait_for_idle_keys_times_out_when_key_stays_stuck() {
        let cancel = CancellationToken::new();
        let outcome = wait_for_idle_keys(
            || vec![KeyCode::Y.to_evdev_code()],
            Duration::from_millis(5),
            Duration::from_millis(25),
            &cancel,
        )
        .await;

        assert_eq!(
            outcome,
            IdleWaitOutcome::TimedOut(vec![KeyCode::Y.to_evdev_code()])
        );
    }

    #[test]
    fn convert_evdev_preserves_hwheel_abs_msc_and_sync() {
        let hwheel =
            evdev::InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_HWHEEL.0, -1);
        assert_eq!(
            convert_evdev_event(hwheel),
            Some(InputEvent::MouseHWheel { delta: -1 })
        );

        let abs = evdev::InputEvent::new(EventType::ABSOLUTE, 0, 1234);
        assert_eq!(
            convert_evdev_event(abs),
            Some(InputEvent::Raw {
                event_type: EventType::ABSOLUTE.0,
                code: 0,
                value: 1234,
            })
        );

        let msc = evdev::InputEvent::new(EventType::MISC, 4, 0x7001c);
        assert_eq!(
            convert_evdev_event(msc),
            Some(InputEvent::Raw {
                event_type: EventType::MISC.0,
                code: 4,
                value: 0x7001c,
            })
        );

        let sync = evdev::InputEvent::new(EventType::SYNCHRONIZATION, 0, 0);
        assert_eq!(convert_evdev_event(sync), Some(InputEvent::Sync));
    }

    #[test]
    fn standard_keyboard_detection_requires_full_alpha_enter_and_space() {
        let mut kb_keys = evdev::AttributeSet::<Key>::new();
        for &k in REQUIRED_KEYBOARD_KEYS {
            kb_keys.insert(k);
        }
        assert!(has_standard_keyboard_keys(Some(&kb_keys)));

        // Missing KEY_SPACE -> not a standard keyboard.
        kb_keys.remove(Key::KEY_SPACE);
        assert!(!has_standard_keyboard_keys(Some(&kb_keys)));

        // Device with only KEY_ESC / KEY_ENTER (e.g. power button or remote) -> NOT a keyboard.
        let mut remote_keys = evdev::AttributeSet::<Key>::new();
        remote_keys.insert(Key::KEY_ESC);
        remote_keys.insert(Key::KEY_ENTER);
        assert!(!has_standard_keyboard_keys(Some(&remote_keys)));
        assert!(!has_standard_keyboard_keys(None));
    }

    #[test]
    fn abs_pointer_and_gamepad_detection_identifies_touchpads_tablets_and_gamepads() {
        // Multitouch touchpad (ABS_MT_POSITION_X/Y)
        let mut mt_axes = evdev::AttributeSet::<AbsoluteAxisType>::new();
        mt_axes.insert(AbsoluteAxisType::ABS_MT_POSITION_X);
        mt_axes.insert(AbsoluteAxisType::ABS_MT_POSITION_Y);
        assert!(has_abs_pointer_or_gamepad_axes(Some(&mt_axes), None));

        // Touchscreen / drawing tablet (ABS_X + ABS_Y + BTN_TOUCH)
        let mut touch_axes = evdev::AttributeSet::<AbsoluteAxisType>::new();
        touch_axes.insert(AbsoluteAxisType::ABS_X);
        touch_axes.insert(AbsoluteAxisType::ABS_Y);
        let mut touch_keys = evdev::AttributeSet::<Key>::new();
        touch_keys.insert(Key::BTN_TOUCH);
        assert!(has_abs_pointer_or_gamepad_axes(
            Some(&touch_axes),
            Some(&touch_keys)
        ));

        // Gamepad (ABS_X + ABS_Y + BTN_SOUTH / BTN_GAMEPAD)
        let mut pad_keys = evdev::AttributeSet::<Key>::new();
        pad_keys.insert(Key::BTN_SOUTH);
        assert!(has_abs_pointer_or_gamepad_axes(
            Some(&touch_axes),
            Some(&pad_keys)
        ));

        // Keyboard with no EV_ABS axes -> false
        let mut kb_keys = evdev::AttributeSet::<Key>::new();
        for &k in REQUIRED_KEYBOARD_KEYS {
            kb_keys.insert(k);
        }
        assert!(!has_abs_pointer_or_gamepad_axes(None, Some(&kb_keys)));

        // Keyboard with unrelated EV_ABS (e.g. volume knob ABS_VOLUME) and no touch/gamepad buttons -> false
        let mut vol_axes = evdev::AttributeSet::<AbsoluteAxisType>::new();
        vol_axes.insert(AbsoluteAxisType::ABS_VOLUME);
        assert!(!has_abs_pointer_or_gamepad_axes(
            Some(&vol_axes),
            Some(&kb_keys)
        ));
    }

    #[test]
    fn device_key_tracker_releases_held_keys_and_clears_hotkey_pressed_state() {
        use waykey_core::{CompiledConfig, EngineOutput, StateMachine};

        let cfg = CompiledConfig::from_toml_str(
            r#"
[[hotkeys]]
keys = ["LAlt", "1"]
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
        )
        .unwrap();
        let mut sm = StateMachine::new(cfg);
        let mut tracker = DeviceKeyTracker::new();
        let now = Instant::now();

        // Simulate holding LAlt, tapping A, and holding LShift + an unmapped raw key on one device.
        let incoming = [
            InputEvent::key_down(KeyCode::LAlt),
            InputEvent::key_down(KeyCode::A),
            InputEvent::key_up(KeyCode::A),
            InputEvent::key_down(KeyCode::LShift),
            InputEvent::Raw {
                event_type: EventType::KEY.0,
                code: 240,
                value: 1,
            },
        ];
        for ev in incoming {
            tracker.record_event(ev);
            let _ = sm.process_event(ev, now);
        }

        // Device disconnects unexpectedly: drain synthetic release events.
        let releases = tracker.drain_release_events();
        assert!(tracker.is_empty());
        assert_eq!(
            releases,
            vec![
                InputEvent::key_up(KeyCode::LShift),
                InputEvent::key_up(KeyCode::LAlt),
                InputEvent::Raw {
                    event_type: EventType::KEY.0,
                    code: 240,
                    value: 0,
                },
                InputEvent::Sync,
            ]
        );

        // Feed synthetic release events into StateMachine -> releases virtual keys and clears hotkey state.
        let mut emitted_on_disconnect = Vec::new();
        for ev in releases {
            if let EngineOutput::Actions { emit, .. } = sm.process_event(ev, now) {
                emitted_on_disconnect.extend(emit);
            }
        }
        assert!(emitted_on_disconnect.contains(&InputEvent::key_up(KeyCode::LAlt)));
        assert!(emitted_on_disconnect.contains(&InputEvent::key_up(KeyCode::LShift)));

        // Pressing Num1 on another keyboard afterwards must NOT fire LAlt+1 because LAlt was cleared.
        assert_eq!(
            sm.process_event(InputEvent::key_down(KeyCode::Num1), now),
            EngineOutput::Actions {
                emit: vec![InputEvent::key_down(KeyCode::Num1)],
                macros: vec![],
                lua_calls: vec![],
                hotstrings: vec![],
            }
        );
    }

    #[tokio::test]
    async fn open_with_permission_retry_succeeds_after_udev_permission_race() {
        let attempts = AtomicUsize::new(0);
        let cancel = CancellationToken::new();
        let delays = &[
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(5),
        ];

        let result = open_with_permission_retry(
            || {
                let n = attempts.fetch_add(1, Ordering::Relaxed);
                if n < 3 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "udev still applying permissions",
                    ))
                } else {
                    Ok("opened-device")
                }
            },
            delays,
            &cancel,
        )
        .await;

        assert_eq!(result.unwrap(), "opened-device");
        assert_eq!(attempts.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn open_with_permission_retry_does_not_retry_non_permission_errors() {
        let attempts = AtomicUsize::new(0);
        let cancel = CancellationToken::new();
        let delays = &[Duration::from_millis(5), Duration::from_millis(5)];

        let err = open_with_permission_retry::<(), _>(
            || {
                attempts.fetch_add(1, Ordering::Relaxed);
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "device vanished",
                ))
            },
            delays,
            &cancel,
        )
        .await
        .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn open_with_permission_retry_returns_permission_denied_when_exhausted() {
        let attempts = AtomicUsize::new(0);
        let cancel = CancellationToken::new();
        let delays = &[Duration::from_millis(2), Duration::from_millis(2)];

        let err = open_with_permission_retry::<(), _>(
            || {
                attempts.fetch_add(1, Ordering::Relaxed);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "still denied",
                ))
            },
            delays,
            &cancel,
        )
        .await
        .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
    }
}
