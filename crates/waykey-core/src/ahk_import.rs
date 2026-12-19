use crate::config::schema::{
    Config, HotkeyRule, HotstringRule, MacroAction, RemapRule, TapHoldMode, DEFAULT_TAP_TIMEOUT_MS,
};
use crate::keycodes::KeyCode;
use std::path::Path;

/// A line in an AutoHotkey script that could not be converted to a WayKey rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedLine {
    /// 1-based line number in the source `.ahk` file.
    pub line_no: usize,
    /// Trimmed raw source line.
    pub raw: String,
    /// Short human-readable explanation for why the line was skipped.
    pub reason: String,
}

/// Summary report returned after importing an AutoHotkey script into a [`Config`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub hotstrings_added: usize,
    pub remaps_added: usize,
    pub hotkeys_added: usize,
    pub duplicates_skipped: usize,
    pub unsupported: Vec<UnsupportedLine>,
}

impl ImportReport {
    /// Total number of new rules added across all categories.
    pub fn total_added(&self) -> usize {
        self.hotstrings_added + self.remaps_added + self.hotkeys_added
    }

    /// Concise human-readable summary string suitable for CLI and GUI display.
    pub fn summary_line(&self) -> String {
        let hs = pluralize(self.hotstrings_added, "hotstring", "hotstrings");
        let rm = pluralize(self.remaps_added, "remap", "remaps");
        let hk = pluralize(self.hotkeys_added, "hotkey", "hotkeys");
        if self.duplicates_skipped > 0 {
            let dup = pluralize(
                self.duplicates_skipped,
                "duplicate skipped",
                "duplicates skipped",
            );
            format!("Imported {hs}, {rm}, {hk} ({dup})")
        } else {
            format!("Imported {hs}, {rm}, {hk}")
        }
    }
}

fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {plural}")
    }
}

/// Read an AutoHotkey (`.ahk`) file from disk and merge supported rules into `config`.
pub fn import_ahk_file(
    path: impl AsRef<Path>,
    config: &mut Config,
) -> std::io::Result<ImportReport> {
    let content = std::fs::read_to_string(path)?;
    Ok(import_ahk_str(&content, config))
}

/// Parse an AutoHotkey (`.ahk`) script string and merge supported rules into `config`.
///
/// Existing rules in `config` are preserved; exact duplicates are skipped and counted.
/// Windows-only or unsupported constructs are recorded in [`ImportReport::unsupported`].
pub fn import_ahk_str(input: &str, config: &mut Config) -> ImportReport {
    let mut report = ImportReport::default();
    let cleaned_lines = strip_comments(input);
    let mut current_app_id: Option<String> = None;

    let mut i = 0;
    while i < cleaned_lines.len() {
        let (line_no, raw, code) = &cleaned_lines[i];
        let trimmed = code.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 1. Per-app context directives (#IfWinActive / #HotIf / #If)
        if let Some(directive_res) = try_parse_context_directive(trimmed) {
            match directive_res {
                Ok(new_app_id) => current_app_id = new_app_id,
                Err(reason) => {
                    report.unsupported.push(UnsupportedLine {
                        line_no: *line_no,
                        raw: raw.clone(),
                        reason,
                    });
                }
            }
            i += 1;
            continue;
        }

        // 2. Harmless AHK boilerplate directives
        if is_benign_directive(trimmed) {
            i += 1;
            continue;
        }

        // 3. Hotstrings: `:<opts>:<trigger>::<replacement>`
        if trimmed.starts_with(':') && trimmed.contains("::") {
            match parse_hotstring(trimmed) {
                Ok(rule) => merge_hotstring(config, rule, &mut report),
                Err(reason) => report.unsupported.push(UnsupportedLine {
                    line_no: *line_no,
                    raw: raw.clone(),
                    reason,
                }),
            }
            i += 1;
            continue;
        }

        // 4. Key remaps and hotkeys (contain `::`)
        if let Some((lhs_raw, rhs_raw)) = split_double_colon(trimmed) {
            let lhs = lhs_raw.trim();
            let rhs = rhs_raw.trim();

            if lhs.is_empty() {
                report.unsupported.push(UnsupportedLine {
                    line_no: *line_no,
                    raw: raw.clone(),
                    reason: "empty hotkey/remap trigger".to_string(),
                });
                i += 1;
                continue;
            }

            // Check if this is a 1:1 key remap (no hotkey modifiers on LHS, RHS is a single key name)
            if !has_hotkey_modifiers(lhs) && !rhs.is_empty() && rhs != "{" {
                if let (Some(from_code), Some(to_code)) = (
                    parse_ahk_key_name(strip_hotkey_prefixes(lhs).0),
                    parse_ahk_key_name(rhs),
                ) {
                    let rule = RemapRule {
                        from: from_code.to_string(),
                        to: to_code.to_string(),
                        hold: None,
                        tap_timeout_ms: DEFAULT_TAP_TIMEOUT_MS,
                        tap_hold_mode: TapHoldMode::default(),
                    };
                    merge_remap(config, rule, from_code, to_code, *line_no, raw, &mut report);
                    i += 1;
                    continue;
                }
            }

            // Otherwise, parse as a hotkey
            let parsed_trigger = match parse_hotkey_trigger(lhs) {
                Ok(t) => t,
                Err(reason) => {
                    report.unsupported.push(UnsupportedLine {
                        line_no: *line_no,
                        raw: raw.clone(),
                        reason,
                    });
                    // Skip any following brace block so its body doesn't produce noise
                    if rhs == "{" {
                        i = skip_brace_block(&cleaned_lines, i + 1);
                    } else {
                        i += 1;
                    }
                    continue;
                }
            };

            // Single-line hotkey body (not empty and not `{`)
            if !rhs.is_empty() && rhs != "{" {
                match parse_action_statement(rhs) {
                    Ok(actions) if !actions.is_empty() => {
                        let rule = HotkeyRule {
                            keys: parsed_trigger.keys,
                            app_id: current_app_id.clone(),
                            actions,
                            lua_file: None,
                            lua_func: None,
                            suppress: parsed_trigger.suppress,
                        };
                        merge_hotkey(config, rule, &mut report);
                    }
                    Ok(_) => {
                        report.unsupported.push(UnsupportedLine {
                            line_no: *line_no,
                            raw: raw.clone(),
                            reason: "hotkey produced no actions".to_string(),
                        });
                    }
                    Err(reason) => {
                        report.unsupported.push(UnsupportedLine {
                            line_no: *line_no,
                            raw: raw.clone(),
                            reason,
                        });
                    }
                }
                i += 1;
                continue;
            }

            // Multi-line hotkey block: either v2 `{ ... }` or v1 `... Return`
            let mut block_uses_braces = rhs == "{";
            let mut j = i + 1;

            // Check if `{` is placed on the next non-empty line
            if !block_uses_braces {
                let mut peek = j;
                while peek < cleaned_lines.len() && cleaned_lines[peek].2.trim().is_empty() {
                    peek += 1;
                }
                if peek < cleaned_lines.len() && cleaned_lines[peek].2.trim() == "{" {
                    block_uses_braces = true;
                    j = peek + 1;
                }
            }

            let mut actions = Vec::new();
            let mut block_had_unsupported = false;
            let mut brace_depth: usize = if block_uses_braces { 1 } else { 0 };

            while j < cleaned_lines.len() {
                let (b_line_no, b_raw, b_code) = &cleaned_lines[j];
                let b_trim = b_code.trim();

                if b_trim.is_empty() {
                    j += 1;
                    continue;
                }

                if block_uses_braces {
                    if b_trim == "}" {
                        brace_depth = brace_depth.saturating_sub(1);
                        j += 1;
                        if brace_depth == 0 {
                            break;
                        }
                        continue;
                    }
                } else {
                    // v1 block ends at `Return`, a new directive, or a new hotkey/hotstring
                    if b_trim.eq_ignore_ascii_case("return") {
                        j += 1;
                        break;
                    }
                    if b_trim.starts_with('#') || split_double_colon(b_trim).is_some() {
                        break;
                    }
                }

                // Track nested braces for unsupported control flow inside v2 blocks
                if block_uses_braces && b_trim.ends_with('{') {
                    brace_depth += 1;
                    block_had_unsupported = true;
                    report.unsupported.push(UnsupportedLine {
                        line_no: *b_line_no,
                        raw: b_raw.clone(),
                        reason: classify_unsupported_reason(b_trim),
                    });
                    j += 1;
                    continue;
                }

                // Ignore bare `return` inside v2 `{ ... }` block
                if block_uses_braces && b_trim.eq_ignore_ascii_case("return") {
                    j += 1;
                    continue;
                }

                match parse_action_statement(b_trim) {
                    Ok(mut stmt_actions) => actions.append(&mut stmt_actions),
                    Err(reason) => {
                        block_had_unsupported = true;
                        report.unsupported.push(UnsupportedLine {
                            line_no: *b_line_no,
                            raw: b_raw.clone(),
                            reason,
                        });
                    }
                }
                j += 1;
            }

            if !block_had_unsupported && !actions.is_empty() {
                let rule = HotkeyRule {
                    keys: parsed_trigger.keys,
                    app_id: current_app_id.clone(),
                    actions,
                    lua_file: None,
                    lua_func: None,
                    suppress: parsed_trigger.suppress,
                };
                merge_hotkey(config, rule, &mut report);
            } else if !block_had_unsupported && actions.is_empty() {
                report.unsupported.push(UnsupportedLine {
                    line_no: *line_no,
                    raw: raw.clone(),
                    reason: "hotkey block has no supported actions".to_string(),
                });
            }

            i = j;
            continue;
        }

        // 5. Anything else is unsupported (Windows-only calls, loops, functions, etc.)
        // If it starts a brace block (e.g., function definition or Loop { ... }), report the header
        // and skip the nested block cleanly or let lines be classified.
        report.unsupported.push(UnsupportedLine {
            line_no: *line_no,
            raw: raw.clone(),
            reason: classify_unsupported_reason(trimmed),
        });
        if trimmed.ends_with('{') {
            i = skip_brace_block(&cleaned_lines, i + 1);
        } else {
            i += 1;
        }
    }

    report
}

/// Strip `/* ... */` block comments and `;` line comments while preserving 1-based line numbers
/// and original raw lines.
fn strip_comments(input: &str) -> Vec<(usize, String, String)> {
    let mut result = Vec::new();
    let mut in_block_comment = false;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim_end_matches('\r');
        let raw_trimmed = line.trim().to_string();

        let mut cleaned = String::with_capacity(line.len());
        let chars: Vec<char> = line.chars().collect();
        let mut pos = 0;
        let mut in_double_quote = false;
        let mut in_single_quote = false;

        while pos < chars.len() {
            if in_block_comment {
                if chars[pos] == '*' && pos + 1 < chars.len() && chars[pos + 1] == '/' {
                    in_block_comment = false;
                    pos += 2;
                } else {
                    pos += 1;
                }
                continue;
            }

            let ch = chars[pos];

            // Handle backtick escape inside/outside quotes
            if ch == '`' && pos + 1 < chars.len() {
                cleaned.push(ch);
                cleaned.push(chars[pos + 1]);
                pos += 2;
                continue;
            }

            if !in_single_quote && ch == '"' {
                in_double_quote = !in_double_quote;
                cleaned.push(ch);
                pos += 1;
                continue;
            }

            if !in_double_quote && ch == '\'' {
                in_single_quote = !in_single_quote;
                cleaned.push(ch);
                pos += 1;
                continue;
            }

            if !in_double_quote && !in_single_quote {
                // Block comment start `/*`
                if ch == '/' && pos + 1 < chars.len() && chars[pos + 1] == '*' {
                    in_block_comment = true;
                    pos += 2;
                    continue;
                }

                // Line comment `;`: valid at start of line (ignoring leading whitespace)
                // or when preceded by whitespace.
                if ch == ';' {
                    let preceded_by_ws = pos == 0
                        || chars[..pos].iter().all(|c| c.is_whitespace())
                        || chars[pos - 1].is_whitespace();
                    if preceded_by_ws {
                        break;
                    }
                }
            }

            cleaned.push(ch);
            pos += 1;
        }

        result.push((line_no, raw_trimmed, cleaned));
    }

    result
}

/// Skip lines belonging to a `{ ... }` block starting right after the opening `{`.
fn skip_brace_block(lines: &[(usize, String, String)], start: usize) -> usize {
    let mut depth: usize = 1;
    let mut idx = start;
    while idx < lines.len() && depth > 0 {
        let t = lines[idx].2.trim();
        for ch in t.chars() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
        }
        idx += 1;
    }
    idx
}

/// Parse `#IfWinActive`, `#HotIf`, or `#If` context directives.
/// Returns `None` if the line is not a context directive.
fn try_parse_context_directive(trimmed: &str) -> Option<Result<Option<String>, String>> {
    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower == "#ifwinactive" || lower == "#hotif" || lower == "#if" {
        return Some(Ok(None));
    } else if let Some(r) = strip_prefix_ascii_ci(trimmed, "#ifwinactive") {
        if !r.starts_with(|c: char| c.is_whitespace() || c == ',') {
            return None;
        }
        r.trim_start_matches(|c: char| c.is_whitespace() || c == ',')
            .trim()
    } else if let Some(r) = strip_prefix_ascii_ci(trimmed, "#hotif") {
        if !r.starts_with(|c: char| c.is_whitespace()) {
            return None;
        }
        r.trim()
    } else {
        let r = strip_prefix_ascii_ci(trimmed, "#if")?;
        if !r.starts_with(|c: char| c.is_whitespace()) {
            return None;
        }
        r.trim()
    };

    if rest.is_empty() {
        return Some(Ok(None));
    }

    if let Some(app_id) = extract_ahk_exe(rest) {
        Some(Ok(Some(app_id)))
    } else {
        Some(Err(
            "only ahk_exe window filters are supported in #IfWinActive/#HotIf".to_string(),
        ))
    }
}

/// Extract `ahk_exe <name>` from a directive expression, stripping `.exe` and lowercasing.
fn extract_ahk_exe(expr: &str) -> Option<String> {
    let lower = expr.to_ascii_lowercase();
    let pos = lower.find("ahk_exe")?;
    let after = expr[pos + "ahk_exe".len()..].trim_start();
    if after.is_empty() {
        return None;
    }

    // Take token until whitespace, quote, closing paren, or comma
    let token: String = after
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ')' | ','))
        .collect();

    if token.is_empty() {
        return None;
    }

    let lower_tok = token.to_ascii_lowercase();
    let stripped = lower_tok.strip_suffix(".exe").unwrap_or(&lower_tok);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

/// Returns true for harmless AHK script header boilerplate directives.
fn is_benign_directive(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let prefixes = [
        "#requires",
        "#singleinstance",
        "#noenv",
        "#persistent",
        "#notrayicon",
        "#warn",
        "sendmode",
        "setworkingdir",
        "setbatchlines",
        "setkeydelay",
        "listlines",
    ];
    prefixes.iter().any(|p| {
        lower == *p
            || lower
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == ','))
    })
}

/// Parse an AHK hotstring line `:<opts>:<trigger>::<replacement>`.
fn parse_hotstring(trimmed: &str) -> Result<HotstringRule, String> {
    let after_first = trimmed
        .strip_prefix(':')
        .ok_or_else(|| "invalid hotstring syntax".to_string())?;
    let (opts_str, rest) = after_first
        .split_once(':')
        .ok_or_else(|| "invalid hotstring syntax (missing second ':')".to_string())?;
    let (trigger, replace_raw) = rest
        .split_once("::")
        .ok_or_else(|| "invalid hotstring syntax (missing '::')".to_string())?;

    if trigger.is_empty() {
        return Err("hotstring trigger cannot be empty".to_string());
    }
    if trigger.chars().count() > 64 {
        return Err("hotstring trigger exceeds 64 characters".to_string());
    }

    let mut immediate = false;
    let mut match_case = false;
    let opts_chars: Vec<char> = opts_str.chars().collect();
    let mut idx = 0;
    while idx < opts_chars.len() {
        let ch = opts_chars[idx];
        let next_is_zero = opts_chars.get(idx + 1) == Some(&'0');
        match ch {
            '*' => {
                immediate = !next_is_zero;
                if next_is_zero {
                    idx += 1;
                }
            }
            'c' | 'C' => {
                if next_is_zero {
                    match_case = false;
                    idx += 1;
                } else if opts_chars.get(idx + 1) == Some(&'1') {
                    // C1 = do not conform to typed case (case-insensitive)
                    match_case = false;
                    idx += 1;
                } else {
                    match_case = true;
                }
            }
            'x' | 'X' => {
                return Err("execute-mode hotstrings (:x:) are not supported".to_string());
            }
            // Common harmless hotstring options: o (omit ending char), ? (inside word), r/t (raw/text), b/z/k/s/i/p
            'o' | 'O' | '?' | 'r' | 'R' | 't' | 'T' | 'b' | 'B' | 'z' | 'Z' | '0' | '1' => {}
            _ => {}
        }
        idx += 1;
    }

    if replace_raw.is_empty() {
        return Err("multi-line or empty hotstring replacement is not supported".to_string());
    }

    let replace = unescape_ahk_text(replace_raw);

    Ok(HotstringRule {
        trigger: trigger.to_string(),
        replace,
        immediate,
        match_case,
        inject_mode: None,
    })
}

struct ParsedHotkeyTrigger {
    keys: Vec<String>,
    suppress: bool,
}

fn strip_hotkey_prefixes(lhs: &str) -> (&str, bool) {
    let mut s = lhs.trim();
    let mut suppress = true;
    loop {
        if let Some(rest) = s.strip_prefix('$') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('*') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('~') {
            suppress = false;
            s = rest;
        } else {
            break;
        }
    }
    (s, suppress)
}

fn has_hotkey_modifiers(lhs: &str) -> bool {
    let (s, _) = strip_hotkey_prefixes(lhs);
    let mut chars = s.chars().peekable();
    matches!(chars.peek(), Some('^' | '!' | '+' | '#' | '<' | '>')) && s.len() > 1
}

/// Parse an AHK hotkey LHS like `^!t`, `#+Enter`, `~LCtrl & c`, `>^a`, or `F1`.
fn parse_hotkey_trigger(lhs: &str) -> Result<ParsedHotkeyTrigger, String> {
    let (mut s, suppress) = strip_hotkey_prefixes(lhs);

    // Handle `Key1 & Key2` custom combination syntax
    if let Some((first, second)) = s.split_once('&') {
        let k1 = parse_ahk_key_name(first.trim())
            .ok_or_else(|| format!("unknown hotkey key '{}'", first.trim()))?;
        let k2 = parse_ahk_key_name(second.trim())
            .ok_or_else(|| format!("unknown hotkey key '{}'", second.trim()))?;
        return Ok(ParsedHotkeyTrigger {
            keys: vec![k1.to_string(), k2.to_string()],
            suppress,
        });
    }

    let mut keys: Vec<KeyCode> = Vec::new();
    while s.len() > 1 {
        if let Some(rest) = s.strip_prefix("<^") {
            push_unique(&mut keys, KeyCode::LCtrl);
            s = rest;
        } else if let Some(rest) = s.strip_prefix(">^") {
            push_unique(&mut keys, KeyCode::RCtrl);
            s = rest;
        } else if let Some(rest) = s.strip_prefix("<!") {
            push_unique(&mut keys, KeyCode::LAlt);
            s = rest;
        } else if let Some(rest) = s.strip_prefix(">!") {
            push_unique(&mut keys, KeyCode::RAlt);
            s = rest;
        } else if let Some(rest) = s.strip_prefix("<+") {
            push_unique(&mut keys, KeyCode::LShift);
            s = rest;
        } else if let Some(rest) = s.strip_prefix(">+") {
            push_unique(&mut keys, KeyCode::RShift);
            s = rest;
        } else if let Some(rest) = s.strip_prefix("<#") {
            push_unique(&mut keys, KeyCode::LSuper);
            s = rest;
        } else if let Some(rest) = s.strip_prefix(">#") {
            push_unique(&mut keys, KeyCode::RSuper);
            s = rest;
        } else if let Some(rest) = s.strip_prefix('^') {
            push_unique(&mut keys, KeyCode::LCtrl);
            s = rest;
        } else if let Some(rest) = s.strip_prefix('!') {
            push_unique(&mut keys, KeyCode::LAlt);
            s = rest;
        } else if let Some(rest) = s.strip_prefix('+') {
            push_unique(&mut keys, KeyCode::LShift);
            s = rest;
        } else if let Some(rest) = s.strip_prefix('#') {
            push_unique(&mut keys, KeyCode::LSuper);
            s = rest;
        } else {
            break;
        }
    }

    let trigger_key =
        parse_ahk_key_name(s.trim()).ok_or_else(|| format!("unknown hotkey key '{}'", s.trim()))?;
    push_unique(&mut keys, trigger_key);

    Ok(ParsedHotkeyTrigger {
        keys: keys.into_iter().map(|k| k.to_string()).collect(),
        suppress,
    })
}

fn push_unique(keys: &mut Vec<KeyCode>, code: KeyCode) {
    if !keys.contains(&code) {
        keys.push(code);
    }
}

/// Split a line on the first `::` that is outside quotes.
fn split_double_colon(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'`' => {
                i += 2;
                continue;
            }
            b'"' if !in_sq => in_dq = !in_dq,
            b'\'' if !in_dq => in_sq = !in_sq,
            b':' if !in_dq && !in_sq && bytes[i + 1] == b':' => {
                return Some((&line[..i], &line[i + 2..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse a single AHK action statement (`Send`, `SendInput`, `SendText`, `SendRaw`, `Sleep`).
fn parse_action_statement(stmt: &str) -> Result<Vec<MacroAction>, String> {
    let trimmed = stmt.trim();

    // Sleep(ms) or Sleep ms / Sleep, ms
    if let Some(arg) = parse_command_arg(trimmed, "sleep") {
        let ms_str = arg.trim();
        let ms = ms_str
            .parse::<u64>()
            .map_err(|_| format!("invalid Sleep duration '{ms_str}'"))?;
        return Ok(vec![MacroAction::SleepMs { ms }]);
    }

    // SendText / SendRaw -> literal TypeText
    for cmd in ["sendtext", "sendraw"] {
        if let Some(arg) = parse_command_arg(trimmed, cmd) {
            let text = unescape_ahk_text(&arg);
            if text.is_empty() {
                return Err(format!("{cmd} argument is empty"));
            }
            return Ok(vec![MacroAction::TypeText { text }]);
        }
    }

    // Send / SendInput / SendPlay / SendEvent -> parse AHK send syntax
    for cmd in ["sendinput", "sendplay", "sendevent", "send"] {
        if let Some(arg) = parse_command_arg(trimmed, cmd) {
            return parse_ahk_send_payload(&arg);
        }
    }

    Err(classify_unsupported_reason(trimmed))
}

/// Match either AHK v2 function call `Cmd("arg")` / `Cmd(arg)` or v1 command `Cmd, arg` / `Cmd arg`.
fn parse_command_arg(stmt: &str, cmd_lower: &str) -> Option<String> {
    let rest = strip_prefix_ascii_ci(stmt, cmd_lower)?;

    // v2 call syntax: `Cmd(...)`
    if let Some(inner) = rest.strip_prefix('(') {
        let inner = inner.trim();
        let body = inner.strip_suffix(')')?.trim();
        return Some(strip_quotes_if_wrapped(body));
    }

    // v1 command syntax: `Cmd, arg` or `Cmd arg`
    if rest.starts_with(|c: char| c.is_whitespace() || c == ',') {
        let arg = rest
            .trim_start_matches(|c: char| c.is_whitespace() || c == ',')
            .trim();
        // v1 expression `% "..."`
        if let Some(expr) = arg.strip_prefix('%') {
            return Some(strip_quotes_if_wrapped(expr.trim()));
        }
        return Some(arg.to_string());
    }

    None
}

fn strip_quotes_if_wrapped(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1].replace("\"\"", "\"")
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_string()
    }
}

/// Parse an AHK `Send`/`SendInput` payload (e.g. `"^l"`, `"Hello{Enter}"`, `"{Ctrl down}c{Ctrl up}"`).
fn parse_ahk_send_payload(payload: &str) -> Result<Vec<MacroAction>, String> {
    let text = unescape_ahk_text(payload);
    if text.is_empty() {
        return Err("Send payload is empty".to_string());
    }

    let mut actions: Vec<MacroAction> = Vec::new();
    let mut text_buf = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    let flush_text = |buf: &mut String, out: &mut Vec<MacroAction>| {
        if !buf.is_empty() {
            out.push(MacroAction::TypeText {
                text: std::mem::take(buf),
            });
        }
    };

    while i < chars.len() {
        let ch = chars[i];

        // Brace key token: `{Enter}`, `{Ctrl down}`, `{Tab 3}`, `{Text}...`
        if ch == '{' {
            if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == '}') {
                let token: String = chars[i + 1..i + 1 + close_rel].iter().collect();
                let token_trim = token.trim();

                // `{Text}` or `{Raw}` prefix means the remainder of the string is literal text
                if token_trim.eq_ignore_ascii_case("text") || token_trim.eq_ignore_ascii_case("raw")
                {
                    let remainder: String = chars[i + 2 + close_rel..].iter().collect();
                    text_buf.push_str(&remainder);
                    break;
                }

                flush_text(&mut text_buf, &mut actions);
                parse_brace_token(token_trim, &[], &mut actions)?;
                i += close_rel + 2;
                continue;
            }
        }

        // Modifier prefix(es) `^!+#` before a single key or `{Key}`
        if matches!(ch, '^' | '!' | '+' | '#') {
            let mut mods = Vec::new();
            let mut j = i;
            while j < chars.len() && matches!(chars[j], '^' | '!' | '+' | '#') {
                let m = match chars[j] {
                    '^' => KeyCode::LCtrl,
                    '!' => KeyCode::LAlt,
                    '+' => KeyCode::LShift,
                    '#' => KeyCode::LSuper,
                    _ => unreachable!(),
                };
                push_unique(&mut mods, m);
                j += 1;
            }

            if j < chars.len() {
                if chars[j] == '{' {
                    if let Some(close_rel) = chars[j + 1..].iter().position(|&c| c == '}') {
                        let token: String = chars[j + 1..j + 1 + close_rel].iter().collect();
                        flush_text(&mut text_buf, &mut actions);
                        parse_brace_token(token.trim(), &mods, &mut actions)?;
                        i = j + close_rel + 2;
                        continue;
                    }
                } else if let Some(key_code) = parse_ahk_key_name(&chars[j].to_string()) {
                    flush_text(&mut text_buf, &mut actions);
                    let mut chord: Vec<String> = mods.iter().map(|m| m.to_string()).collect();
                    if !mods.contains(&key_code) {
                        chord.push(key_code.to_string());
                    }
                    actions.push(MacroAction::SendKeys { keys: chord });
                    i = j + 1;
                    continue;
                }
            }
        }

        text_buf.push(ch);
        i += 1;
    }

    flush_text(&mut text_buf, &mut actions);

    if actions.is_empty() {
        return Err("Send payload produced no actions".to_string());
    }
    Ok(actions)
}

fn parse_brace_token(
    token: &str,
    mods: &[KeyCode],
    actions: &mut Vec<MacroAction>,
) -> Result<(), String> {
    if token.is_empty() {
        return Err("empty '{}' token in Send".to_string());
    }

    let parts: Vec<&str> = token.split_whitespace().collect();
    let key_code =
        parse_ahk_key_name(parts[0]).ok_or_else(|| format!("unknown key '{{{token}}}' in Send"))?;

    if parts.len() == 2 {
        if parts[1].eq_ignore_ascii_case("down") {
            actions.push(MacroAction::KeyDown {
                key: key_code.to_string(),
            });
            return Ok(());
        }
        if parts[1].eq_ignore_ascii_case("up") {
            actions.push(MacroAction::KeyUp {
                key: key_code.to_string(),
            });
            return Ok(());
        }
        if let Ok(repeat) = parts[1].parse::<usize>() {
            let count = repeat.min(50);
            let mut chord: Vec<String> = mods.iter().map(|m| m.to_string()).collect();
            if !mods.contains(&key_code) {
                chord.push(key_code.to_string());
            }
            for _ in 0..count {
                actions.push(MacroAction::SendKeys {
                    keys: chord.clone(),
                });
            }
            return Ok(());
        }
    }

    let mut chord: Vec<String> = mods.iter().map(|m| m.to_string()).collect();
    if !mods.contains(&key_code) {
        chord.push(key_code.to_string());
    }
    actions.push(MacroAction::SendKeys { keys: chord });
    Ok(())
}

/// Map standard AHK key names to WayKey's canonical [`KeyCode`].
pub fn parse_ahk_key_name(raw: &str) -> Option<KeyCode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed.to_ascii_lowercase().replace(['-', '_'], "");
    let mapped = match normalized.as_str() {
        "lwin" | "leftwin" => Some(KeyCode::LSuper),
        "rwin" | "rightwin" => Some(KeyCode::RSuper),
        "lcontrol" | "control" => Some(KeyCode::LCtrl),
        "rcontrol" => Some(KeyCode::RCtrl),
        "appskey" => Some(KeyCode::Menu),
        "lbutton" => Some(KeyCode::MouseLeft),
        "rbutton" => Some(KeyCode::MouseRight),
        "mbutton" => Some(KeyCode::MouseMiddle),
        "xbutton1" => Some(KeyCode::MouseSide),
        "xbutton2" => Some(KeyCode::MouseExtra),
        "numpad0" => Some(KeyCode::Kp0),
        "numpad1" => Some(KeyCode::Kp1),
        "numpad2" => Some(KeyCode::Kp2),
        "numpad3" => Some(KeyCode::Kp3),
        "numpad4" => Some(KeyCode::Kp4),
        "numpad5" => Some(KeyCode::Kp5),
        "numpad6" => Some(KeyCode::Kp6),
        "numpad7" => Some(KeyCode::Kp7),
        "numpad8" => Some(KeyCode::Kp8),
        "numpad9" => Some(KeyCode::Kp9),
        "numpadenter" => Some(KeyCode::KpEnter),
        "numpadadd" => Some(KeyCode::KpPlus),
        "numpadsub" => Some(KeyCode::KpMinus),
        "numpadmult" => Some(KeyCode::KpAsterisk),
        "numpaddiv" => Some(KeyCode::KpSlash),
        "numpaddot" => Some(KeyCode::KpDot),
        "volumemute" => Some(KeyCode::Mute),
        "mediaplaypause" => Some(KeyCode::PlayPause),
        "medianext" => Some(KeyCode::NextSong),
        "mediaprev" => Some(KeyCode::PrevSong),
        _ => None,
    };

    mapped.or_else(|| trimmed.parse::<KeyCode>().ok())
}

fn unescape_ahk_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '`' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('`') => out.push('`'),
                Some(';') => out.push(';'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('%') => out.push('%'),
                Some(',') => out.push(','),
                Some(other) => {
                    out.push('`');
                    out.push(other);
                }
                None => out.push('`'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    if s.len() < prefix_lower.len() || !s.is_char_boundary(prefix_lower.len()) {
        return None;
    }
    if s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower) {
        Some(&s[prefix_lower.len()..])
    } else {
        None
    }
}

/// Produce a short, human-readable reason for unsupported AHK lines.
fn classify_unsupported_reason(trimmed: &str) -> String {
    let lower = trimmed.to_ascii_lowercase();
    let head = lower
        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ',' | ':'))
        .next()
        .unwrap_or("");

    match head {
        "dllcall" => "DllCall is Windows-only".to_string(),
        "gui" => "AHK Gui is Windows-only".to_string(),
        "msgbox" => "MsgBox is not supported".to_string(),
        "winmove" | "winactivate" | "winclose" | "winwait" | "winwaitactive" | "winhide"
        | "winshow" | "winmaximize" | "winminimize" => {
            format!("{head} is a Windows window-management command")
        }
        "pixelsearch" | "pixelgetcolor" | "imagesearch" => {
            format!("{head} screen scraping is not supported on Wayland")
        }
        "controlsend" | "controlclick" | "postmessage" | "sendmessage" => {
            format!("{head} is Windows-only")
        }
        "regread" | "regwrite" | "regdelete" | "comobjcreate" | "comobject" => {
            format!("{head} is Windows-only")
        }
        "loop" | "while" | "for" => "loops are not supported (use a Lua script)".to_string(),
        "if" | "else" | "switch" => {
            "conditional control flow is not supported (use a Lua script)".to_string()
        }
        "run" | "runwait" => "Run command is not supported".to_string(),
        _ if lower.contains("dllcall(") => "DllCall is Windows-only".to_string(),
        _ if lower.contains("gui(") => "AHK Gui is Windows-only".to_string(),
        _ if lower.contains("msgbox(") => "MsgBox is not supported".to_string(),
        _ if trimmed.ends_with('{') && trimmed.contains('(') && trimmed.contains(')') => {
            "custom AHK functions are not supported (use a Lua script)".to_string()
        }
        _ => "unsupported AHK statement".to_string(),
    }
}

fn merge_hotstring(config: &mut Config, rule: HotstringRule, report: &mut ImportReport) {
    let is_dup = config.hotstrings.iter().any(|existing| {
        existing.trigger == rule.trigger
            && existing.replace == rule.replace
            && existing.immediate == rule.immediate
            && existing.match_case == rule.match_case
            && existing.inject_mode == rule.inject_mode
    });
    if is_dup {
        report.duplicates_skipped += 1;
    } else {
        config.hotstrings.push(rule);
        report.hotstrings_added += 1;
    }
}

fn merge_remap(
    config: &mut Config,
    rule: RemapRule,
    from_code: KeyCode,
    to_code: KeyCode,
    line_no: usize,
    raw: &str,
    report: &mut ImportReport,
) {
    for existing in &config.remaps {
        if existing.from.parse::<KeyCode>().ok() == Some(from_code) {
            if existing.to.parse::<KeyCode>().ok() == Some(to_code) && existing.hold.is_none() {
                report.duplicates_skipped += 1;
            } else {
                report.unsupported.push(UnsupportedLine {
                    line_no,
                    raw: raw.to_string(),
                    reason: format!("remap for key '{from_code}' already exists in config"),
                });
            }
            return;
        }
    }
    config.remaps.push(rule);
    report.remaps_added += 1;
}

fn merge_hotkey(config: &mut Config, rule: HotkeyRule, report: &mut ImportReport) {
    let new_keys: Option<Vec<KeyCode>> = rule
        .keys
        .iter()
        .map(|k| k.parse::<KeyCode>().ok())
        .collect();

    let is_dup = config.hotkeys.iter().any(|existing| {
        let existing_keys: Option<Vec<KeyCode>> = existing
            .keys
            .iter()
            .map(|k| k.parse::<KeyCode>().ok())
            .collect();
        let same_app = match (&existing.app_id, &rule.app_id) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        existing_keys == new_keys
            && same_app
            && existing.actions == rule.actions
            && existing.lua_file.is_none()
            && existing.suppress == rule.suppress
    });

    if is_dup {
        report.duplicates_skipped += 1;
    } else {
        config.hotkeys.push(rule);
        report.hotkeys_added += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompiledConfig;

    #[test]
    fn imports_v1_and_v2_hotstrings_with_options_and_comments() {
        let script = r#"
; Header comment
/*
  Multi-line block comment
  ::ignored::should not import
*/
::btw::by the way ; inline comment
:*:@@::email@example.com
:c:BTW::By The Way
:*c:sig::Regards,`nAlex
"#;

        let mut cfg = Config::default();
        let report = import_ahk_str(script, &mut cfg);

        assert_eq!(report.hotstrings_added, 4);
        assert_eq!(report.remaps_added, 0);
        assert_eq!(report.hotkeys_added, 0);
        assert_eq!(report.duplicates_skipped, 0);
        assert!(report.unsupported.is_empty(), "{:?}", report.unsupported);

        assert_eq!(cfg.hotstrings[0].trigger, "btw");
        assert_eq!(cfg.hotstrings[0].replace, "by the way");
        assert!(!cfg.hotstrings[0].immediate);
        assert!(!cfg.hotstrings[0].match_case);

        assert_eq!(cfg.hotstrings[1].trigger, "@@");
        assert_eq!(cfg.hotstrings[1].replace, "email@example.com");
        assert!(cfg.hotstrings[1].immediate);
        assert!(!cfg.hotstrings[1].match_case);

        assert_eq!(cfg.hotstrings[2].trigger, "BTW");
        assert_eq!(cfg.hotstrings[2].replace, "By The Way");
        assert!(!cfg.hotstrings[2].immediate);
        assert!(cfg.hotstrings[2].match_case);

        assert_eq!(cfg.hotstrings[3].trigger, "sig");
        assert_eq!(cfg.hotstrings[3].replace, "Regards,\nAlex");
        assert!(cfg.hotstrings[3].immediate);
        assert!(cfg.hotstrings[3].match_case);

        CompiledConfig::compile(cfg).expect("imported config must validate");
    }

    #[test]
    fn imports_key_remaps_and_maps_ahk_key_names() {
        let script = r#"
CapsLock::Esc
a::b
LWin::LCtrl
RAlt::Backspace
"#;

        let mut cfg = Config::default();
        let report = import_ahk_str(script, &mut cfg);

        assert_eq!(report.remaps_added, 4);
        assert!(report.unsupported.is_empty());
        assert_eq!(cfg.remaps[0].from, "CapsLock");
        assert_eq!(cfg.remaps[0].to, "Esc");
        assert_eq!(cfg.remaps[1].from, "A");
        assert_eq!(cfg.remaps[1].to, "B");
        assert_eq!(cfg.remaps[2].from, "LSuper");
        assert_eq!(cfg.remaps[2].to, "LCtrl");
        assert_eq!(cfg.remaps[3].from, "RAlt");
        assert_eq!(cfg.remaps[3].to, "Backspace");

        CompiledConfig::compile(cfg).expect("imported remaps must validate");
    }

    #[test]
    fn imports_v1_and_v2_hotkeys_with_app_context() {
        let script = r#"
#Requires AutoHotkey v2.0
#SingleInstance Force

^!h::SendText("hello world")

#IfWinActive ahk_exe Firefox.exe
!1::
    Send ^l
    Sleep 30
    SendInput https://github.com{Enter}
Return
#IfWinActive

#HotIf WinActive("ahk_exe kitty.exe")
^+k:: {
    Send("^c")
    Sleep(50)
    SendText("clear")
    Send("{Enter}")
}
#HotIf

#d::Send("^a")
"#;

        let mut cfg = Config::default();
        let report = import_ahk_str(script, &mut cfg);

        assert_eq!(report.hotkeys_added, 4);
        assert!(report.unsupported.is_empty(), "{:?}", report.unsupported);

        // Global hotkey 1
        assert_eq!(cfg.hotkeys[0].keys, vec!["LCtrl", "LAlt", "H"]);
        assert_eq!(cfg.hotkeys[0].app_id, None);
        assert_eq!(
            cfg.hotkeys[0].actions,
            vec![MacroAction::TypeText {
                text: "hello world".to_string()
            }]
        );

        // Firefox v1 multi-line hotkey
        assert_eq!(cfg.hotkeys[1].keys, vec!["LAlt", "Num1"]);
        assert_eq!(cfg.hotkeys[1].app_id.as_deref(), Some("firefox"));
        assert_eq!(
            cfg.hotkeys[1].actions,
            vec![
                MacroAction::SendKeys {
                    keys: vec!["LCtrl".to_string(), "L".to_string()]
                },
                MacroAction::SleepMs { ms: 30 },
                MacroAction::TypeText {
                    text: "https://github.com".to_string()
                },
                MacroAction::SendKeys {
                    keys: vec!["Enter".to_string()]
                },
            ]
        );

        // Kitty v2 brace block hotkey
        assert_eq!(cfg.hotkeys[2].keys, vec!["LCtrl", "LShift", "K"]);
        assert_eq!(cfg.hotkeys[2].app_id.as_deref(), Some("kitty"));
        assert_eq!(
            cfg.hotkeys[2].actions,
            vec![
                MacroAction::SendKeys {
                    keys: vec!["LCtrl".to_string(), "C".to_string()]
                },
                MacroAction::SleepMs { ms: 50 },
                MacroAction::TypeText {
                    text: "clear".to_string()
                },
                MacroAction::SendKeys {
                    keys: vec!["Enter".to_string()]
                },
            ]
        );

        // Reset back to global after bare #HotIf
        assert_eq!(cfg.hotkeys[3].keys, vec!["LSuper", "D"]);
        assert_eq!(cfg.hotkeys[3].app_id, None);

        CompiledConfig::compile(cfg).expect("imported hotkeys must validate");
    }

    #[test]
    fn merges_without_wiping_and_skips_exact_duplicates() {
        let mut cfg = Config::default();
        let first = r#"
::btw::by the way
CapsLock::Esc
^!t::Send("hi")
"#;
        let r1 = import_ahk_str(first, &mut cfg);
        assert_eq!(r1.hotstrings_added, 1);
        assert_eq!(r1.remaps_added, 1);
        assert_eq!(r1.hotkeys_added, 1);
        assert_eq!(r1.duplicates_skipped, 0);

        let second = r#"
::btw::by the way
:*:@@::a@b.com
CapsLock::Esc
^!t::Send("hi")
"#;
        let r2 = import_ahk_str(second, &mut cfg);
        assert_eq!(r2.hotstrings_added, 1);
        assert_eq!(r2.remaps_added, 0);
        assert_eq!(r2.hotkeys_added, 0);
        assert_eq!(r2.duplicates_skipped, 3);
        assert_eq!(cfg.hotstrings.len(), 2);
        assert_eq!(cfg.remaps.len(), 1);
        assert_eq!(cfg.hotkeys.len(), 1);

        assert_eq!(
            r2.summary_line(),
            "Imported 1 hotstring, 0 remaps, 0 hotkeys (3 duplicates skipped)"
        );
    }

    #[test]
    fn reports_windows_only_and_unsupported_lines_cleanly() {
        let script = r#"
::ok::works
DllCall("SetCursorPos", "int", 100, "int", 100)
MsgBox("Hello Windows")
Gui, Add, Text,, Hello
WinMove, Untitled - Notepad,, 0, 0, 800, 600
PixelSearch, Px, Py, 0, 0, 100, 100, 0xFF0000
Loop 5 {
    Send("x")
}
"#;

        let mut cfg = Config::default();
        let report = import_ahk_str(script, &mut cfg);

        assert_eq!(report.hotstrings_added, 1);
        assert_eq!(report.unsupported.len(), 6, "{:?}", report.unsupported);
        assert_eq!(report.unsupported[0].line_no, 3);
        assert!(report.unsupported[0].reason.contains("DllCall"));
        assert_eq!(report.unsupported[1].line_no, 4);
        assert!(report.unsupported[1].reason.contains("MsgBox"));
        assert_eq!(report.unsupported[2].line_no, 5);
        assert!(report.unsupported[2].reason.contains("Gui"));
        assert_eq!(report.unsupported[3].line_no, 6);
        assert!(report.unsupported[3].reason.contains("winmove"));
        assert_eq!(report.unsupported[4].line_no, 7);
        assert!(report.unsupported[4].reason.contains("pixelsearch"));
        assert_eq!(report.unsupported[5].line_no, 8);
        assert!(report.unsupported[5].reason.contains("loop"));

        CompiledConfig::compile(cfg).expect("config with skipped unsupported lines must validate");
    }
}
