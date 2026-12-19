use crate::config::schema::{
    Config, InjectMode, MacroAction, MouseButton, TapHoldMode, DEFAULT_TERMINAL_APP_IDS,
};
use crate::keycodes::{KeyCode, KeyParseError};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;

static TMP_CONFIG_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the default user configuration path (`$XDG_CONFIG_HOME/waykey/config.toml`,
/// falling back to `$HOME/.config/waykey/config.toml`), or `None` if neither variable is set.
pub fn default_config_path() -> Option<PathBuf> {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    let home = std::env::var("HOME").ok();
    default_config_path_from(xdg.as_deref(), home.as_deref())
}

/// Pure helper for [`default_config_path`] so path resolution is unit-testable without mutating
/// process environment variables.
pub fn default_config_path_from(
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("waykey/config.toml"));
        }
    }
    if let Some(home) = home {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".config/waykey/config.toml"));
        }
    }
    None
}

/// Structured errors returned when loading or validating a WayKey TOML configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("TOML syntax error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("TOML serialization error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("invalid key in {context}: {source}")]
    InvalidKey {
        context: String,
        #[source]
        source: KeyParseError,
    },
    #[error("duplicate remap for key '{0}'")]
    DuplicateRemap(KeyCode),
    #[error("remap #{index} has invalid tap_timeout_ms: must be > 0 when 'hold' is set")]
    InvalidTapTimeout { index: usize },
    #[error("hotstring #{index} trigger cannot be empty")]
    EmptyHotstringTrigger { index: usize },
    #[error("hotstring #{index} trigger '{trigger}' exceeds maximum length of 64 characters")]
    HotstringTriggerTooLong { index: usize, trigger: String },
    #[error("hotkey #{index} must specify at least one key in 'keys'")]
    EmptyHotkeyKeys { index: usize },
    #[error("hotkey #{index} must specify at least one action in 'actions' or a 'lua_file'")]
    EmptyHotkeyActions { index: usize },
    #[error("hotkey #{index} has 'lua_func' set without 'lua_file'")]
    LuaFuncWithoutFile { index: usize },
    #[error("hotkey #{index} action #{action_index} 'send_keys' cannot be empty")]
    EmptySendKeys { index: usize, action_index: usize },
    #[error("kill_switch must contain at least 2 keys if specified")]
    InvalidKillSwitch,
}

/// Validated, compiled representation of a single remap or tap-hold rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledRemap {
    pub from: KeyCode,
    pub to: KeyCode,
    pub hold: Option<KeyCode>,
    pub tap_timeout: Duration,
    pub tap_hold_mode: TapHoldMode,
}

/// Validated, compiled hotstring expansion rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledHotstring {
    pub trigger: String,
    pub replace: String,
    pub immediate: bool,
    pub match_case: bool,
    pub inject_mode: InjectMode,
}

/// Validated, compiled macro action ready for zero-parsing execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledMacroAction {
    SendKeys(Vec<KeyCode>),
    KeyDown(KeyCode),
    KeyUp(KeyCode),
    Sleep(Duration),
    TypeText(String),
    MouseMove { dx: i32, dy: i32 },
    MouseClick(KeyCode),
    MouseWheel(i32),
}

/// Validated reference to a Lua script file and entry-point function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledLuaCall {
    pub path: PathBuf,
    pub func: String,
}

/// Validated, compiled chorded hotkey rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledHotkey {
    /// Required modifier/held keys that must already be down before `trigger` is pressed.
    pub modifiers: Vec<KeyCode>,
    /// Final key that activates the hotkey when pressed.
    pub trigger: KeyCode,
    /// Optional per-application `app_id` filter.
    pub app_id: Option<String>,
    /// Ordered macro actions to execute on activation.
    pub actions: Vec<CompiledMacroAction>,
    /// Optional Lua 5.4 script callback to invoke on activation.
    pub lua: Option<CompiledLuaCall>,
    /// Whether the trigger key press/release is suppressed from normal pass-through.
    pub suppress: bool,
}

/// Validated, ready-to-run WayKey configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledConfig {
    pub kill_switch: Vec<KeyCode>,
    pub include_devices: Vec<String>,
    pub exclude_devices: Vec<String>,
    pub default_hotstring_mode: InjectMode,
    pub terminal_app_ids: Vec<String>,
    pub xkb_layout: Option<String>,
    pub xkb_variant: Option<String>,
    pub remaps: HashMap<KeyCode, CompiledRemap>,
    pub hotstrings: Vec<CompiledHotstring>,
    pub hotkeys: Vec<CompiledHotkey>,
}

impl Default for CompiledConfig {
    fn default() -> Self {
        Self {
            kill_switch: vec![KeyCode::LCtrl, KeyCode::Space, KeyCode::Esc],
            include_devices: Vec::new(),
            exclude_devices: Vec::new(),
            default_hotstring_mode: InjectMode::Auto,
            terminal_app_ids: DEFAULT_TERMINAL_APP_IDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            xkb_layout: None,
            xkb_variant: None,
            remaps: HashMap::new(),
            hotstrings: Vec::new(),
            hotkeys: Vec::new(),
        }
    }
}

impl CompiledConfig {
    /// Parse and validate a TOML configuration string.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let raw: Config = toml::from_str(input)?;
        Self::compile_with_base_dir(raw, None)
    }

    /// Read, parse, and validate a TOML configuration file from disk, resolving relative
    /// `lua_file` paths against the config file's parent directory.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path_ref = path.as_ref();
        let content = std::fs::read_to_string(path_ref).map_err(|source| ConfigError::Io {
            path: path_ref.display().to_string(),
            source,
        })?;
        let raw: Config = toml::from_str(&content)?;
        Self::compile_with_base_dir(raw, path_ref.parent())
    }

    /// Validate and compile a deserialized [`Config`].
    pub fn compile(raw: Config) -> Result<Self, ConfigError> {
        Self::compile_with_base_dir(raw, None)
    }

    /// Returns `true` if any configured remap or hotkey intercepts a mouse button,
    /// indicating that pointer-only `evdev` interfaces should also be grabbed.
    pub fn needs_pointer_grab(&self) -> bool {
        let remap_uses_mouse = self.remaps.keys().any(|k| k.is_mouse_button());
        let hotkey_uses_mouse = self.hotkeys.iter().any(|hk| {
            hk.trigger.is_mouse_button() || hk.modifiers.iter().any(|m| m.is_mouse_button())
        });
        remap_uses_mouse || hotkey_uses_mouse
    }

    /// Validate and compile a deserialized [`Config`], resolving relative script paths against `base_dir`.
    pub fn compile_with_base_dir(
        raw: Config,
        base_dir: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        if raw.general.kill_switch.len() < 2 {
            return Err(ConfigError::InvalidKillSwitch);
        }

        let mut kill_switch = Vec::with_capacity(raw.general.kill_switch.len());
        for (i, key_name) in raw.general.kill_switch.iter().enumerate() {
            let code = key_name
                .parse::<KeyCode>()
                .map_err(|source| ConfigError::InvalidKey {
                    context: format!("general.kill_switch[{i}]"),
                    source,
                })?;
            kill_switch.push(code);
        }

        let mut remaps = HashMap::with_capacity(raw.remaps.len());
        for (idx, rule) in raw.remaps.into_iter().enumerate() {
            let from = rule
                .from
                .parse::<KeyCode>()
                .map_err(|source| ConfigError::InvalidKey {
                    context: format!("remaps[{idx}].from"),
                    source,
                })?;
            let to = rule
                .to
                .parse::<KeyCode>()
                .map_err(|source| ConfigError::InvalidKey {
                    context: format!("remaps[{idx}].to"),
                    source,
                })?;
            let hold = match rule.hold {
                Some(h) => {
                    if rule.tap_timeout_ms == 0 {
                        return Err(ConfigError::InvalidTapTimeout { index: idx });
                    }
                    Some(
                        h.parse::<KeyCode>()
                            .map_err(|source| ConfigError::InvalidKey {
                                context: format!("remaps[{idx}].hold"),
                                source,
                            })?,
                    )
                }
                None => None,
            };

            if remaps.contains_key(&from) {
                return Err(ConfigError::DuplicateRemap(from));
            }

            remaps.insert(
                from,
                CompiledRemap {
                    from,
                    to,
                    hold,
                    tap_timeout: Duration::from_millis(rule.tap_timeout_ms),
                    tap_hold_mode: rule.tap_hold_mode,
                },
            );
        }

        let default_mode = raw.general.default_hotstring_mode;
        let mut hotstrings = Vec::with_capacity(raw.hotstrings.len());
        for (idx, rule) in raw.hotstrings.into_iter().enumerate() {
            if rule.trigger.is_empty() {
                return Err(ConfigError::EmptyHotstringTrigger { index: idx });
            }
            if rule.trigger.chars().count() > 64 {
                return Err(ConfigError::HotstringTriggerTooLong {
                    index: idx,
                    trigger: rule.trigger,
                });
            }
            hotstrings.push(CompiledHotstring {
                trigger: rule.trigger,
                replace: rule.replace,
                immediate: rule.immediate,
                match_case: rule.match_case,
                inject_mode: rule.inject_mode.unwrap_or(default_mode),
            });
        }

        let mut hotkeys = Vec::with_capacity(raw.hotkeys.len());
        for (idx, rule) in raw.hotkeys.into_iter().enumerate() {
            if rule.keys.is_empty() {
                return Err(ConfigError::EmptyHotkeyKeys { index: idx });
            }

            let lua = match (rule.lua_file, rule.lua_func) {
                (Some(file), func) => {
                    let raw_path = PathBuf::from(file);
                    let resolved = if raw_path.is_relative() {
                        match base_dir {
                            Some(dir) => dir.join(raw_path),
                            None => raw_path,
                        }
                    } else {
                        raw_path
                    };
                    Some(CompiledLuaCall {
                        path: resolved,
                        func: func.unwrap_or_else(|| "main".to_string()),
                    })
                }
                (None, Some(_)) => {
                    return Err(ConfigError::LuaFuncWithoutFile { index: idx });
                }
                (None, None) => None,
            };

            if rule.actions.is_empty() && lua.is_none() {
                return Err(ConfigError::EmptyHotkeyActions { index: idx });
            }

            let mut parsed_keys = Vec::with_capacity(rule.keys.len());
            let mut seen = HashSet::new();
            for (ki, key_name) in rule.keys.iter().enumerate() {
                let code =
                    key_name
                        .parse::<KeyCode>()
                        .map_err(|source| ConfigError::InvalidKey {
                            context: format!("hotkeys[{idx}].keys[{ki}]"),
                            source,
                        })?;
                if seen.insert(code) {
                    parsed_keys.push(code);
                }
            }

            let trigger = *parsed_keys
                .last()
                .ok_or(ConfigError::EmptyHotkeyKeys { index: idx })?;
            let modifiers = parsed_keys[..parsed_keys.len() - 1].to_vec();

            let mut actions = Vec::with_capacity(rule.actions.len());
            for (ai, action) in rule.actions.into_iter().enumerate() {
                let compiled_action = match action {
                    MacroAction::SendKeys { keys } => {
                        if keys.is_empty() {
                            return Err(ConfigError::EmptySendKeys {
                                index: idx,
                                action_index: ai,
                            });
                        }
                        let mut codes = Vec::with_capacity(keys.len());
                        for (ki, k) in keys.iter().enumerate() {
                            let code =
                                k.parse::<KeyCode>()
                                    .map_err(|source| ConfigError::InvalidKey {
                                        context: format!("hotkeys[{idx}].actions[{ai}].keys[{ki}]"),
                                        source,
                                    })?;
                            codes.push(code);
                        }
                        CompiledMacroAction::SendKeys(codes)
                    }
                    MacroAction::KeyDown { key } => {
                        let code =
                            key.parse::<KeyCode>()
                                .map_err(|source| ConfigError::InvalidKey {
                                    context: format!("hotkeys[{idx}].actions[{ai}].key"),
                                    source,
                                })?;
                        CompiledMacroAction::KeyDown(code)
                    }
                    MacroAction::KeyUp { key } => {
                        let code =
                            key.parse::<KeyCode>()
                                .map_err(|source| ConfigError::InvalidKey {
                                    context: format!("hotkeys[{idx}].actions[{ai}].key"),
                                    source,
                                })?;
                        CompiledMacroAction::KeyUp(code)
                    }
                    MacroAction::SleepMs { ms } => {
                        CompiledMacroAction::Sleep(Duration::from_millis(ms))
                    }
                    MacroAction::TypeText { text } => CompiledMacroAction::TypeText(text),
                    MacroAction::MouseMove { dx, dy } => CompiledMacroAction::MouseMove { dx, dy },
                    MacroAction::MouseClick { button } => {
                        CompiledMacroAction::MouseClick(mouse_button_to_keycode(button))
                    }
                    MacroAction::MouseWheel { delta } => CompiledMacroAction::MouseWheel(delta),
                };
                actions.push(compiled_action);
            }

            hotkeys.push(CompiledHotkey {
                modifiers,
                trigger,
                app_id: rule.app_id.filter(|s| !s.trim().is_empty()),
                actions,
                lua,
                suppress: rule.suppress,
            });
        }

        Ok(Self {
            kill_switch,
            include_devices: raw.general.include_devices,
            exclude_devices: raw.general.exclude_devices,
            default_hotstring_mode: default_mode,
            terminal_app_ids: raw.general.terminal_app_ids,
            xkb_layout: raw.general.xkb_layout,
            xkb_variant: raw.general.xkb_variant,
            remaps,
            hotstrings,
            hotkeys,
        })
    }
}

fn mouse_button_to_keycode(button: MouseButton) -> KeyCode {
    match button {
        MouseButton::Left => KeyCode::MouseLeft,
        MouseButton::Right => KeyCode::MouseRight,
        MouseButton::Middle => KeyCode::MouseMiddle,
        MouseButton::Side => KeyCode::MouseSide,
        MouseButton::Extra => KeyCode::MouseExtra,
    }
}

/// Load a raw [`Config`] from disk, returning [`Config::default()`] if the file does not exist yet.
pub fn load_config_or_default(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let cfg: Config = toml::from_str(&content)?;
    Ok(cfg)
}

/// Validate `config` via [`CompiledConfig::compile_with_base_dir`] and atomically write it to
/// `path` (temp file + `sync_all` + `rename`).
pub fn save_config_atomic(path: &Path, config: &Config) -> Result<(), ConfigError> {
    CompiledConfig::compile_with_base_dir(config.clone(), path.parent())?;

    let serialized = toml::to_string_pretty(config)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
        path: parent.display().to_string(),
        source,
    })?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let pid = std::process::id();
    let seq = TMP_CONFIG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> Result<(), ConfigError> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|source| ConfigError::Io {
                path: tmp_path.display().to_string(),
                source,
            })?;
        file.write_all(serialized.as_bytes())
            .map_err(|source| ConfigError::Io {
                path: tmp_path.display().to_string(),
                source,
            })?;
        file.sync_all().map_err(|source| ConfigError::Io {
            path: tmp_path.display().to_string(),
            source,
        })?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io {
            path: path.display().to_string(),
            source: err,
        });
    }

    Ok(())
}
