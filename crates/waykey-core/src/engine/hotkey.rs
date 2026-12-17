use crate::config::{CompiledHotkey, CompiledLuaCall, CompiledMacroAction};
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use crate::window::matches_app_id;
use std::collections::HashSet;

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
        forward_event: Option<InputEvent>,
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
                // Prefer app-specific hotkeys first, then most modifiers.
                let matched = self
                    .hotkeys
                    .iter()
                    .filter(|hk| {
                        hk.trigger == code
                            && hk.modifiers.iter().all(|m| self.pressed_keys.contains(m))
                            && match &hk.app_id {
                                Some(rule_app) => matches_app_id(active_app_id, rule_app),
                                None => true,
                            }
                    })
                    .max_by_key(|hk| (hk.app_id.is_some() as usize, hk.modifiers.len()))
                    .cloned();

                self.pressed_keys.insert(code);

                if let Some(hk) = matched {
                    let forward_event = if hk.suppress {
                        self.suppressed_triggers.insert(code);
                        None
                    } else {
                        Some(event)
                    };
                    return HotkeyOutcome::Triggered {
                        actions: hk.actions,
                        lua: hk.lua,
                        forward_event,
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
