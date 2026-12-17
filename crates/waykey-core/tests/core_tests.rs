use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use waykey_core::config::{CompiledConfig, CompiledMacroAction, ConfigError, InjectMode};
use waykey_core::engine::{play_hotstring_expansion, play_macro};
use waykey_core::{
    is_pointer_only_device, is_terminal_app_id, is_virtual_waykey_device, shared_active_window,
    should_grab_device, should_grab_device_with_options, ActiveWindow, ClipboardOp, DeviceInfo,
    EngineOutput, HotstringExpansion, InputEvent, InputSink, KeyCode, KeyState, KillSwitchDetector,
    LuaContext, LuaError, LuaRuntime, MockClipboard, MockInputSink, StateMachine, XkbTracker,
    VIRTUAL_DEVICE_NAME, VIRTUAL_PRODUCT_ID, VIRTUAL_VENDOR_ID,
};

// ---------------------------------------------------------------------------
// 1. Config Parser & Validator Tests
// ---------------------------------------------------------------------------

#[test]
fn parse_default_example_config_succeeds() {
    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/default_config.toml");
    let cfg = CompiledConfig::from_file(&example_path)
        .expect("examples/default_config.toml must parse cleanly");

    assert_eq!(
        cfg.kill_switch,
        vec![KeyCode::LCtrl, KeyCode::Space, KeyCode::Esc]
    );
    assert_eq!(cfg.default_hotstring_mode, InjectMode::Auto);
    assert!(cfg.terminal_app_ids.iter().any(|t| t == "kitty"));

    assert_eq!(cfg.remaps.len(), 1);
    let caps = cfg.remaps.get(&KeyCode::CapsLock).expect("CapsLock remap");
    assert_eq!(caps.to, KeyCode::Esc);
    assert_eq!(caps.hold, Some(KeyCode::LCtrl));
    assert_eq!(caps.tap_timeout, Duration::from_millis(180));

    assert_eq!(cfg.hotstrings.len(), 2);
    assert_eq!(cfg.hotstrings[0].trigger, ":btw");
    assert_eq!(cfg.hotstrings[0].replace, "by the way");
    assert!(!cfg.hotstrings[0].immediate);
    assert!(cfg.hotstrings[0].match_case);
    assert_eq!(cfg.hotstrings[1].trigger, ":shrug");
    assert!(cfg.hotstrings[1].immediate);

    assert_eq!(cfg.hotkeys.len(), 2);
    assert_eq!(cfg.hotkeys[0].modifiers, vec![KeyCode::LAlt]);
    assert_eq!(cfg.hotkeys[0].trigger, KeyCode::Num1);
    assert_eq!(cfg.hotkeys[0].actions.len(), 4);
}

#[test]
fn config_rejects_unknown_key_name() {
    let toml = r#"
[[remaps]]
from = "NotARealKey"
to = "Esc"
"#;
    let err = CompiledConfig::from_toml_str(toml).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidKey { .. }));
}

#[test]
fn config_rejects_duplicate_remap() {
    let toml = r#"
[[remaps]]
from = "CapsLock"
to = "Esc"

[[remaps]]
from = "capslock"
to = "LCtrl"
"#;
    let err = CompiledConfig::from_toml_str(toml).unwrap_err();
    assert!(matches!(err, ConfigError::DuplicateRemap(KeyCode::CapsLock)));
}

#[test]
fn config_rejects_zero_tap_timeout_with_hold() {
    let toml = r#"
[[remaps]]
from = "CapsLock"
to = "Esc"
hold = "LCtrl"
tap_timeout_ms = 0
"#;
    let err = CompiledConfig::from_toml_str(toml).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidTapTimeout { index: 0 }));
}

#[test]
fn config_rejects_empty_and_oversized_hotstring_triggers() {
    let empty = r#"
[[hotstrings]]
trigger = ""
replace = "hello"
"#;
    assert!(matches!(
        CompiledConfig::from_toml_str(empty).unwrap_err(),
        ConfigError::EmptyHotstringTrigger { index: 0 }
    ));

    let too_long = format!(
        "[[hotstrings]]\ntrigger = \"{}\"\nreplace = \"x\"\n",
        "a".repeat(65)
    );
    assert!(matches!(
        CompiledConfig::from_toml_str(&too_long).unwrap_err(),
        ConfigError::HotstringTriggerTooLong { index: 0, .. }
    ));
}

#[test]
fn config_rejects_empty_hotkey_keys_and_actions() {
    let empty_keys = r#"
[[hotkeys]]
keys = []
actions = [{ type = "send_keys", keys = ["A"] }]
"#;
    assert!(matches!(
        CompiledConfig::from_toml_str(empty_keys).unwrap_err(),
        ConfigError::EmptyHotkeyKeys { index: 0 }
    ));

    let empty_actions = r#"
[[hotkeys]]
keys = ["LAlt", "1"]
actions = []
"#;
    assert!(matches!(
        CompiledConfig::from_toml_str(empty_actions).unwrap_err(),
        ConfigError::EmptyHotkeyActions { index: 0 }
    ));
}

#[test]
fn config_rejects_single_key_kill_switch() {
    let toml = r#"
[general]
kill_switch = ["Esc"]
"#;
    assert!(matches!(
        CompiledConfig::from_toml_str(toml).unwrap_err(),
        ConfigError::InvalidKillSwitch
    ));
}

// ---------------------------------------------------------------------------
// 2. Virtual Device Loop Filter Tests
// ---------------------------------------------------------------------------

fn sample_device(name: &str, vendor: u16, product: u16) -> DeviceInfo {
    DeviceInfo {
        path: PathBuf::from("/dev/input/event0"),
        name: name.to_string(),
        vendor,
        product,
        supports_keys: true,
        supports_keyboard_keys: true,
        supports_relative: false,
    }
}

#[test]
fn loop_filter_rejects_waykey_virtual_device_by_vid_pid_and_name() {
    let by_vid_pid = sample_device(
        "Generic Virtual Keyboard",
        VIRTUAL_VENDOR_ID,
        VIRTUAL_PRODUCT_ID,
    );
    assert!(is_virtual_waykey_device(&by_vid_pid));
    assert!(!should_grab_device(&by_vid_pid, &[], &[]));
    assert!(!should_grab_device(
        &by_vid_pid,
        &["Generic Virtual Keyboard".to_string()],
        &[]
    ));

    let by_name = sample_device(VIRTUAL_DEVICE_NAME, 0x0000, 0x0000);
    assert!(is_virtual_waykey_device(&by_name));
    assert!(!should_grab_device(&by_name, &[], &[]));
}

#[test]
fn loop_filter_accepts_normal_keyboard_and_mouse_and_honors_filters() {
    let keyboard = sample_device("Keychron K2 Mechanical Keyboard", 0x05ac, 0x024f);
    assert!(!is_virtual_waykey_device(&keyboard));
    assert!(should_grab_device(&keyboard, &[], &[]));
    assert!(should_grab_device(&keyboard, &["keychron".to_string()], &[]));
    assert!(!should_grab_device(&keyboard, &["logitech".to_string()], &[]));
    assert!(!should_grab_device(
        &keyboard,
        &["keychron".to_string()],
        &["k2".to_string()]
    ));

    let mouse = DeviceInfo {
        path: PathBuf::from("/dev/input/event1"),
        name: "Evision AK820 Mouse".to_string(),
        vendor: 0x046d,
        product: 0xc088,
        supports_keys: true,
        supports_keyboard_keys: false,
        supports_relative: true,
    };
    assert!(is_pointer_only_device(&mouse));
    // When pointer grabbing is enabled (e.g. mouse button rule configured), mouse IS grabbed.
    assert!(should_grab_device(&mouse, &[], &[]));
    // When no config rule intercepts pointer events, pointer-only interfaces are skipped cleanly.
    assert!(!should_grab_device_with_options(&mouse, &[], &[], false));

    let sensor = DeviceInfo {
        path: PathBuf::from("/dev/input/event9"),
        name: "Accelerometer".to_string(),
        vendor: 0x0001,
        product: 0x0002,
        supports_keys: false,
        supports_keyboard_keys: false,
        supports_relative: false,
    };
    assert!(!should_grab_device(&sensor, &[], &[]));
}

#[test]
fn config_needs_pointer_grab_only_when_mouse_button_is_intercepted() {
    let kb_only = CompiledConfig::from_toml_str(
        r#"
[[remaps]]
from = "CapsLock"
to = "Esc"
"#,
    )
    .unwrap();
    assert!(!kb_only.needs_pointer_grab());

    let mouse_hotkey = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["MouseSide"]
actions = [{ type = "send_keys", keys = ["LCtrl", "C"] }]
"#,
    )
    .unwrap();
    assert!(mouse_hotkey.needs_pointer_grab());
}

// ---------------------------------------------------------------------------
// 3. Emergency Kill-Switch Tests
// ---------------------------------------------------------------------------

#[test]
fn raw_evdev_kill_switch_triggers_on_lctrl_space_esc() {
    let mut detector = KillSwitchDetector::default();

    assert!(!detector.feed_raw_evdev(KeyCode::LCtrl.to_evdev_code(), 1));
    assert!(!detector.feed_raw_evdev(KeyCode::Space.to_evdev_code(), 1));
    assert!(detector.feed_raw_evdev(KeyCode::Esc.to_evdev_code(), 1));
}

#[test]
fn raw_evdev_kill_switch_does_not_trigger_if_key_released_early() {
    let mut detector = KillSwitchDetector::default();

    assert!(!detector.feed_raw_evdev(KeyCode::LCtrl.to_evdev_code(), 1));
    assert!(!detector.feed_raw_evdev(KeyCode::Space.to_evdev_code(), 1));
    assert!(!detector.feed_raw_evdev(KeyCode::LCtrl.to_evdev_code(), 0));
    assert!(!detector.feed_raw_evdev(KeyCode::Esc.to_evdev_code(), 1));
}

#[test]
fn state_machine_kill_switch_triggers_even_when_paused() {
    let mut sm = StateMachine::new(CompiledConfig::default());
    sm.set_paused(true);
    let now = Instant::now();

    assert!(matches!(
        sm.process_event(InputEvent::key_down(KeyCode::LCtrl), now),
        EngineOutput::Actions { .. }
    ));
    assert!(matches!(
        sm.process_event(InputEvent::key_down(KeyCode::Space), now),
        EngineOutput::Actions { .. }
    ));
    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::Esc), now),
        EngineOutput::KillSwitchTriggered
    );
}

// ---------------------------------------------------------------------------
// 4. Remap, Tap-Hold, Hotkey, and Timed Macro Playback Tests
// ---------------------------------------------------------------------------

#[test]
fn simple_one_to_one_remap() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[remaps]]
from = "CapsLock"
to = "Esc"
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let t0 = Instant::now();

    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::CapsLock), t0),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_down(KeyCode::Esc)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::Key {
                code: KeyCode::CapsLock,
                state: KeyState::Repeat,
            },
            t0 + Duration::from_millis(50)
        ),
        EngineOutput::Actions {
            emit: vec![InputEvent::Key {
                code: KeyCode::Esc,
                state: KeyState::Repeat,
            }],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::key_up(KeyCode::CapsLock),
            t0 + Duration::from_millis(80)
        ),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_up(KeyCode::Esc)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
}

#[test]
fn tap_hold_short_tap_emits_esc_and_long_hold_with_c_emits_lctrl_c() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[remaps]]
from = "CapsLock"
to = "Esc"
hold = "LCtrl"
tap_timeout_ms = 180
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let t0 = Instant::now();

    // Case 1: Short tap (< 180ms) -> Esc down + Esc up on release.
    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::CapsLock), t0),
        EngineOutput::Actions {
            emit: vec![],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::key_up(KeyCode::CapsLock),
            t0 + Duration::from_millis(100)
        ),
        EngineOutput::Actions {
            emit: vec![
                InputEvent::key_down(KeyCode::Esc),
                InputEvent::key_up(KeyCode::Esc),
            ],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );

    // Case 2: Long hold (>= 180ms) + C -> LCtrl down, C down, C up, LCtrl up.
    let t1 = t0 + Duration::from_millis(300);
    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::CapsLock), t1),
        EngineOutput::Actions {
            emit: vec![],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::key_down(KeyCode::C),
            t1 + Duration::from_millis(200)
        ),
        EngineOutput::Actions {
            emit: vec![
                InputEvent::key_down(KeyCode::LCtrl),
                InputEvent::key_down(KeyCode::C),
            ],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::key_up(KeyCode::C),
            t1 + Duration::from_millis(220)
        ),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_up(KeyCode::C)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(
            InputEvent::key_up(KeyCode::CapsLock),
            t1 + Duration::from_millis(250)
        ),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_up(KeyCode::LCtrl)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
}

#[test]
fn chorded_hotkey_triggers_and_suppresses_trigger_key() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["LAlt", "1"]
actions = [
  { type = "send_keys", keys = ["LCtrl", "L"] },
  { type = "sleep_ms", ms = 10 },
  { type = "mouse_move", dx = 15, dy = -5 },
  { type = "mouse_click", button = "left" },
]
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::LAlt), now),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_down(KeyCode::LAlt)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );

    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    match out {
        EngineOutput::Actions {
            emit,
            macros,
            lua_calls,
            hotstrings,
        } => {
            assert!(emit.is_empty(), "trigger key press must be suppressed");
            assert!(lua_calls.is_empty());
            assert!(hotstrings.is_empty());
            assert_eq!(macros.len(), 1);
            assert_eq!(
                macros[0],
                vec![
                    CompiledMacroAction::SendKeys(vec![KeyCode::LCtrl, KeyCode::L]),
                    CompiledMacroAction::Sleep(Duration::from_millis(10)),
                    CompiledMacroAction::MouseMove { dx: 15, dy: -5 },
                    CompiledMacroAction::MouseClick(KeyCode::MouseLeft),
                ]
            );
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }

    assert_eq!(
        sm.process_event(InputEvent::key_up(KeyCode::Num1), now),
        EngineOutput::Actions {
            emit: vec![],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    assert_eq!(
        sm.process_event(InputEvent::key_up(KeyCode::LAlt), now),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_up(KeyCode::LAlt)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
}

#[tokio::test]
async fn timed_macro_player_emits_keys_and_mouse_events_in_order() {
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let cancel = CancellationToken::new();

    let actions = vec![
        CompiledMacroAction::SendKeys(vec![KeyCode::LCtrl, KeyCode::C]),
        CompiledMacroAction::Sleep(Duration::from_millis(5)),
        CompiledMacroAction::MouseMove { dx: 10, dy: 20 },
        CompiledMacroAction::MouseClick(KeyCode::MouseRight),
    ];

    play_macro(
        actions,
        sink.clone(),
        clipboard,
        ActiveWindow::default(),
        InjectMode::Auto,
        cancel,
    )
    .await
    .unwrap();

    assert_eq!(
        sink.events(),
        vec![
            InputEvent::key_down(KeyCode::LCtrl),
            InputEvent::key_down(KeyCode::C),
            InputEvent::Sync,
            InputEvent::key_up(KeyCode::C),
            InputEvent::key_up(KeyCode::LCtrl),
            InputEvent::Sync,
            InputEvent::MouseMove { dx: 10, dy: 20 },
            InputEvent::Sync,
            InputEvent::key_down(KeyCode::MouseRight),
            InputEvent::Sync,
            InputEvent::key_up(KeyCode::MouseRight),
            InputEvent::Sync,
        ]
    );
    assert!(sink.pressed_keys().is_empty());
}

#[test]
fn mock_sink_releases_all_stuck_keys_on_shutdown() {
    let sink = MockInputSink::new();
    sink.emit(InputEvent::key_down(KeyCode::LCtrl)).unwrap();
    sink.emit(InputEvent::key_down(KeyCode::LShift)).unwrap();
    assert_eq!(sink.pressed_keys().len(), 2);

    sink.release_all_keys().unwrap();
    assert!(sink.pressed_keys().is_empty());

    let events = sink.events();
    assert!(events.contains(&InputEvent::key_up(KeyCode::LCtrl)));
    assert!(events.contains(&InputEvent::key_up(KeyCode::LShift)));
}

// ---------------------------------------------------------------------------
// 5. Stage 3: xkbcommon Layout Tracking, Hotstrings, & Terminal Clipboard
// ---------------------------------------------------------------------------

fn tap_key(sm: &mut StateMachine, code: KeyCode, now: Instant) -> Vec<HotstringExpansion> {
    let mut out = Vec::new();
    if let EngineOutput::Actions { hotstrings, .. } =
        sm.process_event(InputEvent::key_down(code), now)
    {
        out.extend(hotstrings);
    }
    if let EngineOutput::Actions { hotstrings, .. } =
        sm.process_event(InputEvent::key_up(code), now)
    {
        out.extend(hotstrings);
    }
    out
}

fn tap_shifted(sm: &mut StateMachine, code: KeyCode, now: Instant) -> Vec<HotstringExpansion> {
    let mut out = Vec::new();
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LShift), now);
    out.extend(tap_key(sm, code, now));
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LShift), now);
    out
}

#[test]
fn xkb_tracker_translates_lowercase_shift_and_punctuation() {
    let mut tracker = XkbTracker::new(Some("us"), None);
    assert!(
        tracker.is_using_xkbcommon(),
        "expected libxkbcommon backend to initialize on Linux"
    );

    assert_eq!(
        tracker.feed_key(KeyCode::A, KeyState::Pressed).as_deref(),
        Some("a")
    );
    tracker.feed_key(KeyCode::A, KeyState::Released);

    tracker.feed_key(KeyCode::LShift, KeyState::Pressed);
    assert_eq!(
        tracker.feed_key(KeyCode::Semicolon, KeyState::Pressed).as_deref(),
        Some(":")
    );
    tracker.feed_key(KeyCode::Semicolon, KeyState::Released);
    assert_eq!(
        tracker.feed_key(KeyCode::B, KeyState::Pressed).as_deref(),
        Some("B")
    );
    tracker.feed_key(KeyCode::B, KeyState::Released);
    tracker.feed_key(KeyCode::LShift, KeyState::Released);
}

#[test]
fn hotstring_word_boundary_and_case_matching() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotstrings]]
trigger = ":btw"
replace = "by the way"
immediate = false
match_case = true
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    // 1. Lowercase ":btw " -> 5 backspaces + "by the way "
    assert!(tap_shifted(&mut sm, KeyCode::Semicolon, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::B, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::T, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::W, now).is_empty());
    let exp = tap_key(&mut sm, KeyCode::Space, now);
    assert_eq!(
        exp,
        vec![HotstringExpansion {
            backspaces: 5,
            replacement: "by the way ".to_string(),
            inject_mode: InjectMode::Auto,
        }]
    );

    // 2. Titlecase ":Btw " -> "By the way "
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_shifted(&mut sm, KeyCode::B, now);
    tap_key(&mut sm, KeyCode::T, now);
    tap_key(&mut sm, KeyCode::W, now);
    let exp = tap_key(&mut sm, KeyCode::Space, now);
    assert_eq!(exp[0].replacement, "By the way ");

    // 3. Uppercase ":BTW " -> "BY THE WAY "
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_shifted(&mut sm, KeyCode::B, now);
    tap_shifted(&mut sm, KeyCode::T, now);
    tap_shifted(&mut sm, KeyCode::W, now);
    let exp = tap_key(&mut sm, KeyCode::Space, now);
    assert_eq!(exp[0].replacement, "BY THE WAY ");
}

#[test]
fn hotstring_backspace_editing_and_buffer_reset_on_navigation_and_click() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotstrings]]
trigger = ":btw"
replace = "by the way"
immediate = false
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    // Typo ":btx" -> Backspace -> "w " still matches!
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_key(&mut sm, KeyCode::B, now);
    tap_key(&mut sm, KeyCode::T, now);
    tap_key(&mut sm, KeyCode::X, now);
    tap_key(&mut sm, KeyCode::Backspace, now);
    tap_key(&mut sm, KeyCode::W, now);
    let exp = tap_key(&mut sm, KeyCode::Space, now);
    assert_eq!(exp.len(), 1);
    assert_eq!(exp[0].backspaces, 5);
    assert_eq!(exp[0].replacement, "by the way ");

    // Arrow key clears buffer so partial ":bt" + Left + "w " does NOT match.
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_key(&mut sm, KeyCode::B, now);
    tap_key(&mut sm, KeyCode::T, now);
    tap_key(&mut sm, KeyCode::Left, now);
    tap_key(&mut sm, KeyCode::W, now);
    assert!(tap_key(&mut sm, KeyCode::Space, now).is_empty());

    // Mouse click clears buffer.
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_key(&mut sm, KeyCode::B, now);
    tap_key(&mut sm, KeyCode::T, now);
    tap_key(&mut sm, KeyCode::MouseLeft, now);
    tap_key(&mut sm, KeyCode::W, now);
    assert!(tap_key(&mut sm, KeyCode::Space, now).is_empty());

    // Window focus change clears buffer.
    tap_shifted(&mut sm, KeyCode::Semicolon, now);
    tap_key(&mut sm, KeyCode::B, now);
    tap_key(&mut sm, KeyCode::T, now);
    sm.on_window_focus_changed();
    tap_key(&mut sm, KeyCode::W, now);
    assert!(tap_key(&mut sm, KeyCode::Space, now).is_empty());
}

#[tokio::test]
async fn fast_ascii_hotstring_injects_backspaces_and_keycodes_without_clipboard() {
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("keep me")));
    let cancel = CancellationToken::new();

    let expansion = HotstringExpansion {
        backspaces: 5,
        replacement: "by the way ".to_string(),
        inject_mode: InjectMode::Auto,
    };

    play_hotstring_expansion(
        expansion,
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("firefox", "Mozilla Firefox"),
        cancel,
    )
    .await
    .unwrap();

    // Clipboard must NOT be touched for short ASCII (<= 16 chars).
    assert!(clipboard.ops().is_empty());
    assert_eq!(clipboard.current().as_deref(), Some("keep me"));

    // Verify 5 backspaces followed by typed keycodes for "by the way ".
    let key_downs: Vec<KeyCode> = sink
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            InputEvent::Key {
                code,
                state: KeyState::Pressed,
            } => Some(code),
            _ => None,
        })
        .collect();

    assert_eq!(
        key_downs,
        vec![
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::B,
            KeyCode::Y,
            KeyCode::Space,
            KeyCode::T,
            KeyCode::H,
            KeyCode::E,
            KeyCode::Space,
            KeyCode::W,
            KeyCode::A,
            KeyCode::Y,
            KeyCode::Space,
        ]
    );
}

#[tokio::test]
async fn unicode_hotstring_uses_terminal_ctrl_shift_v_vs_app_ctrl_v_and_restores_clipboard() {
    // 1. Terminal window (is_terminal = true) -> Ctrl+Shift+V
    let term_sink = Arc::new(MockInputSink::new());
    let term_clip = Arc::new(MockClipboard::new(Some("saved-terminal")));
    let shrug = HotstringExpansion {
        backspaces: 6,
        replacement: "¯\\_(ツ)_/¯".to_string(),
        inject_mode: InjectMode::Auto,
    };

    play_hotstring_expansion(
        shrug.clone(),
        term_sink.clone(),
        term_clip.clone(),
        ActiveWindow::with_defaults("org.kde.konsole", "Konsole"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let term_downs: Vec<KeyCode> = term_sink
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            InputEvent::Key {
                code,
                state: KeyState::Pressed,
            } => Some(code),
            _ => None,
        })
        .collect();
    assert_eq!(
        term_downs,
        vec![
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::LCtrl,
            KeyCode::LShift,
            KeyCode::V,
        ]
    );
    assert_eq!(
        term_clip.ops(),
        vec![
            ClipboardOp::Get,
            ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
            ClipboardOp::Set("saved-terminal".to_string()),
        ]
    );
    assert_eq!(term_clip.current().as_deref(), Some("saved-terminal"));

    // 2. Non-terminal window (firefox, is_terminal = false) -> Ctrl+V (no LShift)
    let app_sink = Arc::new(MockInputSink::new());
    let app_clip = Arc::new(MockClipboard::new(Some("saved-browser")));

    play_hotstring_expansion(
        shrug,
        app_sink.clone(),
        app_clip.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let app_downs: Vec<KeyCode> = app_sink
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            InputEvent::Key {
                code,
                state: KeyState::Pressed,
            } => Some(code),
            _ => None,
        })
        .collect();
    assert_eq!(
        app_downs,
        vec![
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::Backspace,
            KeyCode::LCtrl,
            KeyCode::V,
        ]
    );
    assert_eq!(app_clip.current().as_deref(), Some("saved-browser"));
}

#[test]
fn terminal_app_id_detection() {
    let defaults: Vec<String> = vec![
        "kitty",
        "Alacritty",
        "foot",
        "wezterm",
        "ghostty",
        "konsole",
        "gnome-terminal",
        "rio",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    assert!(is_terminal_app_id("kitty", &defaults));
    assert!(is_terminal_app_id("Alacritty", &defaults));
    assert!(is_terminal_app_id("org.kde.konsole", &defaults));
    assert!(is_terminal_app_id("org.wezfurlong.wezterm", &defaults));
    assert!(!is_terminal_app_id("firefox", &defaults));
    assert!(!is_terminal_app_id("code", &defaults));
    assert!(!is_terminal_app_id("", &defaults));
}

// ---------------------------------------------------------------------------
// 6. Stage 4: Embedded Lua 5.4 Runtime & Per-App Hotkey Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lua_runtime_executes_example_window_macros_script() {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/scripts/window_macros.lua");

    LuaRuntime::validate_file(&script_path, "on_macro_trigger")
        .expect("example Lua script must validate cleanly");

    let missing = LuaRuntime::validate_file(&script_path, "does_not_exist").unwrap_err();
    assert!(matches!(missing, LuaError::FunctionNotFound { .. }));

    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let active_window = shared_active_window(ActiveWindow::with_defaults("firefox", "Firefox"));

    let ctx = LuaContext {
        sink: sink.clone(),
        clipboard,
        active_window,
        default_inject_mode: InjectMode::Auto,
        cancel: CancellationToken::new(),
    };

    LuaRuntime::execute_file(&script_path, "on_macro_trigger", ctx)
        .await
        .expect("example Lua macro must run cleanly");

    let events = sink.events();
    assert!(events.contains(&InputEvent::MouseMove { dx: 10, dy: -5 }));
    assert!(events.contains(&InputEvent::MouseMove { dx: -10, dy: 5 }));
    assert!(events.contains(&InputEvent::key_down(KeyCode::LCtrl)));
    assert!(events.contains(&InputEvent::key_down(KeyCode::A)));
    assert!(events.contains(&InputEvent::key_down(KeyCode::H)));
    assert!(events.contains(&InputEvent::key_down(KeyCode::I)));
}

#[tokio::test]
async fn lua_runtime_sandbox_blocks_os_and_io() {
    let ctx = LuaContext {
        sink: Arc::new(MockInputSink::new()),
        clipboard: Arc::new(MockClipboard::default()),
        active_window: shared_active_window(ActiveWindow::default()),
        default_inject_mode: InjectMode::Auto,
        cancel: CancellationToken::new(),
    };

    let src = r#"
function check_sandbox()
    assert(os == nil, "os library must be disabled in sandbox")
    assert(io == nil, "io library must be disabled in sandbox")
    assert(debug == nil, "debug library must be disabled in sandbox")
end
"#;

    LuaRuntime::execute_source(src, "sandbox_test.lua", "check_sandbox", ctx)
        .await
        .expect("sandbox assertions must pass");
}

#[test]
fn per_app_hotkey_matches_only_target_app_id() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["LAlt", "1"]
app_id = "firefox"
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    // Active window = kitty -> hotkey must NOT trigger
    sm.set_active_window(ActiveWindow::with_defaults("kitty", "bash"));
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    assert_eq!(
        out,
        EngineOutput::Actions {
            emit: vec![InputEvent::key_down(KeyCode::Num1)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
    let _ = sm.process_event(InputEvent::key_up(KeyCode::Num1), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LAlt), now);

    // Active window = firefox -> hotkey MUST trigger and suppress Num1
    sm.set_active_window(ActiveWindow::with_defaults("firefox", "Mozilla Firefox"));
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert!(emit.is_empty());
            assert_eq!(macros.len(), 1);
            assert_eq!(macros[0], vec![CompiledMacroAction::SendKeys(vec![KeyCode::F5])]);
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
}

#[tokio::test]
async fn direct_typing_emits_separate_sync_frames_and_paces_backspaces_and_keys() {
    use waykey_core::engine::{KEY_EVENT_DELAY, POST_BACKSPACE_DELAY, SHIFT_MODIFIER_DELAY};

    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());
    let cancel = CancellationToken::new();

    let expansion = HotstringExpansion {
        backspaces: 4,
        replacement: "By the way".to_string(),
        inject_mode: InjectMode::Type,
    };

    let start = Instant::now();
    play_hotstring_expansion(
        expansion,
        sink.clone(),
        clipboard,
        ActiveWindow::with_defaults("firefox", "Firefox"),
        cancel,
    )
    .await
    .unwrap();
    let elapsed = start.elapsed();

    // Every emitted key event must be paired with its own SYN_REPORT frame.
    let events = sink.events();
    assert!(!events.is_empty());
    let (pairs, remainder) = events.as_chunks::<2>();
    assert!(remainder.is_empty());
    for pair in pairs {
        assert!(matches!(pair[0], InputEvent::Key { .. }));
        assert_eq!(pair[1], InputEvent::Sync);
    }
    assert!(sink.pressed_keys().is_empty());

    // Minimum expected pacing:
    // 4 backspaces -> 7 * KEY_EVENT_DELAY + POST_BACKSPACE_DELAY
    // 10 chars (1 shifted 'B') -> 19 * KEY_EVENT_DELAY + 2 * SHIFT_MODIFIER_DELAY
    let min_expected = KEY_EVENT_DELAY * 26 + POST_BACKSPACE_DELAY + SHIFT_MODIFIER_DELAY * 2;
    assert!(
        elapsed >= min_expected.saturating_sub(Duration::from_millis(10)),
        "expected paced typing to take at least ~{min_expected:?}, took {elapsed:?}"
    );
}

#[tokio::test]
async fn clipboard_paste_chord_respects_settle_chord_and_restore_delays() {
    use waykey_core::engine::{
        CLIPBOARD_RESTORE_DELAY, CLIPBOARD_SETTLE_DELAY, PASTE_CHORD_STEP_DELAY,
    };

    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("prev-clip")));
    let cancel = CancellationToken::new();

    let expansion = HotstringExpansion {
        backspaces: 0,
        replacement: "¯\\_(ツ)_/¯".to_string(),
        inject_mode: InjectMode::Clipboard,
    };

    let start = Instant::now();
    play_hotstring_expansion(
        expansion,
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("org.kde.konsole", "Konsole"),
        cancel,
    )
    .await
    .unwrap();
    let elapsed = start.elapsed();

    // Verify exact paste chord framing: LCtrl down, LShift down, V down, V up, LShift up, LCtrl up,
    // each terminated with its own Sync.
    assert_eq!(
        sink.events(),
        vec![
            InputEvent::key_down(KeyCode::LCtrl),
            InputEvent::Sync,
            InputEvent::key_down(KeyCode::LShift),
            InputEvent::Sync,
            InputEvent::key_down(KeyCode::V),
            InputEvent::Sync,
            InputEvent::key_up(KeyCode::V),
            InputEvent::Sync,
            InputEvent::key_up(KeyCode::LShift),
            InputEvent::Sync,
            InputEvent::key_up(KeyCode::LCtrl),
            InputEvent::Sync,
        ]
    );
    assert!(sink.pressed_keys().is_empty());
    assert_eq!(
        clipboard.ops(),
        vec![
            ClipboardOp::Get,
            ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
            ClipboardOp::Set("prev-clip".to_string()),
        ]
    );
    assert_eq!(clipboard.current().as_deref(), Some("prev-clip"));

    let min_expected =
        CLIPBOARD_SETTLE_DELAY + PASTE_CHORD_STEP_DELAY * 3 + CLIPBOARD_RESTORE_DELAY;
    assert!(
        elapsed >= min_expected.saturating_sub(Duration::from_millis(10)),
        "expected clipboard paste-and-restore to take at least ~{min_expected:?}, took {elapsed:?}"
    );
}
