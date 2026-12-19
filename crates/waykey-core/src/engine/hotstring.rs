use crate::config::{CompiledHotstring, InjectMode};
use crate::engine::xkb_tracker::XkbTracker;
use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use std::collections::{HashSet, VecDeque};

/// Maximum rolling history kept in the hotstring ring buffer.
pub const MAX_RING_BUFFER_LEN: usize = 64;

/// A matched hotstring ready for asynchronous backspace + text injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotstringExpansion {
    /// Number of `KEY_BACKSPACE` taps required to erase the typed trigger (and boundary char).
    pub backspaces: usize,
    /// Final replacement text (with case-matching and preserved boundary char already applied).
    pub replacement: String,
    /// Configured injection mode (`Auto`, `Type`, or `Clipboard`).
    pub inject_mode: InjectMode,
}

/// Rolling ring-buffer hotstring matcher backed by [`XkbTracker`].
pub struct HotstringEngine {
    rules: Vec<CompiledHotstring>,
    tracker: XkbTracker,
    buffer: VecDeque<char>,
    active_shortcut_mods: HashSet<KeyCode>,
    last_match_was_word_boundary: bool,
}

impl HotstringEngine {
    pub fn new(
        rules: Vec<CompiledHotstring>,
        xkb_layout: Option<&str>,
        xkb_variant: Option<&str>,
    ) -> Self {
        Self {
            rules,
            tracker: XkbTracker::new(xkb_layout, xkb_variant),
            buffer: VecDeque::with_capacity(MAX_RING_BUFFER_LEN),
            active_shortcut_mods: HashSet::new(),
            last_match_was_word_boundary: false,
        }
    }

    /// Returns `true` if the most recent [`HotstringEngine::process_event`] call matched a
    /// word-boundary (non-immediate) hotstring.
    pub fn last_match_was_word_boundary(&self) -> bool {
        self.last_match_was_word_boundary
    }

    /// Replace hotstring rules while preserving XKB modifier state.
    pub fn set_rules(&mut self, rules: Vec<CompiledHotstring>) {
        self.rules = rules;
        self.buffer.clear();
    }

    /// Update the active XKB keyboard layout dynamically and clear the rolling buffer so
    /// partial characters from the previous layout cannot merge with the new layout.
    pub fn set_layout(&mut self, layout: &str, variant: &str) {
        self.tracker.set_layout(layout, variant);
        self.buffer.clear();
    }

    /// Returns `true` if the active XKB layout is plain US QWERTY.
    pub fn is_us_qwerty(&self) -> bool {
        self.tracker.is_us_qwerty()
    }

    /// Clear the rolling character buffer (e.g., on window focus change or pause).
    pub fn clear_buffer(&mut self) {
        self.buffer.clear();
    }

    /// Reset both the character buffer and XKB modifier state.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.active_shortcut_mods.clear();
        self.tracker.reset();
    }

    /// Current contents of the rolling ring buffer (primarily for diagnostics/tests).
    pub fn buffer_contents(&self) -> String {
        self.buffer.iter().collect()
    }

    /// Returns `true` if the underlying layout tracker is using `libxkbcommon`.
    pub fn is_using_xkbcommon(&self) -> bool {
        self.tracker.is_using_xkbcommon()
    }

    /// Process a post-remap [`InputEvent`] and return a [`HotstringExpansion`] if a trigger matched.
    pub fn process_event(&mut self, event: InputEvent) -> Option<HotstringExpansion> {
        self.last_match_was_word_boundary = false;

        let InputEvent::Key { code, state } = event else {
            return None;
        };

        // Always update shortcut modifier tracking (excluding Shift and RAlt/AltGr).
        if is_shortcut_modifier(code) {
            match state {
                KeyState::Pressed | KeyState::Repeat => {
                    self.active_shortcut_mods.insert(code);
                }
                KeyState::Released => {
                    self.active_shortcut_mods.remove(&code);
                }
            }
        }

        // Always keep XKB modifier/lock state synchronized on press AND release.
        let produced = self.tracker.feed_key(code, state);

        if matches!(state, KeyState::Released) {
            return None;
        }

        // Mouse clicks clear the hotstring buffer.
        if code.is_mouse_button() {
            self.buffer.clear();
            return None;
        }

        // Navigation / escape keys clear the buffer.
        if is_buffer_reset_key(code) {
            self.buffer.clear();
            return None;
        }

        // Backspace edits the rolling buffer in place.
        if code == KeyCode::Backspace {
            self.buffer.pop_back();
            return None;
        }

        // If a shortcut modifier (Ctrl/Alt/Super) is held, do not record characters and clear buffer.
        if !self.active_shortcut_mods.is_empty() && !is_shortcut_modifier(code) {
            self.buffer.clear();
            return None;
        }

        let text = produced?;
        let mut matched_expansion = None;
        let mut saw_newline = false;

        for ch in text.chars() {
            if ch == '\n' {
                saw_newline = true;
            }
            self.push_char(ch);
            if matched_expansion.is_none() {
                if let Some((exp, is_word_boundary)) = self.match_rules() {
                    self.buffer.clear();
                    self.last_match_was_word_boundary = is_word_boundary;
                    matched_expansion = Some(exp);
                }
            }
        }

        // Clear buffer on Enter even when no hotstring matched.
        if saw_newline {
            self.buffer.clear();
        }

        matched_expansion
    }

    fn push_char(&mut self, ch: char) {
        if self.buffer.len() >= MAX_RING_BUFFER_LEN {
            self.buffer.pop_front();
        }
        self.buffer.push_back(ch);
    }

    fn match_rules(&self) -> Option<(HotstringExpansion, bool)> {
        if self.rules.is_empty() || self.buffer.is_empty() {
            return None;
        }

        let buf: Vec<char> = self.buffer.iter().copied().collect();
        let buf_len = buf.len();

        for rule in &self.rules {
            let trigger_chars: Vec<char> = rule.trigger.chars().collect();
            let tlen = trigger_chars.len();
            if tlen == 0 {
                continue;
            }

            if rule.immediate {
                if buf_len < tlen {
                    continue;
                }
                let start = buf_len - tlen;
                let slice = &buf[start..];
                if !chars_match(slice, &trigger_chars, rule.match_case) {
                    continue;
                }
                if !left_boundary_ok(&buf, start, trigger_chars[0]) {
                    continue;
                }

                let typed: String = slice.iter().collect();
                let replacement = apply_case(&typed, &rule.replace, rule.match_case);
                let inject_mode = if self.tracker.is_us_qwerty() {
                    rule.inject_mode
                } else {
                    InjectMode::Clipboard
                };
                return Some((
                    HotstringExpansion {
                        backspaces: tlen,
                        replacement,
                        inject_mode,
                    },
                    false,
                ));
            } else {
                // Word-boundary trigger: requires at least trigger_len + 1 chars, ending with boundary.
                if buf_len < tlen + 1 {
                    continue;
                }
                let boundary_ch = buf[buf_len - 1];
                if !is_word_boundary(boundary_ch) {
                    continue;
                }
                let start = buf_len - 1 - tlen;
                let slice = &buf[start..buf_len - 1];
                if !chars_match(slice, &trigger_chars, rule.match_case) {
                    continue;
                }
                if !left_boundary_ok(&buf, start, trigger_chars[0]) {
                    continue;
                }

                let typed: String = slice.iter().collect();
                let mut replacement = apply_case(&typed, &rule.replace, rule.match_case);
                replacement.push(boundary_ch);
                let inject_mode = if self.tracker.is_us_qwerty() {
                    rule.inject_mode
                } else {
                    InjectMode::Clipboard
                };
                return Some((
                    HotstringExpansion {
                        backspaces: tlen + 1,
                        replacement,
                        inject_mode,
                    },
                    true,
                ));
            }
        }

        None
    }
}

fn is_shortcut_modifier(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::LCtrl | KeyCode::RCtrl | KeyCode::LAlt | KeyCode::LSuper | KeyCode::RSuper
    )
}

fn is_buffer_reset_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Esc
            | KeyCode::Delete
    )
}

/// Returns `true` if `ch` terminates a word-boundary hotstring.
pub fn is_word_boundary(ch: char) -> bool {
    ch.is_whitespace() || ch.is_ascii_punctuation()
}

fn left_boundary_ok(buf: &[char], start: usize, first_trigger_char: char) -> bool {
    // Triggers starting with punctuation (e.g., ":btw", ";sig") can match anywhere.
    if !first_trigger_char.is_alphanumeric() {
        return true;
    }
    if start == 0 {
        return true;
    }
    is_word_boundary(buf[start - 1])
}

fn chars_match(typed: &[char], trigger: &[char], case_insensitive: bool) -> bool {
    if typed.len() != trigger.len() {
        return false;
    }
    if !case_insensitive {
        return typed == trigger;
    }
    typed
        .iter()
        .zip(trigger.iter())
        .all(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
}

fn apply_case(typed: &str, replace: &str, match_case: bool) -> String {
    if !match_case {
        return replace.to_string();
    }

    let mut alphas = typed.chars().filter(|c| c.is_alphabetic());
    let Some(first_alpha) = alphas.next() else {
        return replace.to_string();
    };

    let all_upper = first_alpha.is_uppercase() && alphas.all(|c| c.is_uppercase());
    if all_upper {
        return replace.to_uppercase();
    }

    if first_alpha.is_uppercase() {
        let mut out = String::with_capacity(replace.len());
        let mut capitalized = false;
        for ch in replace.chars() {
            if !capitalized && ch.is_alphabetic() {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
                capitalized = true;
            } else {
                out.push(ch);
            }
        }
        return out;
    }

    replace.to_string()
}
