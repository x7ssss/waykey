use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use waykey_core::config::{CompiledConfig, CompiledMacroAction, ConfigError, InjectMode};
use waykey_core::engine::{play_hotstring_expansion, play_macro};
use waykey_core::{
    is_pointer_only_device, is_terminal_app_id, is_virtual_waykey_device, matches_app_id,
    shared_active_window, should_grab_device, should_grab_device_with_options, ActiveWindow,
    ClipboardOp, DeviceInfo, EngineOutput, HotstringExpansion, InputEvent, InputSink, KeyCode,
    KeyState, KillSwitchDetector, LuaContext, LuaError, LuaRuntime, MockClipboard, MockInputSink,
    StateMachine, XkbTracker, VIRTUAL_DEVICE_NAME, VIRTUAL_PRODUCT_ID, VIRTUAL_VENDOR_ID,
};

// ---------------------------------------------------------------------------
// 1. Config Parser & Validator Tests
// ---------------------------------------------------------------------------

#[test]
fn parse_default_example_config_succeeds() {
    let example_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/default_config.toml");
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
    assert!(matches!(
        err,
        ConfigError::DuplicateRemap(KeyCode::CapsLock)
    ));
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
        supports_abs_pointer_or_gamepad: false,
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
    assert!(should_grab_device(
        &keyboard,
        &["keychron".to_string()],
        &[]
    ));
    assert!(!should_grab_device(
        &keyboard,
        &["logitech".to_string()],
        &[]
    ));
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
        supports_abs_pointer_or_gamepad: false,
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
        supports_abs_pointer_or_gamepad: false,
    };
    assert!(!should_grab_device(&sensor, &[], &[]));
}

#[test]
fn device_filter_excludes_touchpads_touchscreens_tablets_gamepads_and_power_buttons_by_default() {
    let touchpad = DeviceInfo {
        path: PathBuf::from("/dev/input/event4"),
        name: "ELAN0676:00 04F3:3195 Touchpad".to_string(),
        vendor: 0x04f3,
        product: 0x3195,
        supports_keys: true,
        supports_keyboard_keys: false,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: true,
    };
    assert!(!should_grab_device(&touchpad, &[], &[]));
    assert!(!should_grab_device_with_options(&touchpad, &[], &[], true));
    // Explicit include_devices override still works.
    assert!(should_grab_device(
        &touchpad,
        &["touchpad".to_string()],
        &[]
    ));
    // Explicit exclude_devices takes precedence over include_devices.
    assert!(!should_grab_device(
        &touchpad,
        &["touchpad".to_string()],
        &["elan".to_string()]
    ));

    let gamepad = DeviceInfo {
        path: PathBuf::from("/dev/input/event5"),
        name: "Sony Interactive Entertainment DualSense Wireless Controller".to_string(),
        vendor: 0x054c,
        product: 0x0ce6,
        supports_keys: true,
        supports_keyboard_keys: false,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: true,
    };
    assert!(!should_grab_device(&gamepad, &[], &[]));

    // Even a hybrid tablet/gamepad that claims keyboard keys + EV_ABS must be excluded by default.
    let tablet_with_keys = DeviceInfo {
        path: PathBuf::from("/dev/input/event6"),
        name: "Wacom Intuos Pro Pen".to_string(),
        vendor: 0x056a,
        product: 0x0357,
        supports_keys: true,
        supports_keyboard_keys: true,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: true,
    };
    assert!(!should_grab_device(&tablet_with_keys, &[], &[]));

    // Non-keyboard key devices (e.g. Power Button / Consumer Control) must NOT be grabbed by default.
    let power_button = DeviceInfo {
        path: PathBuf::from("/dev/input/event7"),
        name: "Power Button".to_string(),
        vendor: 0x0000,
        product: 0x0001,
        supports_keys: true,
        supports_keyboard_keys: false,
        supports_relative: false,
        supports_abs_pointer_or_gamepad: false,
    };
    assert!(!should_grab_device(&power_button, &[], &[]));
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
fn tap_hold_press_default_resolves_fast_chord_capslock_60ms_plus_c_as_ctrl_c() {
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
    assert_eq!(
        cfg.remaps.get(&KeyCode::CapsLock).unwrap().tap_hold_mode,
        waykey_core::TapHoldMode::TapHoldPress
    );

    let mut sm = StateMachine::new(cfg);
    let t0 = Instant::now();

    // Press CapsLock -> pending, nothing emitted yet.
    assert_eq!(
        sm.process_event(InputEvent::key_down(KeyCode::CapsLock), t0),
        EngineOutput::Actions {
            emit: vec![],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );

    // 60ms later (well under 180ms threshold), press C -> immediately promotes CapsLock to LCtrl
    // and emits LCtrl down BEFORE C down.
    assert_eq!(
        sm.process_event(
            InputEvent::key_down(KeyCode::C),
            t0 + Duration::from_millis(60)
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

    // Release C, then release CapsLock -> C up, LCtrl up.
    assert_eq!(
        sm.process_event(
            InputEvent::key_up(KeyCode::C),
            t0 + Duration::from_millis(90)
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
            t0 + Duration::from_millis(110)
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
fn tap_hold_overlapping_fast_typing_preserves_original_letter_order_fj() {
    for mode in ["tap-hold-release", "tap-hold-timeout"] {
        let toml = format!(
            r#"
[[remaps]]
from = "F"
to = "F"
hold = "LShift"
tap_timeout_ms = 180
tap_hold_mode = "{mode}"
"#
        );
        let cfg = CompiledConfig::from_toml_str(&toml).unwrap();
        let mut sm = StateMachine::new(cfg);
        let t0 = Instant::now();

        let mut emitted = Vec::new();
        let sequence = [
            (InputEvent::key_down(KeyCode::F), 0),
            (InputEvent::key_down(KeyCode::J), 40),
            (InputEvent::key_up(KeyCode::F), 80),
            (InputEvent::key_up(KeyCode::J), 110),
        ];

        for (ev, ms) in sequence {
            if let EngineOutput::Actions { emit, .. } =
                sm.process_event(ev, t0 + Duration::from_millis(ms))
            {
                emitted.extend(emit);
            }
        }

        assert_eq!(
            emitted,
            vec![
                InputEvent::key_down(KeyCode::F),
                InputEvent::key_up(KeyCode::F),
                InputEvent::key_down(KeyCode::J),
                InputEvent::key_up(KeyCode::J),
            ],
            "overlapping 'fj' in {mode} mode must output 'fj', never 'jf'"
        );
    }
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
            assert_eq!(
                emit,
                vec![
                    InputEvent::key_down(KeyCode::F24),
                    InputEvent::key_up(KeyCode::F24),
                ],
                "trigger key press must be suppressed and dummy F24 tap injected for bare LAlt"
            );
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

#[test]
fn hotkey_exact_modifier_matching_ignores_extra_modifiers() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["LAlt", "1"]
actions = [{ type = "send_keys", keys = ["F5"] }]
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    // Hold Ctrl + Shift + Alt + 1 -> must NOT fire LAlt+1; Num1 passes through untouched.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LCtrl), now);
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LShift), now);
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    assert_eq!(
        out,
        EngineOutput::Actions {
            emit: vec![InputEvent::key_down(KeyCode::Num1)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        },
        "Alt+1 must NOT fire when Ctrl+Shift+Alt+1 is held"
    );
    let _ = sm.process_event(InputEvent::key_up(KeyCode::Num1), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LAlt), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LShift), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LCtrl), now);

    // Hold ONLY LAlt + 1 -> MUST fire.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert_eq!(macros.len(), 1);
            assert!(!emit.contains(&InputEvent::key_down(KeyCode::Num1)));
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
}

#[test]
fn suppressed_super_and_alt_hotkeys_inject_dummy_f24_tap_but_ctrl_or_unsuppressed_do_not() {
    let cfg = CompiledConfig::from_toml_str(
        r#"
[[hotkeys]]
keys = ["LSuper", "E"]
suppress = true
actions = [{ type = "send_keys", keys = ["F1"] }]

[[hotkeys]]
keys = ["LAlt", "E"]
suppress = true
actions = [{ type = "send_keys", keys = ["F2"] }]

[[hotkeys]]
keys = ["LSuper", "W"]
suppress = false
actions = [{ type = "send_keys", keys = ["F3"] }]

[[hotkeys]]
keys = ["LCtrl", "E"]
suppress = true
actions = [{ type = "send_keys", keys = ["F4"] }]
"#,
    )
    .unwrap();
    let mut sm = StateMachine::new(cfg);
    let now = Instant::now();

    // 1. Suppressed LSuper+E -> suppresses E and injects F24 down/up dummy tap.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LSuper), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::E), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert_eq!(
                emit,
                vec![
                    InputEvent::key_down(KeyCode::F24),
                    InputEvent::key_up(KeyCode::F24),
                ]
            );
            assert_eq!(macros.len(), 1);
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
    let _ = sm.process_event(InputEvent::key_up(KeyCode::E), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LSuper), now);

    // 2. Suppressed LAlt+E -> suppresses E and injects F24 down/up dummy tap.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::E), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert_eq!(
                emit,
                vec![
                    InputEvent::key_down(KeyCode::F24),
                    InputEvent::key_up(KeyCode::F24),
                ]
            );
            assert_eq!(macros.len(), 1);
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
    let _ = sm.process_event(InputEvent::key_up(KeyCode::E), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LAlt), now);

    // 3. Unsuppressed LSuper+W -> forwards W directly without dummy F24 tap.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LSuper), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::W), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert_eq!(emit, vec![InputEvent::key_down(KeyCode::W)]);
            assert_eq!(macros.len(), 1);
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
    let _ = sm.process_event(InputEvent::key_up(KeyCode::W), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LSuper), now);

    // 4. Suppressed LCtrl+E (no Super/Alt held) -> suppresses E without dummy F24 tap.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LCtrl), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::E), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert!(emit.is_empty());
            assert_eq!(macros.len(), 1);
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }
    let _ = sm.process_event(InputEvent::key_up(KeyCode::E), now);
    let _ = sm.process_event(InputEvent::key_up(KeyCode::LCtrl), now);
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
        tracker
            .feed_key(KeyCode::Semicolon, KeyState::Pressed)
            .as_deref(),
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
    assert!(is_terminal_app_id("org.codeberg.dnkl.foot", &defaults));
    assert!(is_terminal_app_id("com.raphamorim.rio", &defaults));
    assert!(!is_terminal_app_id("firefox", &defaults));
    assert!(!is_terminal_app_id("code", &defaults));
    assert!(!is_terminal_app_id("football", &defaults));
    assert!(!is_terminal_app_id("barefoot", &defaults));
    assert!(!is_terminal_app_id("scenario", &defaults));
    assert!(!is_terminal_app_id("curio", &defaults));
    assert!(!is_terminal_app_id("", &defaults));

    // Exact case-insensitive, reverse-DNS suffix, and explicit glob matching.
    assert!(matches_app_id("Foot", "foot"));
    assert!(matches_app_id("org.mozilla.firefox", "firefox"));
    assert!(!matches_app_id("firefox-esr", "firefox"));
    assert!(matches_app_id("firefox-esr", "firefox*"));
    assert!(matches_app_id("org.mozilla.firefox", "*firefox"));
    assert!(matches_app_id("foot", "fo?t"));
    assert!(!matches_app_id("football", "foot"));
    assert!(!matches_app_id("scenario", "rio"));
}

// ---------------------------------------------------------------------------
// 6. Stage 4: Embedded Lua 5.4 Runtime & Per-App Hotkey Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lua_runtime_executes_example_window_macros_script() {
    let script_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/scripts/window_macros.lua");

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
    assert(require == nil, "require must be disabled in sandbox")
    assert(dofile == nil, "dofile must be disabled in sandbox")
    assert(loadfile == nil, "loadfile must be disabled in sandbox")
    assert(load == nil, "load must be disabled in sandbox")
    assert(collectgarbage == nil, "collectgarbage must be disabled in sandbox")
    assert(string.dump == nil, "string.dump must be disabled in sandbox")
    assert(string.upper("ok") == "OK", "safe string utilities must remain available")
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

    // Active window = firefox -> hotkey MUST trigger, suppress Num1, and inject dummy F24 tap
    sm.set_active_window(ActiveWindow::with_defaults("firefox", "Mozilla Firefox"));
    let _ = sm.process_event(InputEvent::key_down(KeyCode::LAlt), now);
    let out = sm.process_event(InputEvent::key_down(KeyCode::Num1), now);
    match out {
        EngineOutput::Actions { emit, macros, .. } => {
            assert_eq!(
                emit,
                vec![
                    InputEvent::key_down(KeyCode::F24),
                    InputEvent::key_up(KeyCode::F24),
                ]
            );
            assert_eq!(macros.len(), 1);
            assert_eq!(
                macros[0],
                vec![CompiledMacroAction::SendKeys(vec![KeyCode::F5])]
            );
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

#[tokio::test]
async fn clipboard_paste_chord_releases_held_shift_alt_super_and_restores_them() {
    use waykey_core::engine::inject_text;

    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("prev")));

    // Simulate user physically holding LShift and LAlt when paste triggers.
    sink.emit(InputEvent::key_down(KeyCode::LShift)).unwrap();
    sink.emit(InputEvent::key_down(KeyCode::LAlt)).unwrap();
    sink.clear();

    inject_text(
        "hello",
        InjectMode::Clipboard,
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let key_events: Vec<InputEvent> = sink
        .events()
        .into_iter()
        .filter(|ev| matches!(ev, InputEvent::Key { .. }))
        .collect();

    assert_eq!(
        key_events,
        vec![
            // Temporarily release interfering modifiers before paste chord
            InputEvent::key_up(KeyCode::LShift),
            InputEvent::key_up(KeyCode::LAlt),
            // Clean Ctrl+V paste chord
            InputEvent::key_down(KeyCode::LCtrl),
            InputEvent::key_down(KeyCode::V),
            InputEvent::key_up(KeyCode::V),
            InputEvent::key_up(KeyCode::LCtrl),
            // Restore physically held modifiers cleanly
            InputEvent::key_down(KeyCode::LShift),
            InputEvent::key_down(KeyCode::LAlt),
        ]
    );
    assert!(sink.pressed_keys().contains(&KeyCode::LShift));
    assert!(sink.pressed_keys().contains(&KeyCode::LAlt));
    assert!(!sink.pressed_keys().contains(&KeyCode::LCtrl));
}

#[tokio::test]
async fn clipboard_hotstring_does_not_erase_trigger_when_wl_copy_fails_or_clipboard_is_sensitive() {
    use waykey_core::{ClipboardError, ClipboardSnapshot, TextInjectError};

    // 1. wl-copy failure/timeout -> zero backspaces emitted!
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("original")));
    clipboard.set_fail_on_write(Some("wl-copy timed out".to_string()));

    let exp = HotstringExpansion {
        backspaces: 6,
        replacement: "¯\\_(ツ)_/¯".to_string(),
        inject_mode: InjectMode::Clipboard,
    };

    let err = play_hotstring_expansion(
        exp.clone(),
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        TextInjectError::Clipboard(ClipboardError::Timeout(_))
    ));
    assert!(
        sink.events().is_empty(),
        "must not emit backspaces when wl-copy fails or times out"
    );
    assert_eq!(clipboard.current().as_deref(), Some("original"));

    // 2. Sensitive password-manager clipboard -> zero backspaces, clipboard untouched!
    let sink2 = Arc::new(MockInputSink::new());
    let sensitive_clip = Arc::new(MockClipboard::with_sensitive());
    let err2 = play_hotstring_expansion(
        exp,
        sink2.clone(),
        sensitive_clip.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err2,
        TextInjectError::Clipboard(ClipboardError::SensitiveClipboard)
    ));
    assert!(
        sink2.events().is_empty(),
        "must not erase trigger when clipboard holds sensitive password-manager data"
    );
    assert_eq!(
        sensitive_clip.current_snapshot(),
        ClipboardSnapshot::Sensitive
    );
}

#[tokio::test]
async fn clipboard_hotstring_preserves_binary_image_png_snapshot() {
    use waykey_core::ClipboardSnapshot;

    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::with_binary("image/png", png_bytes.clone()));

    let exp = HotstringExpansion {
        backspaces: 4,
        replacement: "expanded".to_string(),
        inject_mode: InjectMode::Clipboard,
    };

    play_hotstring_expansion(
        exp,
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(
        clipboard.current_snapshot(),
        ClipboardSnapshot::Binary {
            mime_type: "image/png".to_string(),
            data: png_bytes,
        }
    );
}

#[tokio::test]
async fn non_us_layout_blocks_cyrillic_false_triggers_and_falls_back_to_clipboard() {
    use waykey_core::engine::inject_text_with_layout;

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

    // Switch dynamically to Bulgarian Cyrillic layout ("bg", "phonetic").
    sm.set_keyboard_layout("bg", "phonetic");
    assert!(!sm.is_us_qwerty());

    // Typing the same physical keys as ":btw " under Cyrillic must NOT false-trigger Latin ":btw".
    assert!(tap_shifted(&mut sm, KeyCode::Semicolon, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::B, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::T, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::W, now).is_empty());
    assert!(
        tap_key(&mut sm, KeyCode::Space, now).is_empty(),
        "Cyrillic keystrokes must never false-trigger Latin hotstrings"
    );

    // Switch back to US QWERTY -> ":btw " matches again and uses Auto/fast path.
    sm.set_keyboard_layout("us", "");
    assert!(sm.is_us_qwerty());
    assert!(tap_shifted(&mut sm, KeyCode::Semicolon, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::B, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::T, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::W, now).is_empty());
    let exp = tap_key(&mut sm, KeyCode::Space, now);
    assert_eq!(exp.len(), 1);
    assert_eq!(exp[0].inject_mode, InjectMode::Auto);

    // On a non-US layout (is_us_qwerty = false), even short ASCII text in Type/Auto mode
    // must automatically fall back to clipboard paste instead of hardcoded US scancodes.
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::new(Some("orig")));
    inject_text_with_layout(
        "hi",
        InjectMode::Type,
        sink.clone(),
        clipboard.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        false,
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(
        clipboard.ops(),
        vec![
            ClipboardOp::Get,
            ClipboardOp::Set("hi".to_string()),
            ClipboardOp::Set("orig".to_string()),
        ]
    );
    assert!(sink
        .events()
        .contains(&InputEvent::key_down(KeyCode::LCtrl)));
    assert!(sink.events().contains(&InputEvent::key_down(KeyCode::V)));
    assert!(!sink.events().contains(&InputEvent::key_down(KeyCode::H)));
}

#[tokio::test]
async fn clipboard_hotstrings_never_self_lockout_on_empty_or_plain_clipboard() {
    use waykey_core::ClipboardSnapshot;

    // 1. Empty initial clipboard: set_temporary_text marks clipboard Sensitive (simulating
    //    `wl-copy --sensitive`), and restore_snapshot(Empty) must clear it so a second
    //    hotstring does NOT fail with SensitiveClipboard.
    let sink = Arc::new(MockInputSink::new());
    let empty_clip = Arc::new(MockClipboard::default());
    let exp = HotstringExpansion {
        backspaces: 6,
        replacement: "¯\\_(ツ)_/¯".to_string(),
        inject_mode: InjectMode::Clipboard,
    };

    play_hotstring_expansion(
        exp.clone(),
        sink.clone(),
        empty_clip.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .expect("first clipboard hotstring from empty clipboard must succeed");

    assert_eq!(empty_clip.current_snapshot(), ClipboardSnapshot::Empty);
    assert_eq!(
        empty_clip.ops(),
        vec![
            ClipboardOp::Get,
            ClipboardOp::Set("¯\\_(ツ)_/¯".to_string()),
            ClipboardOp::Clear,
        ]
    );

    play_hotstring_expansion(
        exp.clone(),
        sink.clone(),
        empty_clip.clone(),
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .expect("second clipboard hotstring must not self-lockout");

    assert_eq!(empty_clip.current_snapshot(), ClipboardSnapshot::Empty);

    // 2. Plain text initial clipboard: restored without sensitive hint so consecutive
    //    hotstrings continue working seamlessly.
    let text_clip = Arc::new(MockClipboard::new(Some("user text")));
    for _ in 0..2 {
        play_hotstring_expansion(
            exp.clone(),
            sink.clone(),
            text_clip.clone(),
            ActiveWindow::with_defaults("firefox", "Firefox"),
            CancellationToken::new(),
        )
        .await
        .expect("consecutive clipboard hotstrings from plain text must succeed");
        assert_eq!(text_clip.current().as_deref(), Some("user text"));
    }
}

#[test]
fn hotstring_word_boundary_suppresses_trigger_key_repeats_until_released() {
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

    // Type ":btw"
    assert!(tap_shifted(&mut sm, KeyCode::Semicolon, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::B, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::T, now).is_empty());
    assert!(tap_key(&mut sm, KeyCode::W, now).is_empty());

    // Press Space (without releasing yet) -> triggers hotstring.
    let out = sm.process_event(InputEvent::key_down(KeyCode::Space), now);
    match out {
        EngineOutput::Actions {
            emit, hotstrings, ..
        } => {
            assert_eq!(emit, vec![InputEvent::key_down(KeyCode::Space)]);
            assert_eq!(hotstrings.len(), 1);
            assert_eq!(hotstrings[0].replacement, "by the way ");
        }
        EngineOutput::KillSwitchTriggered => panic!("unexpected kill switch"),
    }

    // Held Spacebar sends key-repeat events (EV_KEY value == 2) -> MUST be suppressed!
    for _ in 0..3 {
        assert_eq!(
            sm.process_event(
                InputEvent::Key {
                    code: KeyCode::Space,
                    state: KeyState::Repeat,
                },
                now
            ),
            EngineOutput::Actions {
                emit: vec![],
                macros: vec![],
                lua_calls: vec![],
                hotstrings: vec![],
            },
            "trigger key repeats must be suppressed while held after hotstring trigger"
        );
    }

    // Releasing Space MUST pass through cleanly so Space never gets stuck.
    assert_eq!(
        sm.process_event(InputEvent::key_up(KeyCode::Space), now),
        EngineOutput::Actions {
            emit: vec![InputEvent::key_up(KeyCode::Space)],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );

    // Subsequent fresh Space press + repeat MUST work normally again.
    let _ = sm.process_event(InputEvent::key_down(KeyCode::Space), now);
    assert_eq!(
        sm.process_event(
            InputEvent::Key {
                code: KeyCode::Space,
                state: KeyState::Repeat,
            },
            now
        ),
        EngineOutput::Actions {
            emit: vec![InputEvent::Key {
                code: KeyCode::Space,
                state: KeyState::Repeat,
            }],
            macros: vec![],
            lua_calls: vec![],
            hotstrings: vec![],
        }
    );
}

#[tokio::test]
async fn direct_typing_releases_held_space_before_typing_space_in_replacement() {
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());

    // Simulate user physically holding Spacebar when `:btw ` expansion begins.
    sink.emit(InputEvent::key_down(KeyCode::Space)).unwrap();
    sink.clear();
    assert!(sink.is_key_pressed(KeyCode::Space));

    let expansion = HotstringExpansion {
        backspaces: 5,
        replacement: "by the way ".to_string(),
        inject_mode: InjectMode::Auto,
    };

    play_hotstring_expansion(
        expansion,
        sink.clone(),
        clipboard,
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // Find the first Space event emitted during typing — it MUST be a key_up (releasing the
    // held trigger Space) followed by a key_down (so Linux uinput does not drop the space
    // between "by" and "the").
    let space_events: Vec<KeyState> = sink
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            InputEvent::Key {
                code: KeyCode::Space,
                state,
            } => Some(state),
            _ => None,
        })
        .collect();

    assert_eq!(
        space_events,
        vec![
            KeyState::Released, // releases held trigger Space before first typed Space
            KeyState::Pressed,
            KeyState::Released, // "by "
            KeyState::Pressed,
            KeyState::Released, // "the "
            KeyState::Pressed,
            KeyState::Released, // "way "
        ]
    );
}

#[tokio::test]
async fn direct_typing_releases_held_modifiers_before_backspaces_and_typing() {
    let sink = Arc::new(MockInputSink::new());
    let clipboard = Arc::new(MockClipboard::default());

    // Simulate user still physically holding LShift (e.g. after typing immediate trigger "!!")
    // plus LCtrl when the expansion begins.
    sink.emit(InputEvent::key_down(KeyCode::LShift)).unwrap();
    sink.emit(InputEvent::key_down(KeyCode::LCtrl)).unwrap();
    sink.clear();
    assert_eq!(
        sink.pressed_modifiers(),
        vec![KeyCode::LCtrl, KeyCode::LShift]
    );

    let expansion = HotstringExpansion {
        backspaces: 2,
        replacement: "ok".to_string(),
        inject_mode: InjectMode::Auto,
    };

    play_hotstring_expansion(
        expansion,
        sink.clone(),
        clipboard,
        ActiveWindow::with_defaults("firefox", "Firefox"),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let key_events: Vec<InputEvent> = sink
        .events()
        .into_iter()
        .filter(|ev| matches!(ev, InputEvent::Key { .. }))
        .collect();

    assert_eq!(
        key_events,
        vec![
            InputEvent::key_up(KeyCode::LCtrl),
            InputEvent::key_up(KeyCode::LShift),
            InputEvent::key_down(KeyCode::Backspace),
            InputEvent::key_up(KeyCode::Backspace),
            InputEvent::key_down(KeyCode::Backspace),
            InputEvent::key_up(KeyCode::Backspace),
            InputEvent::key_down(KeyCode::O),
            InputEvent::key_up(KeyCode::O),
            InputEvent::key_down(KeyCode::K),
            InputEvent::key_up(KeyCode::K),
        ]
    );
    assert!(sink.pressed_modifiers().is_empty());
}

#[test]
fn default_config_path_prefers_xdg_then_home_then_none() {
    use std::path::PathBuf;
    use waykey_core::default_config_path_from;

    assert_eq!(
        default_config_path_from(Some("/custom/xdg"), Some("/home/alice")),
        Some(PathBuf::from("/custom/xdg/waykey/config.toml"))
    );
    assert_eq!(
        default_config_path_from(Some("   "), Some("/home/alice")),
        Some(PathBuf::from("/home/alice/.config/waykey/config.toml"))
    );
    assert_eq!(
        default_config_path_from(None, Some("/home/alice")),
        Some(PathBuf::from("/home/alice/.config/waykey/config.toml"))
    );
    assert_eq!(default_config_path_from(None, None), None);
}
