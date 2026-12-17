use crate::config::CompiledRemap;
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use std::collections::HashMap;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapHoldDecision {
    Undecided,
    HoldActive,
}

#[derive(Debug, Clone)]
struct PendingTapHold {
    rule: CompiledRemap,
    pressed_at: Instant,
    decision: TapHoldDecision,
}

/// Handles 1:1 key remapping and dual-function tap-hold remaps.
#[derive(Debug, Clone, Default)]
pub struct Remapper {
    rules: HashMap<KeyCode, CompiledRemap>,
    pending_tap_holds: HashMap<KeyCode, PendingTapHold>,
}

impl Remapper {
    pub fn new(rules: HashMap<KeyCode, CompiledRemap>) -> Self {
        Self {
            rules,
            pending_tap_holds: HashMap::new(),
        }
    }

    /// Update remap rules in place (e.g., on config reload), clearing any stale pending states.
    pub fn set_rules(&mut self, rules: HashMap<KeyCode, CompiledRemap>) {
        self.rules = rules;
        self.pending_tap_holds.clear();
    }

    /// Returns the earliest deadline at which an undecided tap-hold key should promote to `hold`.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending_tap_holds
            .values()
            .filter(|p| p.decision == TapHoldDecision::Undecided)
            .map(|p| p.pressed_at + p.rule.tap_timeout)
            .min()
    }

    /// Promote any undecided tap-hold keys whose `tap_timeout` has elapsed by `now`.
    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<InputEvent> {
        let mut out = Vec::new();
        for pending in self.pending_tap_holds.values_mut() {
            if pending.decision == TapHoldDecision::Undecided
                && now.saturating_duration_since(pending.pressed_at) >= pending.rule.tap_timeout
            {
                if let Some(hold_key) = pending.rule.hold {
                    pending.decision = TapHoldDecision::HoldActive;
                    out.push(InputEvent::key_down(hold_key));
                }
            }
        }
        out
    }

    /// Process a single [`InputEvent`] at timestamp `now`, returning zero or more remapped events.
    pub fn process_event(&mut self, event: InputEvent, now: Instant) -> Vec<InputEvent> {
        // First, promote any tap-hold keys that have already crossed their timeout before this event.
        let mut out = self.poll_timeouts(now);

        let InputEvent::Key { code, state } = event else {
            out.push(event);
            return out;
        };

        let Some(rule) = self.rules.get(&code).cloned() else {
            out.push(event);
            return out;
        };

        // Simple 1:1 remap (no hold key configured).
        let Some(hold_key) = rule.hold else {
            out.push(InputEvent::Key {
                code: rule.to,
                state,
            });
            return out;
        };

        // Dual-function tap-hold remap.
        match state {
            KeyState::Pressed => {
                self.pending_tap_holds.entry(code).or_insert(PendingTapHold {
                    rule,
                    pressed_at: now,
                    decision: TapHoldDecision::Undecided,
                });
            }
            KeyState::Repeat => {
                if let Some(pending) = self.pending_tap_holds.get_mut(&code) {
                    if pending.decision == TapHoldDecision::HoldActive {
                        out.push(InputEvent::Key {
                            code: hold_key,
                            state: KeyState::Repeat,
                        });
                    }
                }
            }
            KeyState::Released => {
                if let Some(pending) = self.pending_tap_holds.remove(&code) {
                    match pending.decision {
                        TapHoldDecision::HoldActive => {
                            out.push(InputEvent::key_up(hold_key));
                        }
                        TapHoldDecision::Undecided => {
                            let elapsed = now.saturating_duration_since(pending.pressed_at);
                            if elapsed >= pending.rule.tap_timeout {
                                out.push(InputEvent::key_down(hold_key));
                                out.push(InputEvent::key_up(hold_key));
                            } else {
                                out.push(InputEvent::key_down(pending.rule.to));
                                out.push(InputEvent::key_up(pending.rule.to));
                            }
                        }
                    }
                }
            }
        }

        out
    }

    /// Clear any active tap-hold state (e.g., when pausing).
    pub fn reset(&mut self) {
        self.pending_tap_holds.clear();
    }
}
