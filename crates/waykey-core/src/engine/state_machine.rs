use crate::config::{CompiledConfig, CompiledLuaCall, CompiledMacroAction};
use crate::engine::hotkey::{HotkeyMatcher, HotkeyOutcome};
use crate::engine::hotstring::{HotstringEngine, HotstringExpansion};
use crate::engine::kill_switch::KillSwitchDetector;
use crate::engine::remapper::Remapper;
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use crate::window::ActiveWindow;
use std::time::Instant;

/// Result emitted by [`StateMachine::process_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineOutput {
    /// Emergency kill-switch chord was detected; daemon must immediately ungrab and exit.
    KillSwitchTriggered,
    /// Normal output containing events to emit synchronously and async macros/hotstrings/Lua to spawn.
    Actions {
        emit: Vec<InputEvent>,
        macros: Vec<Vec<CompiledMacroAction>>,
        lua_calls: Vec<CompiledLuaCall>,
        hotstrings: Vec<HotstringExpansion>,
    },
}

/// Core WayKey event router:
/// `kill-switch -> pause check -> remapper (1:1 & tap-hold) -> hotkey chord matcher -> hotstrings -> pass-through`.
pub struct StateMachine {
    kill_switch: KillSwitchDetector,
    remapper: Remapper,
    hotkeys: HotkeyMatcher,
    hotstrings: HotstringEngine,
    active_window: ActiveWindow,
    paused: bool,
    /// Word-boundary trigger key (e.g. `Space` or `Enter`) whose `KeyState::Repeat` events
    /// are suppressed until the key is released so holding Spacebar slightly too long does not
    /// interleave with the queued/running hotstring expansion.
    suppressed_hotstring_repeat_key: Option<KeyCode>,
}

impl StateMachine {
    pub fn new(config: CompiledConfig) -> Self {
        let kill_switch = KillSwitchDetector::new(Some(config.kill_switch));
        let remapper = Remapper::new(config.remaps);
        let hotkeys = HotkeyMatcher::new(config.hotkeys);
        let hotstrings = HotstringEngine::new(
            config.hotstrings,
            config.xkb_layout.as_deref(),
            config.xkb_variant.as_deref(),
        );
        Self {
            kill_switch,
            remapper,
            hotkeys,
            hotstrings,
            active_window: ActiveWindow::default(),
            paused: false,
            suppressed_hotstring_repeat_key: None,
        }
    }

    /// Returns whether remapping/hotkeys/hotstrings are currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Pause or resume remapping/hotkeys/hotstrings. The emergency kill-switch remains active even when paused.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.remapper.reset();
            self.hotkeys.reset();
            self.hotstrings.clear_buffer();
            self.suppressed_hotstring_repeat_key = None;
        }
    }

    /// Update the active desktop window and clear the hotstring ring buffer.
    pub fn set_active_window(&mut self, window: ActiveWindow) {
        self.active_window = window;
        self.hotstrings.clear_buffer();
    }

    /// Clear the hotstring rolling buffer when desktop window focus changes.
    pub fn on_window_focus_changed(&mut self) {
        self.hotstrings.clear_buffer();
    }

    /// Update the active XKB keyboard layout dynamically (e.g. from KDE D-Bus `layoutChanged`).
    pub fn set_keyboard_layout(&mut self, layout: &str, variant: &str) {
        self.hotstrings.set_layout(layout, variant);
    }

    /// Returns `true` if the active XKB keyboard layout is plain US QWERTY.
    pub fn is_us_qwerty(&self) -> bool {
        self.hotstrings.is_us_qwerty()
    }

    /// Hot-reload compiled configuration without resetting physical kill-switch tracking.
    pub fn reload_config(&mut self, config: CompiledConfig) {
        self.kill_switch = KillSwitchDetector::new(Some(config.kill_switch));
        self.remapper.set_rules(config.remaps);
        self.hotkeys.set_hotkeys(config.hotkeys);
        self.hotstrings.set_rules(config.hotstrings);
        self.suppressed_hotstring_repeat_key = None;
    }

    /// Returns the next timer deadline needed for pending tap-hold keys.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.paused {
            None
        } else {
            self.remapper.next_deadline()
        }
    }

    /// Flush any tap-hold timers that have expired by `now`.
    pub fn poll_timeouts(&mut self, now: Instant) -> EngineOutput {
        if self.paused {
            return EngineOutput::Actions {
                emit: Vec::new(),
                macros: Vec::new(),
                lua_calls: Vec::new(),
                hotstrings: Vec::new(),
            };
        }

        let timed_events = self.remapper.poll_timeouts(now);
        self.route_post_remap(timed_events)
    }

    /// Process a raw [`InputEvent`] at timestamp `now`.
    pub fn process_event(&mut self, event: InputEvent, now: Instant) -> EngineOutput {
        // Stage 0: Hardcoded & configured kill-switch ALWAYS runs first, even when paused.
        if self.kill_switch.feed_event(event) {
            return EngineOutput::KillSwitchTriggered;
        }

        // Stage 1: Pause check passes raw input through untouched.
        if self.paused {
            return EngineOutput::Actions {
                emit: vec![event],
                macros: Vec::new(),
                lua_calls: Vec::new(),
                hotstrings: Vec::new(),
            };
        }

        // Stage 2: 1:1 remaps and tap-hold state machine.
        let remapped = self.remapper.process_event(event, now);

        // Stage 3: Chorded hotkeys, hotstring ring-buffer, and pass-through.
        self.route_post_remap(remapped)
    }

    fn route_post_remap(&mut self, events: Vec<InputEvent>) -> EngineOutput {
        let mut emit = Vec::with_capacity(events.len());
        let mut macros = Vec::new();
        let mut lua_calls = Vec::new();
        let mut hotstrings = Vec::new();

        for ev in events {
            match self.hotkeys.process_event(ev, &self.active_window.app_id) {
                HotkeyOutcome::PassThrough(out_ev) => {
                    if let InputEvent::Key { code, state } = out_ev {
                        if self.suppressed_hotstring_repeat_key == Some(code) {
                            match state {
                                KeyState::Repeat => continue,
                                KeyState::Released | KeyState::Pressed => {
                                    self.suppressed_hotstring_repeat_key = None;
                                }
                            }
                        }
                    }

                    emit.push(out_ev);
                    if let Some(expansion) = self.hotstrings.process_event(out_ev) {
                        if self.hotstrings.last_match_was_word_boundary() {
                            if let InputEvent::Key { code, .. } = out_ev {
                                self.suppressed_hotstring_repeat_key = Some(code);
                            }
                        }
                        hotstrings.push(expansion);
                    }
                }
                HotkeyOutcome::Suppressed => {}
                HotkeyOutcome::Triggered {
                    actions,
                    lua,
                    emit_events,
                } => {
                    self.hotstrings.clear_buffer();
                    emit.extend(emit_events);
                    if !actions.is_empty() {
                        macros.push(actions);
                    }
                    if let Some(lua_call) = lua {
                        lua_calls.push(lua_call);
                    }
                }
            }
        }

        EngineOutput::Actions {
            emit,
            macros,
            lua_calls,
            hotstrings,
        }
    }
}
