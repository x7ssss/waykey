use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use waykey_core::{
    is_virtual_waykey_device, shared_active_window, should_grab_device, ActiveWindow,
    ActiveWindowProvider, ClipboardOp, CompiledConfig, DeviceInfo, InputEvent, IpcRequest,
    IpcResponse, KeyCode, KeyState, MockClipboard, MockInputFeeder, MockInputSink, MockInputSource,
    MockWindowProvider, VIRTUAL_DEVICE_NAME, VIRTUAL_PRODUCT_ID, VIRTUAL_VENDOR_ID,
};
use waykeyd::daemon::{run_daemon_loop, DaemonExit, DaemonRuntimeHandles};
use waykeyd::ipc_server::run_ipc_server;
use waykeyd::window_backends::hyprland::HyprlandWindowProvider;
use waykeyd::window_backends::kde::ActiveWindowReceiver;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_temp_path(prefix: &str, ext: &str) -> PathBuf {
    let n = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{prefix}-{}-{n}.{ext}", std::process::id()))
}

fn tap(feeder: &MockInputFeeder, code: KeyCode) {
    feeder.send(InputEvent::key_down(code)).unwrap();
    feeder.send(InputEvent::key_up(code)).unwrap();
}

fn tap_shifted(feeder: &MockInputFeeder, code: KeyCode) {
    feeder.send(InputEvent::key_down(KeyCode::LShift)).unwrap();
    tap(feeder, code);
    feeder.send(InputEvent::key_up(KeyCode::LShift)).unwrap();
}

fn pressed_keys_sequence(events: &[InputEvent]) -> Vec<KeyCode> {
    events
        .iter()
        .filter_map(|ev| match *ev {
            InputEvent::Key {
                code,
                state: KeyState::Pressed,
            } => Some(code),
            _ => None,
        })
        .collect()
}

async fn send_ipc(socket_path: &Path, req: &IpcRequest) -> IpcResponse {
    let mut stream = UnixStream::connect(socket_path).await.unwrap();
    let mut payload = serde_json::to_string(req).unwrap();
    payload.push('\n');
    stream.write_all(payload.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

// ---------------------------------------------------------------------------
// 1. Basic Key Remap + Chorded Hotkey + Timed Macro Playback
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_remap_chorded_hotkey_and_timed_macro_playback() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[remaps]]
from = "CapsLock"
to = "Esc"

[[hotkeys]]
keys = ["LAlt", "1"]
actions = [
  { type = "send_keys", keys = ["LCtrl", "L"] },
  { type = "sleep_ms", ms = 15 },
  { type = "mouse_move", dx = 25, dy = -10 },
  { type = "mouse_click", button = "left" },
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

    // Simple 1:1 remap
    tap(&feeder, KeyCode::CapsLock);

    // Chorded hotkey LAlt + 1 -> timed key + mouse macro
    feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
    tap(&feeder, KeyCode::Num1);
    feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();

    // Wait for timed macro (15ms sleep + margin)
    tokio::time::sleep(Duration::from_millis(80)).await;
    drop(feeder);

    assert_eq!(handle.await.unwrap(), DaemonExit::InputClosed);

    let events = sink.events();
    assert!(events.contains(&InputEvent::key_down(KeyCode::Esc)));
    assert!(events.contains(&InputEvent::key_up(KeyCode::Esc)));
    assert!(!events.contains(&InputEvent::key_down(KeyCode::Num1)));
    assert!(events.contains(&InputEvent::key_down(KeyCode::LCtrl)));
    assert!(events.contains(&InputEvent::key_down(KeyCode::L)));
    assert!(events.contains(&InputEvent::MouseMove { dx: 25, dy: -10 }));
    assert!(events.contains(&InputEvent::key_down(KeyCode::MouseLeft)));
    assert!(events.contains(&InputEvent::key_up(KeyCode::MouseLeft)));
    assert!(sink.pressed_keys().is_empty());
}

// ---------------------------------------------------------------------------
// 2. Virtual Device Self-Filtering (Zero Feedback Loop)
// ---------------------------------------------------------------------------

#[test]
fn e2e_virtual_device_self_filtering_prevents_feedback_loop() {
    let waykey_virtual = DeviceInfo {
        path: PathBuf::from("/dev/input/event99"),
        name: VIRTUAL_DEVICE_NAME.to_string(),
        vendor: VIRTUAL_VENDOR_ID,
        product: VIRTUAL_PRODUCT_ID,
        supports_keys: true,
        supports_keyboard_keys: true,
        supports_relative: true,
        supports_abs_pointer_or_gamepad: false,
    };
    let spoofed_name_only = DeviceInfo {
        path: PathBuf::from("/dev/input/event98"),
        name: "WayKey Virtual Keyboard".to_string(),
        vendor: 0x0001,
        product: 0x0001,
        supports_keys: true,
        supports_keyboard_keys: true,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: false,
    };
    let real_keyboard = DeviceInfo {
        path: PathBuf::from("/dev/input/event3"),
        name: "AT Translated Set 2 keyboard".to_string(),
        vendor: 0x0001,
        product: 0x0001,
        supports_keys: true,
        supports_keyboard_keys: true,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: false,
    };

    assert!(is_virtual_waykey_device(&waykey_virtual));
    assert!(!should_grab_device(&waykey_virtual, &[], &[]));
    assert!(!should_grab_device(
        &waykey_virtual,
        &[VIRTUAL_DEVICE_NAME.to_string()],
        &[]
    ));

    assert!(is_virtual_waykey_device(&spoofed_name_only));
    assert!(!should_grab_device(&spoofed_name_only, &[], &[]));

    assert!(!is_virtual_waykey_device(&real_keyboard));
    assert!(should_grab_device(&real_keyboard, &[], &[]));
}

// ---------------------------------------------------------------------------
// 3. Kill-Switch Firing Mid-Lua-Script & Mid-Macro
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_kill_switch_fires_mid_lua_script_and_releases_stuck_keys() {
    let script_path = unique_temp_path("waykey-long-lua", "lua");
    std::fs::write(
        &script_path,
        r#"
function hold_and_wait()
    waykey.key_down("LShift")
    waykey.sleep(10000)
    waykey.key_up("LShift")
end
"#,
    )
    .unwrap();

    let toml = format!(
        r#"
[[hotkeys]]
keys = ["LAlt", "M"]
lua_file = "{}"
lua_func = "hold_and_wait"
"#,
        script_path.display()
    );
    let cfg = CompiledConfig::from_toml_str(&toml).unwrap();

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

    // Trigger the long-running Lua script that holds LShift and sleeps 10 seconds
    feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
    tap(&feeder, KeyCode::M);
    feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();

    // Give Lua script time to press LShift and enter sleep
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        sink.pressed_keys().contains(&KeyCode::LShift),
        "Lua script should currently be holding LShift"
    );

    // Fire hardcoded emergency kill-switch (LCtrl + Space + Esc) while Lua script is still active!
    feeder.send(InputEvent::key_down(KeyCode::LCtrl)).unwrap();
    feeder.send(InputEvent::key_down(KeyCode::Space)).unwrap();
    feeder.send(InputEvent::key_down(KeyCode::Esc)).unwrap();

    let exit = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("daemon must exit immediately on kill-switch without waiting for 10s Lua sleep")
        .unwrap();

    assert_eq!(exit, DaemonExit::KillSwitch);
    assert!(cancel.is_cancelled());
    assert!(
        sink.pressed_keys().is_empty(),
        "LShift held by aborted Lua script must be released cleanly on kill-switch"
    );

    let _ = std::fs::remove_file(&script_path);
}

// ---------------------------------------------------------------------------
// 4 & 5. Hotstring Expansion (xkbcommon) + Terminal Ctrl+Shift+V vs Ctrl+V
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_hotstrings_ascii_and_unicode_terminal_clipboard_routing() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotstrings]]
trigger = ":btw"
replace = "by the way"
immediate = false
match_case = true

[[hotstrings]]
trigger = ":shrug"
replace = "¯\\_(ツ)_/¯"
immediate = true
"#,
    )
    .unwrap();

    let (feeder, mut source) = MockInputSource::channel();
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("user-clipboard")));
    let active_window = shared_active_window(ActiveWindow::with_defaults("firefox", "Firefox"));
    let (win_handle, win_provider) = MockWindowProvider::channel();
    let (win_change_tx, win_change_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let wp_state = Arc::clone(&active_window);
    let wp_terms = cfg.terminal_app_ids.clone();
    let wp_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = win_provider
            .run(wp_state, wp_terms, Some(win_change_tx), wp_cancel)
            .await;
    });

    let handles = DaemonRuntimeHandles {
        window_backend_name: "mock".to_string(),
        window_change_rx: Some(win_change_rx),
        ..Default::default()
    };

    let task_sink = sink.clone();
    let task_clip = clipboard.clone();
    let task_cancel = cancel.clone();
    let daemon = tokio::spawn(async move {
        run_daemon_loop(
            &mut source,
            task_sink,
            task_clip,
            active_window,
            cfg,
            handles,
            task_cancel,
        )
        .await
    });

    // A) Fast ASCII path: ":btw " -> 5 backspaces + "by the way " (clipboard untouched)
    tap_shifted(&feeder, KeyCode::Semicolon);
    tap(&feeder, KeyCode::B);
    tap(&feeder, KeyCode::T);
    tap(&feeder, KeyCode::W);
    tap(&feeder, KeyCode::Space);
    tokio::time::sleep(Duration::from_millis(220)).await;

    assert!(clipboard.ops().is_empty());
    let downs = pressed_keys_sequence(&sink.events());
    let bs_count = downs.iter().filter(|k| **k == KeyCode::Backspace).count();
    assert_eq!(bs_count, 5);

    // B) Unicode in Firefox (non-terminal) -> 6 backspaces + Ctrl+V + restore clipboard
    sink.clear();
    tap_shifted(&feeder, KeyCode::Semicolon);
    for k in [KeyCode::S, KeyCode::H, KeyCode::R, KeyCode::U, KeyCode::G] {
        tap(&feeder, k);
    }
    tokio::time::sleep(Duration::from_millis(400)).await;

    let firefox_downs = pressed_keys_sequence(&sink.events());
    assert_eq!(
        firefox_downs
            .iter()
            .filter(|k| **k == KeyCode::Backspace)
            .count(),
        6
    );
    assert!(firefox_downs.contains(&KeyCode::LCtrl));
    assert!(firefox_downs.contains(&KeyCode::V));
    // Only the initial Shift+; for ':' was pressed; paste itself must NOT use LShift.
    let paste_slice = &firefox_downs[firefox_downs.len() - 2..];
    assert_eq!(paste_slice, &[KeyCode::LCtrl, KeyCode::V]);
    assert_eq!(clipboard.current().as_deref(), Some("user-clipboard"));

    // C) Switch focus to kitty (terminal) -> 6 backspaces + Ctrl+Shift+V + restore clipboard
    sink.clear();
    win_handle.set_window("kitty", "zsh");
    tokio::time::sleep(Duration::from_millis(25)).await;

    tap_shifted(&feeder, KeyCode::Semicolon);
    for k in [KeyCode::S, KeyCode::H, KeyCode::R, KeyCode::U, KeyCode::G] {
        tap(&feeder, k);
    }
    tokio::time::sleep(Duration::from_millis(400)).await;

    let kitty_downs = pressed_keys_sequence(&sink.events());
    assert_eq!(
        kitty_downs
            .iter()
            .filter(|k| **k == KeyCode::Backspace)
            .count(),
        6
    );
    let paste_slice = &kitty_downs[kitty_downs.len() - 3..];
    assert_eq!(paste_slice, &[KeyCode::LCtrl, KeyCode::LShift, KeyCode::V]);
    assert_eq!(
        clipboard.ops(),
        vec![
            ClipboardOp::Get,
            ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
            ClipboardOp::Set("user-clipboard".to_string()),
            ClipboardOp::Get,
            ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
            ClipboardOp::Set("user-clipboard".to_string()),
        ]
    );

    cancel.cancel();
    let _ = daemon.await;
}

// ---------------------------------------------------------------------------
// 6. Per-App Profile Switching via Hyprland IPC Socket & KDE Plasma 6 Events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_per_app_switching_via_hyprland_ipc_and_kde_window_info() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["LAlt", "2"]
app_id = "firefox"
actions = [{ type = "send_keys", keys = ["F6"] }]

[[hotkeys]]
keys = ["LAlt", "2"]
app_id = "konsole"
actions = [{ type = "send_keys", keys = ["F7"] }]
"#,
    )
    .unwrap();

    // Part A: Real HyprlandWindowProvider over mock Unix socket2
    let hypr_sock = unique_temp_path("waykey-e2e-hypr", "sock");
    let _ = std::fs::remove_file(&hypr_sock);
    let listener = UnixListener::bind(&hypr_sock).unwrap();

    let (feeder, mut source) = MockInputSource::channel();
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::default());
    let (win_change_tx, win_change_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let hypr = HyprlandWindowProvider::with_socket_path(hypr_sock.clone());
    let hp_state = Arc::clone(&active_window);
    let hp_terms = cfg.terminal_app_ids.clone();
    let hp_tx = win_change_tx.clone();
    let hp_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = hypr.run(hp_state, hp_terms, Some(hp_tx), hp_cancel).await;
    });

    let handles = DaemonRuntimeHandles {
        window_backend_name: "hyprland".to_string(),
        window_change_rx: Some(win_change_rx),
        ..Default::default()
    };

    let task_sink = sink.clone();
    let task_cancel = cancel.clone();
    let task_active_window = Arc::clone(&active_window);
    let daemon = tokio::spawn(async move {
        run_daemon_loop(
            &mut source,
            task_sink,
            clipboard,
            task_active_window,
            cfg,
            handles,
            task_cancel,
        )
        .await
    });

    // Accept Hyprland mock IPC connection and emit activewindow>>firefox
    let (mut hypr_server, _) = listener.accept().await.unwrap();
    hypr_server
        .write_all(b"activewindow>>firefox,Rust Docs\n")
        .await
        .unwrap();
    hypr_server.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
    tap(&feeder, KeyCode::Num2);
    feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(sink.events().contains(&InputEvent::key_down(KeyCode::F6)));
    assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::F7)));

    // Part B: Passive KDE Plasma 6 KWin script D-Bus callback (`org.kde.konsole`) pushes focus update
    sink.clear();
    let kde_receiver = ActiveWindowReceiver::new(
        active_window.clone(),
        CompiledConfig::default().terminal_app_ids,
        Some(win_change_tx.clone()),
    );
    let kde_win = kde_receiver
        .apply_update("org.kde.konsole".to_string(), "fish — Konsole".to_string())
        .unwrap();
    assert!(kde_win.is_terminal);
    tokio::time::sleep(Duration::from_millis(30)).await;

    feeder.send(InputEvent::key_down(KeyCode::LAlt)).unwrap();
    tap(&feeder, KeyCode::Num2);
    feeder.send(InputEvent::key_up(KeyCode::LAlt)).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(sink.events().contains(&InputEvent::key_down(KeyCode::F7)));
    assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::F6)));

    cancel.cancel();
    let _ = daemon.await;
    let _ = std::fs::remove_file(&hypr_sock);
}

// ---------------------------------------------------------------------------
// 7. `waykeyctl` IPC Commands: status, pause, resume, reload (with live file)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_ipc_status_pause_resume_and_hot_reload() {
    let cfg_path = unique_temp_path("waykey-reload-cfg", "toml");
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

    let sock_path = unique_temp_path("waykey-e2e-ipc", "sock");
    let (feeder, mut source) = MockInputSource::channel();
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::with_defaults("kitty", "bash"));
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let (inspect_tx, _) = broadcast::channel(32);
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
        paused_tx: None,
    };

    let task_sink = sink.clone();
    let task_cancel = cancel.clone();
    let daemon = tokio::spawn(async move {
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

    // 1. status
    match send_ipc(&sock_path, &IpcRequest::Status).await {
        IpcResponse::Status { data } => {
            assert!(data.running);
            assert!(!data.paused);
            assert_eq!(data.remaps_count, 1);
            assert_eq!(data.active_window.app_id, "kitty");
        }
        other => panic!("unexpected status response: {other:?}"),
    }

    // 2. pause -> CapsLock passes through untouched as CapsLock
    assert!(matches!(
        send_ipc(&sock_path, &IpcRequest::Pause).await,
        IpcResponse::Ok { .. }
    ));
    tap(&feeder, KeyCode::CapsLock);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(sink
        .events()
        .contains(&InputEvent::key_down(KeyCode::CapsLock)));
    assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::Esc)));

    // 3. resume -> CapsLock remaps to Esc again
    sink.clear();
    assert!(matches!(
        send_ipc(&sock_path, &IpcRequest::Resume).await,
        IpcResponse::Ok { .. }
    ));
    tap(&feeder, KeyCode::CapsLock);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(sink.events().contains(&InputEvent::key_down(KeyCode::Esc)));

    // 4. hot-reload -> update config file on disk (CapsLock -> Backspace, plus Tab -> Enter)
    sink.clear();
    std::fs::write(
        &cfg_path,
        r#"
[[remaps]]
from = "CapsLock"
to = "Backspace"

[[remaps]]
from = "Tab"
to = "Enter"
"#,
    )
    .unwrap();
    assert!(matches!(
        send_ipc(&sock_path, &IpcRequest::Reload).await,
        IpcResponse::Ok { .. }
    ));

    match send_ipc(&sock_path, &IpcRequest::Status).await {
        IpcResponse::Status { data } => assert_eq!(data.remaps_count, 2),
        other => panic!("unexpected status after reload: {other:?}"),
    }

    tap(&feeder, KeyCode::CapsLock);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(sink
        .events()
        .contains(&InputEvent::key_down(KeyCode::Backspace)));

    cancel.cancel();
    let _ = daemon.await;
    let _ = std::fs::remove_file(&sock_path);
    let _ = std::fs::remove_file(&cfg_path);
}

// ---------------------------------------------------------------------------
// 8. Shutdown Flushes Held Virtual Keys & Forwards All Passthrough Events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_shutdown_flushes_held_keys_and_forwards_raw_passthrough_events() {
    let (feeder, mut source) = MockInputSource::channel();
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::default());
    let cancel = CancellationToken::new();

    let task_sink = sink.clone();
    let task_cancel = cancel.clone();
    let daemon = tokio::spawn(async move {
        run_daemon_loop(
            &mut source,
            task_sink,
            clipboard,
            active_window,
            CompiledConfig::default(),
            DaemonRuntimeHandles::default(),
            task_cancel,
        )
        .await
    });

    // Feed a held key (simulating `y` held down when SIGTERM arrives) plus composite
    // pointer/raw passthrough frames (MouseHWheel, EV_ABS, EV_MSC, MouseLeft, Sync).
    feeder.send(InputEvent::key_down(KeyCode::Y)).unwrap();
    feeder.send(InputEvent::MouseHWheel { delta: 1 }).unwrap();
    feeder
        .send(InputEvent::Raw {
            event_type: 3, // EV_ABS
            code: 0,
            value: 512,
        })
        .unwrap();
    feeder
        .send(InputEvent::Raw {
            event_type: 4, // EV_MSC
            code: 4,
            value: 0x7001c,
        })
        .unwrap();
    feeder
        .send(InputEvent::key_down(KeyCode::MouseLeft))
        .unwrap();
    feeder.send(InputEvent::Sync).unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(sink.pressed_keys().contains(&KeyCode::Y));
    assert!(sink.pressed_keys().contains(&KeyCode::MouseLeft));

    // Simulate SIGTERM/SIGINT cancellation
    cancel.cancel();
    let exit = daemon.await.unwrap();
    assert_eq!(exit, DaemonExit::Cancelled);

    // Every held key (Y and MouseLeft) must be flushed with key_up + Sync on shutdown.
    assert!(
        sink.pressed_keys().is_empty(),
        "no virtual keys may remain held after shutdown"
    );

    let events = sink.events();
    assert!(events.contains(&InputEvent::MouseHWheel { delta: 1 }));
    assert!(events.contains(&InputEvent::Raw {
        event_type: 3,
        code: 0,
        value: 512,
    }));
    assert!(events.contains(&InputEvent::Raw {
        event_type: 4,
        code: 4,
        value: 0x7001c,
    }));
    assert!(events.contains(&InputEvent::key_up(KeyCode::Y)));
    assert!(events.contains(&InputEvent::key_up(KeyCode::MouseLeft)));
    assert_eq!(events.last(), Some(&InputEvent::Sync));
}

// ---------------------------------------------------------------------------
// 8. Regression: Fast Typing Burst & Space / Component-Key Passthrough
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_fast_typing_burst_preserves_every_key_and_space_in_exact_order() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[general]
kill_switch = ["LCtrl", "Space", "Esc"]

[[remaps]]
from = "CapsLock"
to = "Esc"
hold = "LCtrl"
tap_timeout_ms = 180

[[hotstrings]]
trigger = ":btw"
replace = "by the way"
immediate = false
match_case = true

[[hotstrings]]
trigger = ":shrug"
replace = "¯\\_(ツ)_/¯"
immediate = true

[[hotkeys]]
keys = ["LAlt", "1"]
app_id = "firefox"
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
    )
    .unwrap();

    // Realistic fast typing burst of "are you gonna work bro" including Space press/release pairs
    // and realistic key rollover (next key pressed before previous key released).
    let phrase = "are you gonna work bro";
    let keycodes: Vec<KeyCode> = phrase
        .chars()
        .map(|ch| match ch {
            'a' => KeyCode::A,
            'b' => KeyCode::B,
            'e' => KeyCode::E,
            'g' => KeyCode::G,
            'k' => KeyCode::K,
            'n' => KeyCode::N,
            'o' => KeyCode::O,
            'r' => KeyCode::R,
            'u' => KeyCode::U,
            'w' => KeyCode::W,
            'y' => KeyCode::Y,
            ' ' => KeyCode::Space,
            other => panic!("unexpected char in test phrase: {other:?}"),
        })
        .collect();

    // Build expected EV_KEY sequence with realistic overlapping rollover on every other key.
    let mut expected_key_events = Vec::with_capacity(keycodes.len() * 2);
    let mut i = 0;
    while i < keycodes.len() {
        let k1 = keycodes[i];
        if i + 1 < keycodes.len() && k1 != keycodes[i + 1] {
            let k2 = keycodes[i + 1];
            expected_key_events.push(InputEvent::key_down(k1));
            expected_key_events.push(InputEvent::key_down(k2));
            expected_key_events.push(InputEvent::key_up(k1));
            expected_key_events.push(InputEvent::key_up(k2));
            i += 2;
        } else {
            expected_key_events.push(InputEvent::key_down(k1));
            expected_key_events.push(InputEvent::key_up(k1));
            i += 1;
        }
    }

    let (feeder, mut source) = MockInputSource::channel();
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::with_defaults("konsole", "zsh"));
    let cancel = CancellationToken::new();

    // Feed the entire fast burst synchronously (simulating kernel evdev batch arrival)
    // interleaved with EV_MSC scancodes and SYN_REPORT frames just like real hardware.
    for &key_ev in &expected_key_events {
        feeder
            .send(InputEvent::Raw {
                event_type: 4, // EV_MSC
                code: 4,       // MSC_SCAN
                value: 0x70000,
            })
            .unwrap();
        feeder.send(key_ev).unwrap();
        feeder.send(InputEvent::Sync).unwrap();
    }
    drop(feeder);

    let exit = run_daemon_loop(
        &mut source,
        sink.clone(),
        clipboard,
        active_window,
        cfg,
        DaemonRuntimeHandles::default(),
        cancel,
    )
    .await;
    assert_eq!(exit, DaemonExit::InputClosed);

    let actual_key_events: Vec<InputEvent> = sink
        .events()
        .into_iter()
        .filter(|ev| matches!(ev, InputEvent::Key { .. }))
        .collect();

    assert_eq!(
        actual_key_events, expected_key_events,
        "100% of EV_KEY press/release events (including Space) must arrive in exact order with zero drops"
    );

    let space_downs = actual_key_events
        .iter()
        .filter(|ev| **ev == InputEvent::key_down(KeyCode::Space))
        .count();
    let space_ups = actual_key_events
        .iter()
        .filter(|ev| **ev == InputEvent::key_up(KeyCode::Space))
        .count();
    assert_eq!(space_downs, 4, "all 4 Space presses must pass through");
    assert_eq!(space_ups, 4, "all 4 Space releases must pass through");
}

#[tokio::test]
async fn e2e_kill_switch_and_hotkey_component_keys_pass_through_immediately() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[general]
kill_switch = ["LCtrl", "Space", "Esc"]

[[hotkeys]]
keys = ["LAlt", "1"]
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
    )
    .unwrap();

    // Standalone Space, LCtrl, LAlt, Esc, plus partial kill-switch (LCtrl + Space without Esc)
    // and non-matching LAlt + A must NEVER be swallowed.
    let expected_key_events = vec![
        InputEvent::key_down(KeyCode::Space),
        InputEvent::key_up(KeyCode::Space),
        InputEvent::key_down(KeyCode::LCtrl),
        InputEvent::key_up(KeyCode::LCtrl),
        InputEvent::key_down(KeyCode::LAlt),
        InputEvent::key_up(KeyCode::LAlt),
        InputEvent::key_down(KeyCode::Esc),
        InputEvent::key_up(KeyCode::Esc),
        // Partial kill-switch chord (LCtrl + Space, no Esc)
        InputEvent::key_down(KeyCode::LCtrl),
        InputEvent::key_down(KeyCode::Space),
        InputEvent::key_up(KeyCode::Space),
        InputEvent::key_up(KeyCode::LCtrl),
        // Non-matching hotkey modifier (LAlt + A)
        InputEvent::key_down(KeyCode::LAlt),
        InputEvent::key_down(KeyCode::A),
        InputEvent::key_up(KeyCode::A),
        InputEvent::key_up(KeyCode::LAlt),
    ];

    let mut source = MockInputSource::from_events(expected_key_events.clone());
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::default());
    let cancel = CancellationToken::new();

    let exit = run_daemon_loop(
        &mut source,
        sink.clone(),
        clipboard,
        active_window,
        cfg,
        DaemonRuntimeHandles::default(),
        cancel,
    )
    .await;
    assert_eq!(exit, DaemonExit::InputClosed);

    let actual_key_events: Vec<InputEvent> = sink
        .events()
        .into_iter()
        .filter(|ev| matches!(ev, InputEvent::Key { .. }))
        .collect();

    assert_eq!(
        actual_key_events, expected_key_events,
        "kill-switch and hotkey component keys must pass through immediately in exact order"
    );
}
