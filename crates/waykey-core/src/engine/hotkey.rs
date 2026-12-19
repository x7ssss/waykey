use crate::config::{CompiledHotkey, CompiledLuaCall, CompiledMacroAction};
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use crate::window::matches_app_id;
use std::collections::HashSet;

/// Harmless unmapped key tapped when suppressing a hotkey while Super/Alt is held,
/// preventing KDE Plasma / desktop shells from treating the modifier release as a bare
/// Super/Alt tap (which would open the application launcher or flash menu bars).
pub const SUPPRESS_DUMMY_KEY: KeyCode = KeyCode::F24;

/// Returns `true` if releasing this modifier alone triggers desktop shell / menu-bar actions.
#[inline]
const fn is_bare_tap_sensitive_modifier(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::LSuper | KeyCode::RSuper | KeyCode::LAlt | KeyCode::RAlt
    )
}

/// Result of feeding a post-remap event into [`HotkeyMatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyOutcome {
    /// No hotkey matched; forward the event normally.
    PassThrough(InputEvent),
    /// Event was suppressed (e.g., key-up or repeat of a previously triggered hotkey).
    Suppressed,
    /// A hotkey matched and should execute the returned macro actions and/or Lua callback.
    Triggered {
        actions: Vec<CompiledMacroAction>,
        lua: Option<CompiledLuaCall>,
        /// Events to emit synchronously (either the forwarded trigger event when `suppress=false`,
        /// or a harmless dummy key tap when `suppress=true` with a bare Super/Alt modifier held).
        emit_events: Vec<InputEvent>,
    },
}

/// Tracks logical key state and matches configured chorded hotkeys (including per-app `app_id` rules).
#[derive(Debug, Clone, Default)]
pub struct HotkeyMatcher {
    hotkeys: Vec<CompiledHotkey>,
    pressed_keys: HashSet<KeyCode>,
    suppressed_triggers: HashSet<KeyCode>,
}

impl HotkeyMatcher {
    pub fn new(hotkeys: Vec<CompiledHotkey>) -> Self {
        Self {
            hotkeys,
            pressed_keys: HashSet::new(),
            suppressed_triggers: HashSet::new(),
        }
    }

    /// Replace configured hotkeys while resetting suppression state.
    pub fn set_hotkeys(&mut self, hotkeys: Vec<CompiledHotkey>) {
        self.hotkeys = hotkeys;
        self.suppressed_triggers.clear();
    }

    /// Evaluate a single post-remap [`InputEvent`] in the context of `active_app_id`.
    pub fn process_event(&mut self, event: InputEvent, active_app_id: &str) -> HotkeyOutcome {
        let InputEvent::Key { code, state } = event else {
            return HotkeyOutcome::PassThrough(event);
        };

        match state {
            KeyState::Pressed => {
                // Exact modifier matching: every required modifier in `hk.modifiers` must be held,
                // AND no extra modifier keys outside `hk.modifiers` may be currently held.
                // Prefer app-specific hotkeys first, then most modifiers.
                let matched = self
                    .hotkeys
                    .iter()
                    .filter(|hk| {
                        hk.trigger == code
                            && hk.modifiers.iter().all(|m| self.pressed_keys.contains(m))
                            && self
                                .pressed_keys
                                .iter()
                                .filter(|&&k| k.is_modifier() && k != code)
                                .all(|k| hk.modifiers.contains(k))
                            && match &hk.app_id {
                                Some(rule_app) => matches_app_id(active_app_id, rule_app),
                                None => true,
                            }
                    })
                    .max_by_key(|hk| (hk.app_id.is_some() as usize, hk.modifiers.len()))
                    .cloned();

                let has_bare_tap_modifier = self
                    .pressed_keys
                    .iter()
                    .any(|&k| k != code && is_bare_tap_sensitive_modifier(k));

                self.pressed_keys.insert(code);

                if let Some(hk) = matched {
                    let emit_events = if hk.suppress {
                        self.suppressed_triggers.insert(code);
                        if has_bare_tap_modifier {
                            vec![
                                InputEvent::key_down(SUPPRESS_DUMMY_KEY),
                                InputEvent::key_up(SUPPRESS_DUMMY_KEY),
                            ]
                        } else {
                            Vec::new()
                        }
                    } else {
                        vec![event]
                    };
                    return HotkeyOutcome::Triggered {
                        actions: hk.actions,
                        lua: hk.lua,
                        emit_events,
                    };
                }

                HotkeyOutcome::PassThrough(event)
            }
            KeyState::Repeat => {
                if self.suppressed_triggers.contains(&code) {
                    HotkeyOutcome::Suppressed
                } else {
                    HotkeyOutcome::PassThrough(event)
                }
            }
            KeyState::Released => {
                self.pressed_keys.remove(&code);
                if self.suppressed_triggers.remove(&code) {
                    HotkeyOutcome::Suppressed
                } else {
                    HotkeyOutcome::PassThrough(event)
                }
            }
        }
    }

    /// Reset tracked pressed keys and suppressed triggers.
    pub fn reset(&mut self) {
        self.pressed_keys.clear();
        self.suppressed_triggers.clear();
    }
}
