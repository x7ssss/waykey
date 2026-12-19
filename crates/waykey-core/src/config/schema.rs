use serde::{Deserialize, Serialize};

/// Default tap-hold threshold in milliseconds.
pub const DEFAULT_TAP_TIMEOUT_MS: u64 = 180;

/// Default list of terminal emulator `app_id`s that require `Ctrl+Shift+V` for clipboard paste.
pub const DEFAULT_TERMINAL_APP_IDS: &[&str] = &[
    "kitty",
    "Alacritty",
    "foot",
    "wezterm",
    "ghostty",
    "konsole",
    "gnome-terminal",
    "rio",
];

/// Text injection strategy for hotstrings and `type_text` actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InjectMode {
    /// Fast ASCII typing for short ASCII strings (<= 16 chars); clipboard paste for Unicode/long strings.
    #[default]
    Auto,
    /// Always type via virtual `uinput` keycodes (falls back to clipboard only for non-ASCII chars).
    Type,
    /// Always inject via Wayland clipboard save -> paste -> restore.
    Clipboard,
}

/// Root TOML configuration structure for WayKey.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub remaps: Vec<RemapRule>,
    #[serde(default)]
    pub hotstrings: Vec<HotstringRule>,
    #[serde(default)]
    pub hotkeys: Vec<HotkeyRule>,
}

/// Global daemon settings under `[general]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
    /// Additional user-configured kill-switch chord.
    /// Note: `LCtrl + Space + Esc` is ALWAYS active as a hardcoded emergency fallback.
    #[serde(default = "default_kill_switch")]
    pub kill_switch: Vec<String>,
    /// Optional device name substrings to include (empty = grab all eligible keyboards/mice).
    #[serde(default)]
    pub include_devices: Vec<String>,
    /// Optional device name substrings to exclude (takes precedence over `include_devices`).
    #[serde(default)]
    pub exclude_devices: Vec<String>,
    /// Default injection mode for hotstrings (`"auto"`, `"type"`, `"clipboard"`).
    #[serde(default)]
    pub default_hotstring_mode: InjectMode,
    /// Known terminal emulator `app_id`s that paste with `Ctrl+Shift+V` instead of `Ctrl+V`.
    #[serde(default = "default_terminal_app_ids")]
    pub terminal_app_ids: Vec<String>,
    /// Optional XKB layout name (e.g. `"us"`, `"de"`). Defaults to `"us"` if unset.
    #[serde(default)]
    pub xkb_layout: Option<String>,
    /// Optional XKB layout variant (e.g. `"intl"`, `"dvorak"`).
    #[serde(default)]
    pub xkb_variant: Option<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            kill_switch: default_kill_switch(),
            include_devices: Vec::new(),
            exclude_devices: Vec::new(),
            default_hotstring_mode: InjectMode::Auto,
            terminal_app_ids: default_terminal_app_ids(),
            xkb_layout: None,
            xkb_variant: None,
        }
    }
}

fn default_kill_switch() -> Vec<String> {
    vec!["LCtrl".to_string(), "Space".to_string(), "Esc".to_string()]
}

fn default_terminal_app_ids() -> Vec<String> {
    DEFAULT_TERMINAL_APP_IDS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Resolution strategy for dual-function tap-hold remaps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapHoldMode {
    /// Immediately resolve as HOLD if any other key is pressed while the tap-hold key is pending
    /// (default). Ensures fast modifier chords like `CapsLock+C` under `tap_timeout_ms` reliably
    /// emit `Ctrl+C`.
    #[default]
    TapHoldPress,
    /// Resolve as HOLD if another key is both pressed and released while the tap-hold key is held
    /// (nested), or when `tap_timeout_ms` expires. Overlapping rollover (e.g. `"fj"`) resolves as
    /// TAP and preserves original key order.
    TapHoldRelease,
    /// Resolve as HOLD only when `tap_timeout_ms` expires. Any release before the timeout resolves
    /// as TAP while buffering overlapping key presses to preserve original letter order.
    TapHoldTimeout,
}

/// 1:1 key remap or dual-function tap-hold rule under `[[remaps]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemapRule {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub hold: Option<String>,
    #[serde(default = "default_tap_timeout_ms")]
    pub tap_timeout_ms: u64,
    #[serde(default)]
    pub tap_hold_mode: TapHoldMode,
}

fn default_tap_timeout_ms() -> u64 {
    DEFAULT_TAP_TIMEOUT_MS
}

/// Text expansion rule under `[[hotstrings]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotstringRule {
    pub trigger: String,
    pub replace: String,
    #[serde(default)]
    pub immediate: bool,
    #[serde(default)]
    pub match_case: bool,
    #[serde(default)]
    pub inject_mode: Option<InjectMode>,
}

/// Chorded hotkey triggering a timed key/mouse macro or Lua script under `[[hotkeys]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HotkeyRule {
    pub keys: Vec<String>,
    /// Optional per-application filter (case-insensitive substring/exact match on `ActiveWindow.app_id`).
    #[serde(default)]
    pub app_id: Option<String>,
    /// Declarative macro actions to execute (optional when `lua_file` is set).
    #[serde(default)]
    pub actions: Vec<MacroAction>,
    /// Optional path to a Lua 5.4 script (resolved relative to the config file directory).
    #[serde(default)]
    pub lua_file: Option<String>,
    /// Lua global function name to invoke (defaults to `"main"` when `lua_file` is set).
    #[serde(default)]
    pub lua_func: Option<String>,
    #[serde(default = "default_suppress")]
    pub suppress: bool,
}

fn default_suppress() -> bool {
    true
}

/// Mouse button names accepted in macro actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Side,
    Extra,
}

/// Declarative macro action executed when a hotkey triggers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MacroAction {
    /// Press all keys in order, then release them in reverse order.
    SendKeys { keys: Vec<String> },
    /// Press and hold a single key.
    KeyDown { key: String },
    /// Release a single key.
    KeyUp { key: String },
    /// Non-blocking delay in milliseconds.
    SleepMs { ms: u64 },
    /// Inject UTF-8 text using smart ASCII/clipboard routing.
    TypeText { text: String },
    /// Relative pointer movement.
    MouseMove { dx: i32, dy: i32 },
    /// Press and release a mouse button.
    MouseClick { button: MouseButton },
    /// Relative vertical scroll wheel movement.
    MouseWheel { delta: i32 },
}
