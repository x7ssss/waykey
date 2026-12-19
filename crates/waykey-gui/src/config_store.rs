use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use waykey_core::config::schema::DEFAULT_TAP_TIMEOUT_MS;
use waykey_core::config::{
    HotkeyRule, HotstringRule, MacroAction, MouseButton, RemapRule, TapHoldMode,
};
use waykey_core::{Config, InjectMode};

/// Default user configuration path (`$XDG_CONFIG_HOME/waykey/config.toml` or `~/.config/waykey/config.toml`).
pub fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("waykey/config.toml");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".config/waykey/config.toml");
        }
    }
    PathBuf::from("config.toml")
}

/// Load a WayKey TOML configuration from disk, returning [`Config::default()`] if the file does not exist yet.
pub fn load_config(path: &Path) -> Result<Config> {
    waykey_core::load_config_or_default(path)
        .with_context(|| format!("failed to load {}", path.display()))
}

/// Validate `config` against `waykey-core` rules and atomically write it to `path` (temp file + fsync + rename).
pub fn save_config_atomic(path: &Path, config: &Config) -> Result<()> {
    waykey_core::save_config_atomic(path, config)
        .with_context(|| format!("failed to save {}", path.display()))
}

/// Supported action types in the inline Hotkeys form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyActionKind {
    TypeText,
    SendKeys,
    LuaScript,
}

impl HotkeyActionKind {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::SendKeys,
            2 => Self::LuaScript,
            _ => Self::TypeText,
        }
    }
}

/// Add a validated hotstring rule to `config`.
pub fn add_hotstring(
    config: &mut Config,
    trigger: &str,
    replace: &str,
    immediate: bool,
    match_case: bool,
) -> Result<()> {
    if trigger.is_empty() {
        bail!("trigger cannot be empty");
    }
    if trigger.chars().count() > 64 {
        bail!("trigger exceeds 64 characters");
    }
    config.hotstrings.push(HotstringRule {
        trigger: trigger.to_string(),
        replace: replace.to_string(),
        immediate,
        match_case,
        inject_mode: None,
    });
    Ok(())
}

/// Remove a hotstring rule by index.
pub fn delete_hotstring(config: &mut Config, index: usize) -> Result<()> {
    if index >= config.hotstrings.len() {
        bail!("hotstring index out of bounds");
    }
    config.hotstrings.remove(index);
    Ok(())
}

/// Add a validated remap (or tap-hold) rule to `config`.
pub fn add_remap(
    config: &mut Config,
    from: &str,
    to: &str,
    hold: &str,
    tap_timeout_ms: &str,
) -> Result<()> {
    let from = from.trim();
    let to = to.trim();
    let hold_trimmed = hold.trim();
    let timeout_trimmed = tap_timeout_ms.trim();

    if from.is_empty() {
        bail!("'From' key cannot be empty");
    }
    if to.is_empty() {
        bail!("'To' key cannot be empty");
    }

    let hold_opt = if hold_trimmed.is_empty() {
        None
    } else {
        Some(hold_trimmed.to_string())
    };

    let timeout = if timeout_trimmed.is_empty() {
        DEFAULT_TAP_TIMEOUT_MS
    } else {
        timeout_trimmed
            .parse::<u64>()
            .context("tap timeout must be a positive integer (ms)")?
    };

    if hold_opt.is_some() && timeout == 0 {
        bail!("tap timeout must be > 0 when Hold key is set");
    }

    config.remaps.push(RemapRule {
        from: from.to_string(),
        to: to.to_string(),
        hold: hold_opt,
        tap_timeout_ms: timeout,
        tap_hold_mode: TapHoldMode::default(),
    });
    Ok(())
}

/// Remove a remap rule by index.
pub fn delete_remap(config: &mut Config, index: usize) -> Result<()> {
    if index >= config.remaps.len() {
        bail!("remap index out of bounds");
    }
    config.remaps.remove(index);
    Ok(())
}

/// Parse a comma- or `+`-separated key list (e.g. `"LCtrl+Alt+T"` or `"LAlt, 1"`).
pub fn parse_key_list(input: &str) -> Vec<String> {
    input
        .split([',', '+'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Add a hotkey rule to `config` from the inline form inputs.
pub fn add_hotkey(
    config: &mut Config,
    keys_csv: &str,
    app_id: &str,
    action_kind: HotkeyActionKind,
    action_value: &str,
) -> Result<()> {
    let keys = parse_key_list(keys_csv);
    if keys.is_empty() {
        bail!("specify at least one key (e.g. LCtrl+Alt+T)");
    }

    let app_id_opt = {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    let mut actions = Vec::new();
    let mut lua_file = None;
    let mut lua_func = None;

    match action_kind {
        HotkeyActionKind::TypeText => {
            if action_value.is_empty() {
                bail!("text value cannot be empty");
            }
            actions.push(MacroAction::TypeText {
                text: action_value.to_string(),
            });
        }
        HotkeyActionKind::SendKeys => {
            let send_keys = parse_key_list(action_value);
            if send_keys.is_empty() {
                bail!("specify keys to send (e.g. LCtrl, C)");
            }
            actions.push(MacroAction::SendKeys { keys: send_keys });
        }
        HotkeyActionKind::LuaScript => {
            let trimmed = action_value.trim();
            if trimmed.is_empty() {
                bail!("specify Lua script path (e.g. script.lua or script.lua:func)");
            }
            if let Some((file_part, func_part)) = trimmed.split_once(':') {
                let file_part = file_part.trim();
                let func_part = func_part.trim();
                if file_part.is_empty() {
                    bail!("Lua script filename cannot be empty");
                }
                lua_file = Some(file_part.to_string());
                if !func_part.is_empty() {
                    lua_func = Some(func_part.to_string());
                }
            } else {
                lua_file = Some(trimmed.to_string());
            }
        }
    }

    config.hotkeys.push(HotkeyRule {
        keys,
        app_id: app_id_opt,
        actions,
        lua_file,
        lua_func,
        suppress: true,
    });
    Ok(())
}

/// Remove a hotkey rule by index.
pub fn delete_hotkey(config: &mut Config, index: usize) -> Result<()> {
    if index >= config.hotkeys.len() {
        bail!("hotkey index out of bounds");
    }
    config.hotkeys.remove(index);
    Ok(())
}

/// Format a concise, human-readable action summary for a [`HotkeyRule`].
pub fn format_hotkey_summary(rule: &HotkeyRule) -> String {
    let mut parts = Vec::new();

    for action in &rule.actions {
        let desc = match action {
            MacroAction::SendKeys { keys } => format!("send({})", keys.join("+")),
            MacroAction::KeyDown { key } => format!("down({key})"),
            MacroAction::KeyUp { key } => format!("up({key})"),
            MacroAction::SleepMs { ms } => format!("sleep({ms}ms)"),
            MacroAction::TypeText { text } => {
                let single_line = text.replace('\n', "\\n");
                format!("type(\"{single_line}\")")
            }
            MacroAction::MouseMove { dx, dy } => format!("move({dx},{dy})"),
            MacroAction::MouseClick { button } => {
                let btn = match button {
                    MouseButton::Left => "left",
                    MouseButton::Right => "right",
                    MouseButton::Middle => "middle",
                    MouseButton::Side => "side",
                    MouseButton::Extra => "extra",
                };
                format!("click({btn})")
            }
            MacroAction::MouseWheel { delta } => format!("wheel({delta})"),
        };
        parts.push(desc);
    }

    if let Some(file) = &rule.lua_file {
        let func = rule.lua_func.as_deref().unwrap_or("main");
        parts.push(format!("lua: {file}::{func}"));
    }

    if parts.is_empty() {
        "(no actions)".to_string()
    } else {
        parts.join(" -> ")
    }
}

pub fn inject_mode_to_index(mode: InjectMode) -> i32 {
    match mode {
        InjectMode::Auto => 0,
        InjectMode::Type => 1,
        InjectMode::Clipboard => 2,
    }
}

pub fn inject_mode_from_index(index: i32) -> InjectMode {
    match index {
        1 => InjectMode::Type,
        2 => InjectMode::Clipboard,
        _ => InjectMode::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "waykey-gui-test-{name}-{}-{nanos}/config.toml",
            std::process::id()
        ))
    }

    #[test]
    fn atomic_save_and_reload_roundtrip() {
        let path = temp_config_path("roundtrip");
        let mut cfg = Config::default();
        add_hotstring(&mut cfg, "@@", "user@example.com", true, false).unwrap();
        add_remap(&mut cfg, "CapsLock", "Esc", "LCtrl", "180").unwrap();
        add_hotkey(
            &mut cfg,
            "LAlt, 1",
            "firefox",
            HotkeyActionKind::TypeText,
            "https://example.com",
        )
        .unwrap();

        save_config_atomic(&path, &cfg).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded, cfg);

        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn atomic_save_rejects_invalid_key_without_writing() {
        let path = temp_config_path("invalid-key");
        let valid_cfg = Config::default();
        save_config_atomic(&path, &valid_cfg).unwrap();

        let mut bad_cfg = valid_cfg.clone();
        add_remap(&mut bad_cfg, "NotARealKey", "Esc", "", "180").unwrap();
        assert!(save_config_atomic(&path, &bad_cfg).is_err());

        // Original valid file must remain intact.
        let still_valid = load_config(&path).unwrap();
        assert_eq!(still_valid, valid_cfg);

        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn add_hotkey_supports_lua_file_and_func() {
        let mut cfg = Config::default();
        add_hotkey(
            &mut cfg,
            "LCtrl, LAlt, M",
            "",
            HotkeyActionKind::LuaScript,
            "script.lua:smart_snippet",
        )
        .unwrap();
        assert_eq!(cfg.hotkeys.len(), 1);
        assert_eq!(cfg.hotkeys[0].lua_file.as_deref(), Some("script.lua"));
        assert_eq!(cfg.hotkeys[0].lua_func.as_deref(), Some("smart_snippet"));
        assert_eq!(
            format_hotkey_summary(&cfg.hotkeys[0]),
            "lua: script.lua::smart_snippet"
        );
    }

    #[test]
    fn parse_key_list_supports_plus_and_comma_separators() {
        assert_eq!(parse_key_list("LCtrl+Alt+T"), vec!["LCtrl", "Alt", "T"]);
        assert_eq!(parse_key_list("LAlt, 1"), vec!["LAlt", "1"]);
        assert_eq!(
            parse_key_list(" LCtrl + LShift , P "),
            vec!["LCtrl", "LShift", "P"]
        );
    }

    #[test]
    fn delete_helpers_check_bounds() {
        let mut cfg = Config::default();
        assert!(delete_hotstring(&mut cfg, 0).is_err());
        assert!(delete_remap(&mut cfg, 0).is_err());
        assert!(delete_hotkey(&mut cfg, 0).is_err());

        add_hotstring(&mut cfg, ":hi", "hello", false, true).unwrap();
        delete_hotstring(&mut cfg, 0).unwrap();
        assert!(cfg.hotstrings.is_empty());
    }
}
