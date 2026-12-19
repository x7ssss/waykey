use crate::event::KeyState;
use crate::keycodes::KeyCode;
use xkbcommon::xkb;

/// XKB keycodes on Linux are always `evdev_code + 8`.
const EVDEV_TO_XKB_OFFSET: u32 = 8;

/// Active XKB keyboard layout + optional variant (e.g. `("us", "")`, `("bg", "phonetic")`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayout {
    pub layout: String,
    pub variant: String,
}

impl Default for KeyboardLayout {
    fn default() -> Self {
        Self {
            layout: "us".to_string(),
            variant: String::new(),
        }
    }
}

impl KeyboardLayout {
    /// Construct a normalized [`KeyboardLayout`] (empty layout defaults to `"us"`).
    pub fn new(layout: impl Into<String>, variant: impl Into<String>) -> Self {
        let raw_layout = layout.into();
        let trimmed_layout = raw_layout.trim();
        Self {
            layout: if trimmed_layout.is_empty() {
                "us".to_string()
            } else {
                trimmed_layout.to_string()
            },
            variant: variant.into().trim().to_string(),
        }
    }

    /// Returns `true` only for plain US QWERTY (`layout == "us"` and variant empty or `"basic"`).
    ///
    /// Layouts with different scancode mappings or dead keys (`"bg"`, `"de"`, `"us"+"dvorak"`,
    /// `"us"+"intl"`, etc.) return `false` so hotstrings safely fall back to clipboard injection.
    pub fn is_us_qwerty(&self) -> bool {
        self.layout.eq_ignore_ascii_case("us")
            && (self.variant.is_empty() || self.variant.eq_ignore_ascii_case("basic"))
    }
}

/// Wrapper around `xkbcommon::xkb::State` that is `Send` because ownership is strictly
/// exclusive (`&mut self`) and never shared concurrently across threads.
struct OwnedXkbState {
    _context: xkb::Context,
    _keymap: xkb::Keymap,
    state: xkb::State,
}

// SAFETY: `OwnedXkbState` exclusively owns its `xkb_context`, `xkb_keymap`, and `xkb_state`
// pointers and only exposes `&mut self` mutation (never `Sync`). Moving the entire bundle
// across threads (e.g. inside a `tokio::spawn` future) is safe.
unsafe impl Send for OwnedXkbState {}

impl OwnedXkbState {
    fn new(layout: &str, variant: &str) -> Option<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        let state = xkb::State::new(&keymap);
        Some(Self {
            _context: context,
            _keymap: keymap,
            state,
        })
    }

    fn feed_key(&mut self, code: KeyCode, state: KeyState) -> Option<String> {
        let xkb_code = xkb::Keycode::new(u32::from(code.to_evdev_code()) + EVDEV_TO_XKB_OFFSET);
        match state {
            KeyState::Pressed => {
                let text = self.state.key_get_utf8(xkb_code);
                self.state.update_key(xkb_code, xkb::KeyDirection::Down);
                normalize_xkb_utf8(text)
            }
            KeyState::Repeat => {
                let text = self.state.key_get_utf8(xkb_code);
                normalize_xkb_utf8(text)
            }
            KeyState::Released => {
                self.state.update_key(xkb_code, xkb::KeyDirection::Up);
                None
            }
        }
    }
}

/// Pure-Rust US-QWERTY fallback used only if `xkeyboard-config` data is unavailable.
#[derive(Debug, Default)]
struct FallbackUsState {
    lshift: bool,
    rshift: bool,
    caps_lock: bool,
}

impl FallbackUsState {
    fn feed_key(&mut self, code: KeyCode, state: KeyState) -> Option<String> {
        match code {
            KeyCode::LShift => {
                self.lshift = !matches!(state, KeyState::Released);
                return None;
            }
            KeyCode::RShift => {
                self.rshift = !matches!(state, KeyState::Released);
                return None;
            }
            KeyCode::CapsLock => {
                if matches!(state, KeyState::Pressed) {
                    self.caps_lock = !self.caps_lock;
                }
                return None;
            }
            _ => {}
        }

        if matches!(state, KeyState::Released) {
            return None;
        }

        let shift = self.lshift || self.rshift;
        fallback_keycode_to_char(code, shift, self.caps_lock).map(|c| c.to_string())
    }
}

enum TrackerBackend {
    Xkb(OwnedXkbState),
    Fallback(FallbackUsState),
}

/// Layout-aware keycode-to-UTF-8 translator backed by `libxkbcommon` (with an automatic
/// US-QWERTY fallback if system XKB rules cannot be compiled).
pub struct XkbTracker {
    backend: TrackerBackend,
    layout: String,
    variant: String,
}

impl XkbTracker {
    /// Create a new tracker for the given XKB layout and variant (defaults to `"us"`, `""`).
    pub fn new(layout: Option<&str>, variant: Option<&str>) -> Self {
        let layout_str = layout.unwrap_or("us").to_string();
        let variant_str = variant.unwrap_or("").to_string();

        let backend = match OwnedXkbState::new(&layout_str, &variant_str) {
            Some(xkb_state) => TrackerBackend::Xkb(xkb_state),
            None => TrackerBackend::Fallback(FallbackUsState::default()),
        };

        Self {
            backend,
            layout: layout_str,
            variant: variant_str,
        }
    }

    /// Returns `true` if backed by real `libxkbcommon` keymap state.
    pub fn is_using_xkbcommon(&self) -> bool {
        matches!(self.backend, TrackerBackend::Xkb(_))
    }

    /// Returns the configured layout name.
    pub fn layout(&self) -> &str {
        &self.layout
    }

    /// Returns the configured layout variant name.
    pub fn variant(&self) -> &str {
        &self.variant
    }

    /// Returns the active [`KeyboardLayout`].
    pub fn keyboard_layout(&self) -> KeyboardLayout {
        KeyboardLayout::new(&self.layout, &self.variant)
    }

    /// Returns `true` if the active layout is plain US QWERTY.
    pub fn is_us_qwerty(&self) -> bool {
        self.keyboard_layout().is_us_qwerty()
    }

    /// Switch the active XKB keymap dynamically (e.g. when KDE Plasma emits `layoutChanged`).
    pub fn set_layout(&mut self, layout: &str, variant: &str) {
        let normalized = KeyboardLayout::new(layout, variant);
        if self.layout == normalized.layout && self.variant == normalized.variant {
            return;
        }
        self.layout = normalized.layout;
        self.variant = normalized.variant;
        self.backend = match OwnedXkbState::new(&self.layout, &self.variant) {
            Some(xkb_state) => TrackerBackend::Xkb(xkb_state),
            None => TrackerBackend::Fallback(FallbackUsState::default()),
        };
    }

    /// Feed a key event into the layout state tracker and return any produced UTF-8 text.
    pub fn feed_key(&mut self, code: KeyCode, state: KeyState) -> Option<String> {
        match &mut self.backend {
            TrackerBackend::Xkb(xkb) => xkb.feed_key(code, state),
            TrackerBackend::Fallback(fb) => fb.feed_key(code, state),
        }
    }

    /// Reset modifier/lock state by rebuilding the XKB state cleanly.
    pub fn reset(&mut self) {
        self.backend = match OwnedXkbState::new(&self.layout, &self.variant) {
            Some(xkb_state) => TrackerBackend::Xkb(xkb_state),
            None => TrackerBackend::Fallback(FallbackUsState::default()),
        };
    }
}

impl Default for XkbTracker {
    fn default() -> Self {
        Self::new(None, None)
    }
}

fn normalize_xkb_utf8(raw: String) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' => cleaned.push('\n'),
            '\n' | '\t' => cleaned.push(ch),
            c if !c.is_control() => cleaned.push(c),
            _ => {}
        }
    }
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Maps a printable ASCII character (plus `' '`, `'\t'`, `'\n'`) to a US-QWERTY `(KeyCode, needs_shift)`
/// pair for the fast `uinput` ASCII typing path.
pub fn ascii_char_to_key(ch: char) -> Option<(KeyCode, bool)> {
    let pair = match ch {
        'a' => (KeyCode::A, false),
        'b' => (KeyCode::B, false),
        'c' => (KeyCode::C, false),
        'd' => (KeyCode::D, false),
        'e' => (KeyCode::E, false),
        'f' => (KeyCode::F, false),
        'g' => (KeyCode::G, false),
        'h' => (KeyCode::H, false),
        'i' => (KeyCode::I, false),
        'j' => (KeyCode::J, false),
        'k' => (KeyCode::K, false),
        'l' => (KeyCode::L, false),
        'm' => (KeyCode::M, false),
        'n' => (KeyCode::N, false),
        'o' => (KeyCode::O, false),
        'p' => (KeyCode::P, false),
        'q' => (KeyCode::Q, false),
        'r' => (KeyCode::R, false),
        's' => (KeyCode::S, false),
        't' => (KeyCode::T, false),
        'u' => (KeyCode::U, false),
        'v' => (KeyCode::V, false),
        'w' => (KeyCode::W, false),
        'x' => (KeyCode::X, false),
        'y' => (KeyCode::Y, false),
        'z' => (KeyCode::Z, false),
        'A' => (KeyCode::A, true),
        'B' => (KeyCode::B, true),
        'C' => (KeyCode::C, true),
        'D' => (KeyCode::D, true),
        'E' => (KeyCode::E, true),
        'F' => (KeyCode::F, true),
        'G' => (KeyCode::G, true),
        'H' => (KeyCode::H, true),
        'I' => (KeyCode::I, true),
        'J' => (KeyCode::J, true),
        'K' => (KeyCode::K, true),
        'L' => (KeyCode::L, true),
        'M' => (KeyCode::M, true),
        'N' => (KeyCode::N, true),
        'O' => (KeyCode::O, true),
        'P' => (KeyCode::P, true),
        'Q' => (KeyCode::Q, true),
        'R' => (KeyCode::R, true),
        'S' => (KeyCode::S, true),
        'T' => (KeyCode::T, true),
        'U' => (KeyCode::U, true),
        'V' => (KeyCode::V, true),
        'W' => (KeyCode::W, true),
        'X' => (KeyCode::X, true),
        'Y' => (KeyCode::Y, true),
        'Z' => (KeyCode::Z, true),
        '1' => (KeyCode::Num1, false),
        '2' => (KeyCode::Num2, false),
        '3' => (KeyCode::Num3, false),
        '4' => (KeyCode::Num4, false),
        '5' => (KeyCode::Num5, false),
        '6' => (KeyCode::Num6, false),
        '7' => (KeyCode::Num7, false),
        '8' => (KeyCode::Num8, false),
        '9' => (KeyCode::Num9, false),
        '0' => (KeyCode::Num0, false),
        '!' => (KeyCode::Num1, true),
        '@' => (KeyCode::Num2, true),
        '#' => (KeyCode::Num3, true),
        '$' => (KeyCode::Num4, true),
        '%' => (KeyCode::Num5, true),
        '^' => (KeyCode::Num6, true),
        '&' => (KeyCode::Num7, true),
        '*' => (KeyCode::Num8, true),
        '(' => (KeyCode::Num9, true),
        ')' => (KeyCode::Num0, true),
        '-' => (KeyCode::Minus, false),
        '_' => (KeyCode::Minus, true),
        '=' => (KeyCode::Equal, false),
        '+' => (KeyCode::Equal, true),
        '[' => (KeyCode::LeftBrace, false),
        '{' => (KeyCode::LeftBrace, true),
        ']' => (KeyCode::RightBrace, false),
        '}' => (KeyCode::RightBrace, true),
        '\\' => (KeyCode::Backslash, false),
        '|' => (KeyCode::Backslash, true),
        ';' => (KeyCode::Semicolon, false),
        ':' => (KeyCode::Semicolon, true),
        '\'' => (KeyCode::Apostrophe, false),
        '"' => (KeyCode::Apostrophe, true),
        '`' => (KeyCode::Grave, false),
        '~' => (KeyCode::Grave, true),
        ',' => (KeyCode::Comma, false),
        '<' => (KeyCode::Comma, true),
        '.' => (KeyCode::Dot, false),
        '>' => (KeyCode::Dot, true),
        '/' => (KeyCode::Slash, false),
        '?' => (KeyCode::Slash, true),
        ' ' => (KeyCode::Space, false),
        '\t' => (KeyCode::Tab, false),
        '\n' => (KeyCode::Enter, false),
        _ => return None,
    };
    Some(pair)
}

fn fallback_keycode_to_char(code: KeyCode, shift: bool, caps: bool) -> Option<char> {
    let upper = shift ^ caps;
    let ch = match code {
        KeyCode::A => {
            if upper {
                'A'
            } else {
                'a'
            }
        }
        KeyCode::B => {
            if upper {
                'B'
            } else {
                'b'
            }
        }
        KeyCode::C => {
            if upper {
                'C'
            } else {
                'c'
            }
        }
        KeyCode::D => {
            if upper {
                'D'
            } else {
                'd'
            }
        }
        KeyCode::E => {
            if upper {
                'E'
            } else {
                'e'
            }
        }
        KeyCode::F => {
            if upper {
                'F'
            } else {
                'f'
            }
        }
        KeyCode::G => {
            if upper {
                'G'
            } else {
                'g'
            }
        }
        KeyCode::H => {
            if upper {
                'H'
            } else {
                'h'
            }
        }
        KeyCode::I => {
            if upper {
                'I'
            } else {
                'i'
            }
        }
        KeyCode::J => {
            if upper {
                'J'
            } else {
                'j'
            }
        }
        KeyCode::K => {
            if upper {
                'K'
            } else {
                'k'
            }
        }
        KeyCode::L => {
            if upper {
                'L'
            } else {
                'l'
            }
        }
        KeyCode::M => {
            if upper {
                'M'
            } else {
                'm'
            }
        }
        KeyCode::N => {
            if upper {
                'N'
            } else {
                'n'
            }
        }
        KeyCode::O => {
            if upper {
                'O'
            } else {
                'o'
            }
        }
        KeyCode::P => {
            if upper {
                'P'
            } else {
                'p'
            }
        }
        KeyCode::Q => {
            if upper {
                'Q'
            } else {
                'q'
            }
        }
        KeyCode::R => {
            if upper {
                'R'
            } else {
                'r'
            }
        }
        KeyCode::S => {
            if upper {
                'S'
            } else {
                's'
            }
        }
        KeyCode::T => {
            if upper {
                'T'
            } else {
                't'
            }
        }
        KeyCode::U => {
            if upper {
                'U'
            } else {
                'u'
            }
        }
        KeyCode::V => {
            if upper {
                'V'
            } else {
                'v'
            }
        }
        KeyCode::W => {
            if upper {
                'W'
            } else {
                'w'
            }
        }
        KeyCode::X => {
            if upper {
                'X'
            } else {
                'x'
            }
        }
        KeyCode::Y => {
            if upper {
                'Y'
            } else {
                'y'
            }
        }
        KeyCode::Z => {
            if upper {
                'Z'
            } else {
                'z'
            }
        }
        KeyCode::Num1 => {
            if shift {
                '!'
            } else {
                '1'
            }
        }
        KeyCode::Num2 => {
            if shift {
                '@'
            } else {
                '2'
            }
        }
        KeyCode::Num3 => {
            if shift {
                '#'
            } else {
                '3'
            }
        }
        KeyCode::Num4 => {
            if shift {
                '$'
            } else {
                '4'
            }
        }
        KeyCode::Num5 => {
            if shift {
                '%'
            } else {
                '5'
            }
        }
        KeyCode::Num6 => {
            if shift {
                '^'
            } else {
                '6'
            }
        }
        KeyCode::Num7 => {
            if shift {
                '&'
            } else {
                '7'
            }
        }
        KeyCode::Num8 => {
            if shift {
                '*'
            } else {
                '8'
            }
        }
        KeyCode::Num9 => {
            if shift {
                '('
            } else {
                '9'
            }
        }
        KeyCode::Num0 => {
            if shift {
                ')'
            } else {
                '0'
            }
        }
        KeyCode::Minus => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        KeyCode::Equal => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        KeyCode::LeftBrace => {
            if shift {
                '{'
            } else {
                '['
            }
        }
        KeyCode::RightBrace => {
            if shift {
                '}'
            } else {
                ']'
            }
        }
        KeyCode::Backslash => {
            if shift {
                '|'
            } else {
                '\\'
            }
        }
        KeyCode::Semicolon => {
            if shift {
                ':'
            } else {
                ';'
            }
        }
        KeyCode::Apostrophe => {
            if shift {
                '"'
            } else {
                '\''
            }
        }
        KeyCode::Grave => {
            if shift {
                '~'
            } else {
                '`'
            }
        }
        KeyCode::Comma => {
            if shift {
                '<'
            } else {
                ','
            }
        }
        KeyCode::Dot => {
            if shift {
                '>'
            } else {
                '.'
            }
        }
        KeyCode::Slash => {
            if shift {
                '?'
            } else {
                '/'
            }
        }
        KeyCode::Space => ' ',
        KeyCode::Tab => '\t',
        KeyCode::Enter => '\n',
        _ => return None,
    };
    Some(ch)
}
