use evdev::{Device, EventType, Key, RelativeAxisType};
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

            // Initial scan of existing /dev/input/event* devices.
            for path in scan_event_devices(Path::new(DEV_INPUT_DIR)) {
                if let Some(handle) = try_spawn_device_reader(
                    path,
                    &include_devices,
                    &exclude_devices,
                    grab_pointer_devices,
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
                        // Give udev a brief moment to finish setting permissions on newly created nodes.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if ungrab_cancel.is_cancelled() || daemon_cancel.is_cancelled() {
                            break;
                        }

                        // Prune completed device tasks (e.g. previously unplugged devices).
                        device_tasks.retain(|h| !h.is_finished());

                        if let Some(handle) = try_spawn_device_reader(
                            path,
                            &include_devices,
                            &exclude_devices,
                            grab_pointer_devices,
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

fn inspect_device(path: &Path, device: &Device) -> DeviceInfo {
    let id = device.input_id();
    let name = device.name().unwrap_or("Unknown Device").to_string();
    let supported_keys = device.supported_keys();
    let supports_keys = supported_keys.is_some_and(|keys| keys.iter().next().is_some());
    let supports_keyboard_keys = supported_keys.is_some_and(|keys| {
        keys.contains(Key::KEY_A)
            || keys.contains(Key::KEY_ENTER)
            || keys.contains(Key::KEY_ESC)
            || keys.contains(Key::KEY_SPACE)
    });
    let supports_relative = device
        .supported_relative_axes()
        .is_some_and(|axes| axes.iter().next().is_some());

    DeviceInfo {
        path: path.to_path_buf(),
        name,
        vendor: id.vendor(),
        product: id.product(),
        supports_keys,
        supports_keyboard_keys,
        supports_relative,
    }
}

#[allow(clippy::too_many_arguments)]
fn try_spawn_device_reader(
    path: PathBuf,
    include_devices: &[String],
    exclude_devices: &[String],
    grab_pointer_devices: bool,
    grabbed_paths: Arc<Mutex<HashSet<PathBuf>>>,
    raw_kill_switch: Arc<Mutex<KillSwitchDetector>>,
    event_tx: mpsc::UnboundedSender<InputEvent>,
    daemon_cancel: CancellationToken,
    ungrab_cancel: CancellationToken,
) -> Option<JoinHandle<()>> {
    if grabbed_paths.lock().contains(&path) {
        return None;
    }

    let mut device = match Device::open(&path) {
        Ok(d) => d,
        Err(err) => {
            debug!(path = %path.display(), error = %err, "skipping unreadable evdev device");
            return None;
        }
    };

    let info = inspect_device(&path, &device);
    if !should_grab_device_with_options(
        &info,
        include_devices,
        exclude_devices,
        grab_pointer_devices,
    ) {
        debug!(
            path = %info.path.display(),
            name = %info.name,
            vendor = format_args!("{:#06x}", info.vendor),
            product = format_args!("{:#06x}", info.product),
            supports_keyboard_keys = info.supports_keyboard_keys,
            supports_relative = info.supports_relative,
            "filtered out evdev device"
        );
        return None;
    }

    // Reserve the path immediately so concurrent hotplug events don't double-open it while
    // we wait for idle keys.
    grabbed_paths.lock().insert(path.clone());

    Some(tokio::spawn(async move {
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

        // RAII guard ensures EVIOCGRAB is ALWAYS released on normal exit, kill-switch,
        // task abort, or panic.
        let mut guard = UngrabGuard {
            stream,
            path: path.clone(),
            name: info.name.clone(),
            grabbed_paths,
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
        let hwheel = evdev::InputEvent::new(
            EventType::RELATIVE,
            RelativeAxisType::REL_HWHEEL.0,
            -1,
        );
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
}
