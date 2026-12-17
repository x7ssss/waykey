use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use std::collections::HashSet;

/// Hardcoded emergency kill-switch chord (`LCtrl + Space + Esc`).
///
/// This chord is ALWAYS active regardless of user configuration or pause state.
pub const HARDCODED_KILL_SWITCH: [KeyCode; 3] = [KeyCode::LCtrl, KeyCode::Space, KeyCode::Esc];

/// Stateful detector that evaluates raw key events against the hardcoded emergency
/// kill-switch (`LCtrl + Space + Esc`) and an optional custom configured kill-switch.
#[derive(Debug, Clone)]
pub struct KillSwitchDetector {
    pressed_raw: HashSet<KeyCode>,
    custom_chord: Option<Vec<KeyCode>>,
}

impl Default for KillSwitchDetector {
    fn default() -> Self {
        Self::new(None)
    }
}

impl KillSwitchDetector {
    /// Create a new detector. The hardcoded `LCtrl + Space + Esc` chord is always enforced.
    pub fn new(custom_chord: Option<Vec<KeyCode>>) -> Self {
        let custom_chord = custom_chord.filter(|c| c.len() >= 2);
        Self {
            pressed_raw: HashSet::new(),
            custom_chord,
        }
    }

    /// Feed a raw `evdev` key event directly (by raw `u16` key code and `evdev` value `0/1/2`).
    ///
    /// Returns `true` immediately if the emergency kill-switch chord is currently depressed.
    pub fn feed_raw_evdev(&mut self, raw_code: u16, raw_value: i32) -> bool {
        let Some(code) = KeyCode::from_evdev_code(raw_code) else {
            return false;
        };
        let Some(state) = KeyState::from_evdev_value(raw_value) else {
            return false;
        };
        self.feed_key(code, state)
    }

    /// Feed a normalized [`InputEvent`]. Returns `true` if the kill-switch triggered.
    pub fn feed_event(&mut self, event: InputEvent) -> bool {
        match event {
            InputEvent::Key { code, state } => self.feed_key(code, state),
            _ => false,
        }
    }

    /// Feed a key press/release/repeat. Returns `true` if the kill-switch triggered.
    pub fn feed_key(&mut self, code: KeyCode, state: KeyState) -> bool {
        match state {
            KeyState::Pressed | KeyState::Repeat => {
                self.pressed_raw.insert(code);
            }
            KeyState::Released => {
                self.pressed_raw.remove(&code);
                return false;
            }
        }

        if HARDCODED_KILL_SWITCH
            .iter()
            .all(|k| self.pressed_raw.contains(k))
        {
            return true;
        }

        if let Some(custom) = &self.custom_chord {
            if custom.iter().all(|k| self.pressed_raw.contains(k)) {
                return true;
            }
        }

        false
    }

    /// Reset tracked physical key state.
    pub fn reset(&mut self) {
        self.pressed_raw.clear();
    }
}
