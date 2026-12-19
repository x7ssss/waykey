use crate::config::{CompiledRemap, TapHoldMode};
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

#[derive(Debug, Clone)]
struct UndecidedTapHold {
    rule: CompiledRemap,
    hold_key: KeyCode,
    pressed_at: Instant,
    /// Other keys that were pressed while this tap-hold key was undecided.
    pressed_while_pending: HashSet<KeyCode>,
}

/// Handles 1:1 key remapping and dual-function tap-hold remaps.
#[derive(Debug, Clone, Default)]
pub struct Remapper {
    rules: HashMap<KeyCode, CompiledRemap>,
    /// Tap-hold keys that have already resolved to HOLD and are currently held down (`from -> hold`).
    active_holds: HashMap<KeyCode, KeyCode>,
    /// Currently pending (undecided) tap-hold key, if any.
    undecided: Option<UndecidedTapHold>,
    /// Key events buffered while `undecided` is `Some(_)` so original letter order is preserved.
    buffered_events: VecDeque<(KeyCode, KeyState, Instant)>,
}

impl Remapper {
    pub fn new(rules: HashMap<KeyCode, CompiledRemap>) -> Self {
        Self {
            rules,
            active_holds: HashMap::new(),
            undecided: None,
            buffered_events: VecDeque::new(),
        }
    }

    /// Update remap rules in place (e.g., on config reload), clearing any stale pending states.
    pub fn set_rules(&mut self, rules: HashMap<KeyCode, CompiledRemap>) {
        self.rules = rules;
        self.active_holds.clear();
        self.undecided = None;
        self.buffered_events.clear();
    }

    /// Returns the earliest deadline at which an undecided tap-hold key should promote to `hold`.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.undecided
            .as_ref()
            .map(|p| p.pressed_at + p.rule.tap_timeout)
    }

    /// Promote any undecided tap-hold key whose `tap_timeout` has elapsed by `now`,
    /// then replay any buffered events in original order.
    pub fn poll_timeouts(&mut self, now: Instant) -> Vec<InputEvent> {
        let mut out = Vec::new();
        let expired = self.undecided.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.pressed_at) >= pending.rule.tap_timeout
        });
        if expired {
            if let Some(pending) = self.undecided.take() {
                self.active_holds
                    .insert(pending.rule.from, pending.hold_key);
                out.push(InputEvent::key_down(pending.hold_key));
                self.replay_buffered(&mut out);
            }
        }
        out
    }

    /// Process a single [`InputEvent`] at timestamp `now`, returning zero or more remapped events.
    pub fn process_event(&mut self, event: InputEvent, now: Instant) -> Vec<InputEvent> {
        // First, promote any undecided tap-hold key that has already crossed its timeout before this event.
        let mut out = self.poll_timeouts(now);

        let InputEvent::Key { code, state } = event else {
            out.push(event);
            return out;
        };

        self.process_key_event(code, state, now, &mut out);
        out
    }

    fn process_key_event(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now: Instant,
        out: &mut Vec<InputEvent>,
    ) {
        if self.undecided.is_none() {
            self.process_key_when_idle(code, state, now, out);
            return;
        }

        // There is an undecided tap-hold key pending.
        let pending_from = self.undecided.as_ref().map(|p| p.rule.from);
        if pending_from == Some(code) {
            match state {
                KeyState::Pressed | KeyState::Repeat => {
                    // Ignore duplicate press / repeat while undecided.
                }
                KeyState::Released => {
                    if let Some(pending) = self.undecided.take() {
                        let elapsed = now.saturating_duration_since(pending.pressed_at);
                        if elapsed >= pending.rule.tap_timeout {
                            out.push(InputEvent::key_down(pending.hold_key));
                            out.push(InputEvent::key_up(pending.hold_key));
                        } else {
                            out.push(InputEvent::key_down(pending.rule.to));
                            out.push(InputEvent::key_up(pending.rule.to));
                        }
                        self.replay_buffered(out);
                    }
                }
            }
            return;
        }

        // Another key arrived while a tap-hold key is undecided.
        let mode = self
            .undecided
            .as_ref()
            .map(|p| p.rule.tap_hold_mode)
            .unwrap_or_default();

        match state {
            KeyState::Pressed => {
                if mode == TapHoldMode::TapHoldPress {
                    // Immediately resolve the pending tap-hold key as HOLD, emit its hold down,
                    // then process the buffered events + this key press in order.
                    if let Some(pending) = self.undecided.take() {
                        self.active_holds
                            .insert(pending.rule.from, pending.hold_key);
                        out.push(InputEvent::key_down(pending.hold_key));
                        self.buffered_events.push_back((code, state, now));
                        self.replay_buffered(out);
                    }
                } else {
                    if let Some(pending) = self.undecided.as_mut() {
                        pending.pressed_while_pending.insert(code);
                    }
                    self.buffered_events.push_back((code, state, now));
                }
            }
            KeyState::Released => {
                let pressed_while_pending = self
                    .undecided
                    .as_ref()
                    .is_some_and(|p| p.pressed_while_pending.contains(&code));

                if mode == TapHoldMode::TapHoldRelease && pressed_while_pending {
                    // Nested tap (other key pressed and released while tap-hold is still held) -> HOLD.
                    if let Some(pending) = self.undecided.take() {
                        self.active_holds
                            .insert(pending.rule.from, pending.hold_key);
                        out.push(InputEvent::key_down(pending.hold_key));
                        self.buffered_events.push_back((code, state, now));
                        self.replay_buffered(out);
                    }
                } else if pressed_while_pending {
                    // Key was pressed after the undecided tap-hold: keep its release buffered in order.
                    self.buffered_events.push_back((code, state, now));
                } else {
                    // Key was pressed BEFORE the undecided tap-hold: release immediately so it
                    // doesn't stay stuck or repeat while the tap-hold key is pending.
                    self.emit_non_tap_hold(code, state, out);
                }
            }
            KeyState::Repeat => {
                let pressed_while_pending = self
                    .undecided
                    .as_ref()
                    .is_some_and(|p| p.pressed_while_pending.contains(&code));
                if pressed_while_pending {
                    self.buffered_events.push_back((code, state, now));
                } else {
                    self.emit_non_tap_hold(code, state, out);
                }
            }
        }
    }

    fn process_key_when_idle(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now: Instant,
        out: &mut Vec<InputEvent>,
    ) {
        // Check if this key is already an active resolved HOLD.
        if let Some(&hold_key) = self.active_holds.get(&code) {
            match state {
                KeyState::Pressed => {
                    out.push(InputEvent::key_down(hold_key));
                }
                KeyState::Repeat => {
                    out.push(InputEvent::Key {
                        code: hold_key,
                        state: KeyState::Repeat,
                    });
                }
                KeyState::Released => {
                    self.active_holds.remove(&code);
                    out.push(InputEvent::key_up(hold_key));
                }
            }
            return;
        }

        let Some(rule) = self.rules.get(&code).cloned() else {
            out.push(InputEvent::Key { code, state });
            return;
        };

        // Simple 1:1 remap (no hold key configured).
        let Some(hold_key) = rule.hold else {
            out.push(InputEvent::Key {
                code: rule.to,
                state,
            });
            return;
        };

        // Dual-function tap-hold remap.
        if state == KeyState::Pressed {
            self.undecided = Some(UndecidedTapHold {
                rule,
                hold_key,
                pressed_at: now,
                pressed_while_pending: HashSet::new(),
            });
        }
    }

    /// Emit a key event for a key that was pressed prior to the current undecided tap-hold.
    fn emit_non_tap_hold(&mut self, code: KeyCode, state: KeyState, out: &mut Vec<InputEvent>) {
        if let Some(&hold_key) = self.active_holds.get(&code) {
            match state {
                KeyState::Pressed => out.push(InputEvent::key_down(hold_key)),
                KeyState::Repeat => out.push(InputEvent::Key {
                    code: hold_key,
                    state: KeyState::Repeat,
                }),
                KeyState::Released => {
                    self.active_holds.remove(&code);
                    out.push(InputEvent::key_up(hold_key));
                }
            }
            return;
        }

        if let Some(rule) = self.rules.get(&code) {
            if rule.hold.is_none() {
                out.push(InputEvent::Key {
                    code: rule.to,
                    state,
                });
                return;
            }
        }

        out.push(InputEvent::Key { code, state });
    }

    fn replay_buffered(&mut self, out: &mut Vec<InputEvent>) {
        let queued = std::mem::take(&mut self.buffered_events);
        for (code, state, ts) in queued {
            self.process_key_event(code, state, ts, out);
        }
    }

    /// Clear any active tap-hold state (e.g., when pausing).
    pub fn reset(&mut self) {
        self.active_holds.clear();
        self.undecided = None;
        self.buffered_events.clear();
    }
}
