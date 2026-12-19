use crate::ipc_server::ControlMessage;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use waykey_core::config::{CompiledLuaCall, CompiledMacroAction};
use waykey_core::engine::{play_hotstring_expansion_with_layout, play_macro_with_layout};
use waykey_core::{
    ActiveWindow, ClipboardBackend, CompiledConfig, DaemonStatus, EngineOutput, HotstringExpansion,
    InjectMode, InputEvent, InputSink, InputSource, IpcRequest, IpcResponse, KeyInspectEvent,
    KeyboardLayout, LuaContext, LuaRuntime, SerializedInputSink, SharedActiveWindow, StateMachine,
    XkbTracker,
};

/// Exit reason returned by [`run_daemon_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonExit {
    KillSwitch,
    Cancelled,
    InputClosed,
}

/// Optional control/telemetry handles wired into [`run_daemon_loop`].
pub struct DaemonRuntimeHandles {
    pub config_path: Option<PathBuf>,
    pub window_backend_name: String,
    pub window_change_rx: Option<mpsc::UnboundedReceiver<ActiveWindow>>,
    pub layout_change_rx: Option<mpsc::UnboundedReceiver<KeyboardLayout>>,
    pub control_rx: Option<mpsc::UnboundedReceiver<ControlMessage>>,
    pub inspect_tx: Option<broadcast::Sender<KeyInspectEvent>>,
    pub paused_tx: Option<watch::Sender<bool>>,
}

impl Default for DaemonRuntimeHandles {
    fn default() -> Self {
        Self {
            config_path: None,
            window_backend_name: "fallback".to_string(),
            window_change_rx: None,
            layout_change_rx: None,
            control_rx: None,
            inspect_tx: None,
            paused_tx: None,
        }
    }
}

/// Unit of synthetic input work executed strictly one-at-a-time by the serialized injection worker.
enum SyntheticJob {
    Macro {
        actions: Vec<CompiledMacroAction>,
        active_window: ActiveWindow,
        default_inject_mode: InjectMode,
        is_us_qwerty: bool,
    },
    Lua {
        call: CompiledLuaCall,
        default_inject_mode: InjectMode,
    },
    Hotstring {
        expansion: HotstringExpansion,
        active_window: ActiveWindow,
        is_us_qwerty: bool,
    },
}

/// Core async event loop connecting any [`InputSource`] to any [`InputSink`] through [`StateMachine`].
///
/// Works identically with real `evdev`/`uinput`/`wl-copy`/compositor backends and in-memory mocks.
pub async fn run_daemon_loop<S>(
    source: &mut S,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: SharedActiveWindow,
    config: CompiledConfig,
    mut handles: DaemonRuntimeHandles,
    cancel: CancellationToken,
) -> DaemonExit
where
    S: InputSource + ?Sized,
{
    let mut default_inject_mode = config.default_hotstring_mode;
    let mut remaps_count = config.remaps.len();
    let mut hotstrings_count = config.hotstrings.len();
    let mut hotkeys_count = config.hotkeys.len();

    let mut inspect_xkb =
        XkbTracker::new(config.xkb_layout.as_deref(), config.xkb_variant.as_deref());

    let mut engine = StateMachine::new(config);
    engine.set_active_window(active_window.read().clone());
    let task_cancel = cancel.child_token();

    // Wrap the underlying uinput/mock sink in a single-writer serialized async queue so
    // physical passthrough and synthetic injections never interleave on the wire.
    let serialized_sink = Arc::new(SerializedInputSink::new(Arc::clone(&sink)));
    let sink_handle: Arc<dyn InputSink> = serialized_sink.clone();

    // Route ALL synthetic injections (hotstrings, macros, Lua actions) through a single
    // serialized FIFO worker task so concurrent expansions cannot interleave with each other.
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<SyntheticJob>();
    let mut bg_tasks: JoinSet<()> = JoinSet::new();
    {
        let worker_sink = Arc::clone(&sink_handle);
        let worker_clip = Arc::clone(&clipboard);
        let worker_win = Arc::clone(&active_window);
        let worker_cancel = task_cancel.clone();
        bg_tasks.spawn(async move {
            while let Some(job) = job_rx.recv().await {
                if worker_cancel.is_cancelled() {
                    break;
                }
                match job {
                    SyntheticJob::Macro {
                        actions,
                        active_window,
                        default_inject_mode,
                        is_us_qwerty,
                    } => {
                        if let Err(err) = play_macro_with_layout(
                            actions,
                            Arc::clone(&worker_sink),
                            Arc::clone(&worker_clip),
                            active_window,
                            default_inject_mode,
                            is_us_qwerty,
                            worker_cancel.clone(),
                        )
                        .await
                        {
                            warn!(error = %err, "macro playback failed");
                        }
                    }
                    SyntheticJob::Lua {
                        call,
                        default_inject_mode,
                    } => {
                        let ctx = LuaContext {
                            sink: Arc::clone(&worker_sink),
                            clipboard: Arc::clone(&worker_clip),
                            active_window: Arc::clone(&worker_win),
                            default_inject_mode,
                            cancel: worker_cancel.clone(),
                        };
                        if let Err(err) =
                            LuaRuntime::execute_file(&call.path, &call.func, ctx).await
                        {
                            warn!(
                                path = %call.path.display(),
                                func = %call.func,
                                error = %err,
                                "Lua hotkey script execution failed"
                            );
                        }
                    }
                    SyntheticJob::Hotstring {
                        expansion,
                        active_window,
                        is_us_qwerty,
                    } => {
                        if let Err(err) = play_hotstring_expansion_with_layout(
                            expansion,
                            Arc::clone(&worker_sink),
                            Arc::clone(&worker_clip),
                            active_window,
                            is_us_qwerty,
                            worker_cancel.clone(),
                        )
                        .await
                        {
                            warn!(error = %err, "hotstring expansion failed");
                        }
                    }
                }
            }
        });
    }

    let exit_reason = loop {
        let next_deadline = engine.next_deadline();

        tokio::select! {
            _ = cancel.cancelled() => {
                break DaemonExit::Cancelled;
            }
            Some(win) = recv_opt(&mut handles.window_change_rx) => {
                engine.set_active_window(win);
            }
            Some(layout) = recv_opt(&mut handles.layout_change_rx) => {
                engine.set_keyboard_layout(&layout.layout, &layout.variant);
                inspect_xkb.set_layout(&layout.layout, &layout.variant);
            }
            Some(ctrl) = recv_opt(&mut handles.control_rx) => {
                let response = match ctrl.request {
                    IpcRequest::Status => IpcResponse::Status {
                        data: DaemonStatus {
                            running: true,
                            paused: engine.is_paused(),
                            config_path: handles
                                .config_path
                                .as_ref()
                                .map(|p| p.display().to_string()),
                            window_backend: handles.window_backend_name.clone(),
                            active_window: active_window.read().clone(),
                            remaps_count,
                            hotstrings_count,
                            hotkeys_count,
                        },
                    },
                    IpcRequest::Pause => {
                        engine.set_paused(true);
                        if let Some(tx) = &handles.paused_tx {
                            let _ = tx.send(true);
                        }
                        info!("daemon paused via IPC");
                        IpcResponse::Ok {
                            message: "WayKey paused".to_string(),
                        }
                    }
                    IpcRequest::Resume => {
                        engine.set_paused(false);
                        if let Some(tx) = &handles.paused_tx {
                            let _ = tx.send(false);
                        }
                        info!("daemon resumed via IPC");
                        IpcResponse::Ok {
                            message: "WayKey resumed".to_string(),
                        }
                    }
                    IpcRequest::Reload => match &handles.config_path {
                        Some(path) => match CompiledConfig::from_file(path) {
                            Ok(new_cfg) => {
                                // Validate all referenced Lua scripts before swapping live config.
                                let lua_err = new_cfg.hotkeys.iter().find_map(|hk| {
                                    hk.lua.as_ref().and_then(|l| {
                                        LuaRuntime::validate_file(&l.path, &l.func).err()
                                    })
                                });
                                if let Some(err) = lua_err {
                                    IpcResponse::Error {
                                        message: format!("reload rejected (invalid Lua script): {err}"),
                                    }
                                } else {
                                    default_inject_mode = new_cfg.default_hotstring_mode;
                                    remaps_count = new_cfg.remaps.len();
                                    hotstrings_count = new_cfg.hotstrings.len();
                                    hotkeys_count = new_cfg.hotkeys.len();
                                    inspect_xkb = XkbTracker::new(
                                        new_cfg.xkb_layout.as_deref(),
                                        new_cfg.xkb_variant.as_deref(),
                                    );
                                    engine.reload_config(new_cfg);
                                    info!(path = %path.display(), "configuration reloaded via IPC");
                                    IpcResponse::Ok {
                                        message: format!(
                                            "Reloaded {} (remaps={}, hotstrings={}, hotkeys={})",
                                            path.display(),
                                            remaps_count,
                                            hotstrings_count,
                                            hotkeys_count
                                        ),
                                    }
                                }
                            }
                            Err(err) => IpcResponse::Error {
                                message: format!("reload failed: {err}"),
                            },
                        },
                        None => IpcResponse::Error {
                            message: "cannot reload: daemon was started without --config".to_string(),
                        },
                    },
                    IpcRequest::InspectKeys => IpcResponse::Error {
                        message: "inspect_keys must be handled as a streaming IPC request".to_string(),
                    },
                };
                let _ = ctrl.reply.send(response);
            }
            _ = sleep_opt(next_deadline) => {
                let outcome = engine.poll_timeouts(Instant::now());
                if dispatch_outcome(
                    outcome,
                    &sink_handle,
                    &active_window,
                    default_inject_mode,
                    engine.is_us_qwerty(),
                    &cancel,
                    &job_tx,
                ) {
                    break DaemonExit::KillSwitch;
                }
            }
            maybe_ev = source.next_event() => {
                let Some(first_ev) = maybe_ev else {
                    break DaemonExit::InputClosed;
                };

                // Drain the received event plus any additional queued events in exact order
                // before returning to `tokio::select!` so fast typing bursts never stall.
                let mut current = Some(first_ev);
                let mut processed = 0usize;
                let mut kill_triggered = false;
                while let Some(ev) = current {
                    // Publish live key inspection events if any `waykeyctl inspect-keys` client is connected.
                    if let Some(insp_tx) = &handles.inspect_tx {
                        if insp_tx.receiver_count() > 0 {
                            if let InputEvent::Key { code, state } = ev {
                                let utf8 = inspect_xkb.feed_key(code, state);
                                let _ = insp_tx.send(KeyInspectEvent {
                                    key: code.to_string(),
                                    state: format!("{state:?}"),
                                    evdev_code: code.to_evdev_code(),
                                    utf8,
                                });
                            }
                        }
                    }

                    let outcome = engine.process_event(ev, Instant::now());
                    if dispatch_outcome(
                        outcome,
                        &sink_handle,
                        &active_window,
                        default_inject_mode,
                        engine.is_us_qwerty(),
                        &cancel,
                        &job_tx,
                    ) {
                        kill_triggered = true;
                        break;
                    }

                    processed += 1;
                    if processed >= 256 {
                        break;
                    }
                    current = source.try_next_event();
                }

                if kill_triggered {
                    break DaemonExit::KillSwitch;
                }
            }
        }
    };

    // Stop accepting new synthetic jobs, cancel and drain the serialized injection worker
    // BEFORE flushing the serialized sink and releasing stuck virtual keys.
    drop(job_tx);
    task_cancel.cancel();
    bg_tasks.abort_all();
    while bg_tasks.join_next().await.is_some() {}

    serialized_sink.shutdown().await;

    if let Err(err) = sink.release_all_keys() {
        warn!(error = %err, "failed to release virtual keys during shutdown");
    }

    exit_reason
}

async fn recv_opt<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(inner) => inner.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

/// Returns `true` if `KillSwitchTriggered` was received.
#[allow(clippy::too_many_arguments)]
fn dispatch_outcome(
    outcome: EngineOutput,
    sink: &Arc<dyn InputSink>,
    active_window: &SharedActiveWindow,
    default_inject_mode: InjectMode,
    is_us_qwerty: bool,
    cancel: &CancellationToken,
    job_tx: &mpsc::UnboundedSender<SyntheticJob>,
) -> bool {
    match outcome {
        EngineOutput::KillSwitchTriggered => {
            error!("emergency kill-switch triggered in state machine — shutting down");
            cancel.cancel();
            true
        }
        EngineOutput::Actions {
            emit,
            macros,
            lua_calls,
            hotstrings,
        } => {
            if !emit.is_empty() {
                if let Err(err) = sink.emit_batch(&emit) {
                    warn!(error = %err, "failed to emit events to virtual sink");
                }
            }

            let effective_lua_mode = if is_us_qwerty {
                default_inject_mode
            } else {
                InjectMode::Clipboard
            };

            for actions in macros {
                let _ = job_tx.send(SyntheticJob::Macro {
                    actions,
                    active_window: active_window.read().clone(),
                    default_inject_mode,
                    is_us_qwerty,
                });
            }

            for call in lua_calls {
                let _ = job_tx.send(SyntheticJob::Lua {
                    call,
                    default_inject_mode: effective_lua_mode,
                });
            }

            for expansion in hotstrings {
                let _ = job_tx.send(SyntheticJob::Hotstring {
                    expansion,
                    active_window: active_window.read().clone(),
                    is_us_qwerty,
                });
            }

            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_server::run_ipc_server;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use waykey_core::{
        shared_active_window, ActiveWindow, ActiveWindowProvider, ClipboardOp, InputEvent, KeyCode,
        MockClipboard, MockInputSink, MockInputSource, MockWindowProvider,
    };

    #[tokio::test]
    async fn daemon_loop_kill_switch_exits_and_releases_stuck_keys() {
        let mut source = MockInputSource::from_events([
            InputEvent::key_down(KeyCode::LShift),
            InputEvent::key_down(KeyCode::LCtrl),
            InputEvent::key_down(KeyCode::Space),
            InputEvent::key_down(KeyCode::Esc),
        ]);
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::default());
        let cancel = CancellationToken::new();

        let exit = run_daemon_loop(
            &mut source,
            sink.clone(),
            clipboard,
            active_window,
            CompiledConfig::default(),
            DaemonRuntimeHandles::default(),
            cancel.clone(),
        )
        .await;

        assert_eq!(exit, DaemonExit::KillSwitch);
        assert!(cancel.is_cancelled());
        assert!(
            sink.pressed_keys().is_empty(),
            "all depressed virtual keys must be released on kill-switch exit"
        );
    }

    #[tokio::test]
    async fn daemon_loop_plays_remap_and_macro_end_to_end() {
        let cfg = CompiledConfig::from_toml_str(
            r#"
[[remaps]]
from = "CapsLock"
to = "Esc"

[[hotkeys]]
keys = ["LAlt", "1"]
actions = [
  { type = "send_keys", keys = ["A"] },
]
"#,
        )
        .unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::default());
        let cancel = CancellationToken::new();

        feeder
            .send(InputEvent::key_down(KeyCode::CapsLock))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::CapsLock)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();

        let task_sink = sink.clone();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                clipboard,
                active_window,
                cfg,
                DaemonRuntimeHandles::default(),
                task_cancel,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(feeder);

        let exit = handle.await.unwrap();
        assert_eq!(exit, DaemonExit::InputClosed);

        let events = sink.events();
        assert!(events.contains(&InputEvent::key_down(KeyCode::Esc)));
        assert!(events.contains(&InputEvent::key_up(KeyCode::Esc)));
        assert!(events.contains(&InputEvent::key_down(KeyCode::A)));
        assert!(events.contains(&InputEvent::key_up(KeyCode::A)));
        assert!(!events.contains(&InputEvent::key_down(KeyCode::Num1)));
    }

    #[tokio::test]
    async fn daemon_loop_expands_unicode_hotstring_via_terminal_clipboard() {
        let cfg = CompiledConfig::from_toml_str(
            r#"
[[hotstrings]]
trigger = ":shrug"
replace = "¯\\_(ツ)_/¯"
immediate = true
"#,
        )
        .unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::new(Some("original clip")));
        let active_window = shared_active_window(ActiveWindow::with_defaults("kitty", "bash"));
        let cancel = CancellationToken::new();

        feeder.send(InputEvent::key_down(KeyCode::LShift)).unwrap();
        feeder
            .send(InputEvent::key_down(KeyCode::Semicolon))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Semicolon)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LShift)).unwrap();
        for k in [KeyCode::S, KeyCode::H, KeyCode::R, KeyCode::U, KeyCode::G] {
            feeder.send(InputEvent::key_down(k)).unwrap();
            feeder.send(InputEvent::key_up(k)).unwrap();
        }

        let task_sink = sink.clone();
        let task_clip = clipboard.clone();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                task_clip,
                active_window,
                cfg,
                DaemonRuntimeHandles::default(),
                task_cancel,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(feeder);

        let exit = handle.await.unwrap();
        assert_eq!(exit, DaemonExit::InputClosed);

        let events = sink.events();
        let backspace_downs = events
            .iter()
            .filter(|e| **e == InputEvent::key_down(KeyCode::Backspace))
            .count();
        assert_eq!(backspace_downs, 6);
        assert!(events.contains(&InputEvent::key_down(KeyCode::LCtrl)));
        assert!(events.contains(&InputEvent::key_down(KeyCode::LShift)));
        assert!(events.contains(&InputEvent::key_down(KeyCode::V)));

        assert_eq!(
            clipboard.ops(),
            vec![
                ClipboardOp::Get,
                ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
                ClipboardOp::Set("original clip".to_string()),
            ]
        );
        assert_eq!(clipboard.current().as_deref(), Some("original clip"));
    }

    #[tokio::test]
    async fn daemon_per_app_hotkey_and_ipc_status_pause_resume() {
        let cfg = CompiledConfig::from_toml_str(
            r#"
[[hotkeys]]
keys = ["LAlt", "1"]
app_id = "firefox"
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
        )
        .unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::default());
        let (win_handle, win_provider) = MockWindowProvider::channel();
        let (win_change_tx, win_change_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (inspect_tx, _) = broadcast::channel(32);
        let cancel = CancellationToken::new();

        // Spawn MockWindowProvider
        let wp_state = Arc::clone(&active_window);
        let wp_terms = cfg.terminal_app_ids.clone();
        let wp_cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = win_provider
                .run(wp_state, wp_terms, Some(win_change_tx), wp_cancel)
                .await;
        });

        // Spawn IPC server on a unique temp socket
        let sock_path = std::env::temp_dir().join(format!(
            "waykey-test-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let ipc_sock = sock_path.clone();
        let ipc_cancel = cancel.clone();
        let ipc_inspect = inspect_tx.clone();
        tokio::spawn(async move {
            let _ = run_ipc_server(ipc_sock, ctrl_tx, ipc_inspect, ipc_cancel).await;
        });

        let handles = DaemonRuntimeHandles {
            config_path: None,
            window_backend_name: "mock".to_string(),
            window_change_rx: Some(win_change_rx),
            layout_change_rx: None,
            control_rx: Some(ctrl_rx),
            inspect_tx: Some(inspect_tx),
            paused_tx: None,
        };

        let task_sink = sink.clone();
        let task_cancel = cancel.clone();
        let daemon_handle = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                clipboard,
                active_window,
                cfg,
                handles,
                task_cancel,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;

        // 1. Focus kitty -> LAlt+1 should pass through untouched (no F5).
        win_handle.set_window("kitty", "bash");
        tokio::time::sleep(Duration::from_millis(20)).await;
        feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sink.events().contains(&InputEvent::key_down(KeyCode::Num1)));
        assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::F5)));

        // 2. Focus firefox -> LAlt+1 should trigger F5 and suppress Num1.
        sink.clear();
        win_handle.set_window("firefox", "GitHub");
        tokio::time::sleep(Duration::from_millis(20)).await;
        feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(sink.events().contains(&InputEvent::key_down(KeyCode::F5)));
        assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::Num1)));

        // 3. Test IPC status -> pause -> status -> resume
        let resp = send_ipc(&sock_path, &IpcRequest::Status).await;
        match resp {
            IpcResponse::Status { data } => {
                assert!(data.running);
                assert!(!data.paused);
                assert_eq!(data.window_backend, "mock");
                assert_eq!(data.active_window.app_id, "firefox");
                assert_eq!(data.hotkeys_count, 1);
            }
            other => panic!("expected Status response, got {other:?}"),
        }

        assert!(matches!(
            send_ipc(&sock_path, &IpcRequest::Pause).await,
            IpcResponse::Ok { .. }
        ));
        if let IpcResponse::Status { data } = send_ipc(&sock_path, &IpcRequest::Status).await {
            assert!(data.paused);
        } else {
            panic!("expected Status");
        }
        assert!(matches!(
            send_ipc(&sock_path, &IpcRequest::Resume).await,
            IpcResponse::Ok { .. }
        ));

        cancel.cancel();
        let _ = daemon_handle.await;
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn daemon_ipc_reload_rejects_broken_toml_and_lua_keeping_previous_rules_active() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let cfg_path = std::env::temp_dir().join(format!("waykey-reload-test-{unique}.toml"));
        let bad_lua_path = std::env::temp_dir().join(format!("waykey-bad-lua-{unique}.lua"));
        let sock_path = std::env::temp_dir().join(format!("waykey-reload-test-{unique}.sock"));

        // Initial valid config: CapsLock -> Esc
        std::fs::write(
            &cfg_path,
            r#"
[[remaps]]
from = "CapsLock"
to = "Esc"
"#,
        )
        .unwrap();
        let initial_cfg = CompiledConfig::from_file(&cfg_path).unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::default());
        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let (inspect_tx, _) = broadcast::channel(16);
        let (paused_tx, mut paused_rx) = watch::channel(false);
        let cancel = CancellationToken::new();

        let ipc_sock = sock_path.clone();
        let ipc_cancel = cancel.clone();
        let ipc_inspect = inspect_tx.clone();
        tokio::spawn(async move {
            let _ = run_ipc_server(ipc_sock, ctrl_tx, ipc_inspect, ipc_cancel).await;
        });

        let handles = DaemonRuntimeHandles {
            config_path: Some(cfg_path.clone()),
            window_backend_name: "mock".to_string(),
            window_change_rx: None,
            layout_change_rx: None,
            control_rx: Some(ctrl_rx),
            inspect_tx: Some(inspect_tx),
            paused_tx: Some(paused_tx),
        };

        let task_sink = sink.clone();
        let task_cancel = cancel.clone();
        let daemon_handle = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                clipboard,
                active_window,
                initial_cfg,
                handles,
                task_cancel,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;

        // 1. Write broken TOML syntax -> reload must return Error and keep CapsLock -> Esc active.
        std::fs::write(&cfg_path, "[[remaps]]\nfrom = [invalid toml\n").unwrap();
        match send_ipc(&sock_path, &IpcRequest::Reload).await {
            IpcResponse::Error { message } => {
                assert!(
                    message.contains("reload failed"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected Error on broken TOML reload, got {other:?}"),
        }

        sink.clear();
        feeder
            .send(InputEvent::key_down(KeyCode::CapsLock))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::CapsLock)).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            sink.events().contains(&InputEvent::key_down(KeyCode::Esc)),
            "previous CapsLock -> Esc remap must remain active after broken TOML reload"
        );

        // 2. Write valid TOML referencing a broken Lua script -> reload must reject and keep CapsLock -> Esc.
        std::fs::write(&bad_lua_path, "function broken( !!! syntax error").unwrap();
        std::fs::write(
            &cfg_path,
            format!(
                r#"
[[remaps]]
from = "CapsLock"
to = "LCtrl"

[[hotkeys]]
keys = ["LAlt", "9"]
lua_file = "{}"
lua_func = "broken"
"#,
                bad_lua_path.display()
            ),
        )
        .unwrap();
        match send_ipc(&sock_path, &IpcRequest::Reload).await {
            IpcResponse::Error { message } => {
                assert!(
                    message.contains("invalid Lua script"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected Error on invalid Lua reload, got {other:?}"),
        }

        sink.clear();
        feeder
            .send(InputEvent::key_down(KeyCode::CapsLock))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::CapsLock)).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            sink.events().contains(&InputEvent::key_down(KeyCode::Esc)),
            "previous CapsLock -> Esc remap must remain active after invalid Lua reload"
        );
        assert!(!sink
            .events()
            .contains(&InputEvent::key_down(KeyCode::LCtrl)));

        // 3. Write valid updated TOML (CapsLock -> LCtrl) -> reload succeeds and swaps live.
        std::fs::write(
            &cfg_path,
            r#"
[[remaps]]
from = "CapsLock"
to = "LCtrl"
"#,
        )
        .unwrap();
        match send_ipc(&sock_path, &IpcRequest::Reload).await {
            IpcResponse::Ok { message } => {
                assert!(
                    message.contains("Reloaded"),
                    "unexpected ok message: {message}"
                );
            }
            other => panic!("expected Ok on valid reload, got {other:?}"),
        }

        sink.clear();
        feeder
            .send(InputEvent::key_down(KeyCode::CapsLock))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::CapsLock)).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sink
            .events()
            .contains(&InputEvent::key_down(KeyCode::LCtrl)));
        assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::Esc)));

        // 4. Verify Pause/Resume IPC updates the watch channel used by the tray.
        assert!(matches!(
            send_ipc(&sock_path, &IpcRequest::Pause).await,
            IpcResponse::Ok { .. }
        ));
        paused_rx.changed().await.unwrap();
        assert!(*paused_rx.borrow());

        assert!(matches!(
            send_ipc(&sock_path, &IpcRequest::Resume).await,
            IpcResponse::Ok { .. }
        ));
        paused_rx.changed().await.unwrap();
        assert!(!*paused_rx.borrow());

        cancel.cancel();
        let _ = daemon_handle.await;
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&bad_lua_path);
    }

    #[tokio::test]
    async fn daemon_serialized_injection_queue_prevents_macro_interleaving() {
        let cfg = CompiledConfig::from_toml_str(
            r#"
[[hotkeys]]
keys = ["LCtrl", "1"]
actions = [
  { type = "send_keys", keys = ["A"] },
  { type = "sleep_ms", ms = 35 },
  { type = "send_keys", keys = ["B"] },
]

[[hotkeys]]
keys = ["LCtrl", "2"]
actions = [
  { type = "send_keys", keys = ["C"] },
  { type = "send_keys", keys = ["D"] },
]
"#,
        )
        .unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::default());
        let cancel = CancellationToken::new();

        let task_sink = sink.clone();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                clipboard,
                active_window,
                cfg,
                DaemonRuntimeHandles::default(),
                task_cancel,
            )
            .await
        });

        // Fire Macro 1 (A, sleep 35ms, B) immediately followed by Macro 2 (C, D).
        feeder.send(InputEvent::key_down(KeyCode::LCtrl)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Num1)).unwrap();
        feeder.send(InputEvent::key_down(KeyCode::Num2)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Num2)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LCtrl)).unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(feeder);
        assert_eq!(handle.await.unwrap(), DaemonExit::InputClosed);

        let letter_downs: Vec<KeyCode> = sink
            .events()
            .into_iter()
            .filter_map(|ev| match ev {
                InputEvent::Key {
                    code,
                    state: waykey_core::KeyState::Pressed,
                } if matches!(code, KeyCode::A | KeyCode::B | KeyCode::C | KeyCode::D) => {
                    Some(code)
                }
                _ => None,
            })
            .collect();

        // Macro 1 (A, B) must finish completely before Macro 2 (C, D) starts — never A, C, D, B.
        assert_eq!(
            letter_downs,
            vec![KeyCode::A, KeyCode::B, KeyCode::C, KeyCode::D]
        );
    }

    #[tokio::test]
    async fn daemon_dynamic_layout_change_channel_updates_hotstring_keymap() {
        let cfg = CompiledConfig::from_toml_str(
            r#"
[[hotstrings]]
trigger = ":btw"
replace = "by the way"
immediate = false
"#,
        )
        .unwrap();

        let (feeder, mut source) = MockInputSource::channel();
        let (layout_tx, layout_rx) = mpsc::unbounded_channel();
        let sink = Arc::new(MockInputSink::new());
        let clipboard = Arc::new(MockClipboard::default());
        let active_window = shared_active_window(ActiveWindow::with_defaults("firefox", "Firefox"));
        let cancel = CancellationToken::new();

        let handles = DaemonRuntimeHandles {
            layout_change_rx: Some(layout_rx),
            ..Default::default()
        };

        let task_sink = sink.clone();
        let task_cancel = cancel.clone();
        let daemon = tokio::spawn(async move {
            run_daemon_loop(
                &mut source,
                task_sink,
                clipboard,
                active_window,
                cfg,
                handles,
                task_cancel,
            )
            .await
        });

        // Switch to Bulgarian Cyrillic layout via the layout change channel.
        layout_tx
            .send(KeyboardLayout::new("bg", "phonetic"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Type physical keys for ":btw " — must NOT trigger Backspace expansion.
        feeder.send(InputEvent::key_down(KeyCode::LShift)).unwrap();
        feeder
            .send(InputEvent::key_down(KeyCode::Semicolon))
            .unwrap();
        feeder.send(InputEvent::key_up(KeyCode::Semicolon)).unwrap();
        feeder.send(InputEvent::key_up(KeyCode::LShift)).unwrap();
        for k in [KeyCode::B, KeyCode::T, KeyCode::W, KeyCode::Space] {
            feeder.send(InputEvent::key_down(k)).unwrap();
            feeder.send(InputEvent::key_up(k)).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !sink
                .events()
                .contains(&InputEvent::key_down(KeyCode::Backspace)),
            "Cyrillic layout must not trigger Latin :btw hotstring"
        );

        cancel.cancel();
        let _ = daemon.await;
    }

    async fn send_ipc(sock_path: &PathBuf, req: &IpcRequest) -> IpcResponse {
        let mut stream = UnixStream::connect(sock_path).await.unwrap();
        let mut line = serde_json::to_string(req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        serde_json::from_str(resp_line.trim()).unwrap()
    }
}
