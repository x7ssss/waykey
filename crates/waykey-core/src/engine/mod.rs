pub mod hotkey;
pub mod hotstring;
pub mod kill_switch;
pub mod macro_player;
pub mod remapper;
pub mod state_machine;
pub mod text_injector;
pub mod xkb_tracker;

pub use hotkey::{HotkeyMatcher, HotkeyOutcome, SUPPRESS_DUMMY_KEY};
pub use hotstring::{HotstringEngine, HotstringExpansion, MAX_RING_BUFFER_LEN};
pub use kill_switch::{KillSwitchDetector, HARDCODED_KILL_SWITCH};
pub use macro_player::{play_macro, play_macro_with_layout};
pub use remapper::Remapper;
pub use state_machine::{EngineOutput, StateMachine};
pub use text_injector::{
    emit_backspaces, inject_text, inject_text_with_layout, play_hotstring_expansion,
    play_hotstring_expansion_with_layout, TextInjectError, CLIPBOARD_RESTORE_DELAY,
    CLIPBOARD_SETTLE_DELAY, FAST_ASCII_MAX_LEN, KEY_EVENT_DELAY, PASTE_CHORD_STEP_DELAY,
    POST_BACKSPACE_DELAY, SHIFT_MODIFIER_DELAY,
};
pub use xkb_tracker::{ascii_char_to_key, KeyboardLayout, XkbTracker};
