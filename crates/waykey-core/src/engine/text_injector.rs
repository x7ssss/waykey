use crate::clipboard::{ClipboardBackend, ClipboardError, ClipboardSnapshot};
use crate::config::InjectMode;
use crate::engine::hotstring::HotstringExpansion;
use crate::engine::xkb_tracker::ascii_char_to_key;
use crate::event::InputEvent;
use crate::io::{InputError, InputSink};
use crate::keycodes::KeyCode;
use crate::window::ActiveWindow;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Maximum length for the fast direct-keystroke ASCII injection path in `Auto` mode.
pub const FAST_ASCII_MAX_LEN: usize = 16;

/// Inter-event delay between key press/release and between consecutive keys during direct
/// `uinput` typing and backspace bursts so `libinput` / Wayland compositors never drop keys.
pub const KEY_EVENT_DELAY: Duration = Duration::from_millis(2);

/// Delay around `LShift` press and release for shifted characters during direct `uinput` typing.
pub const SHIFT_MODIFIER_DELAY: Duration = Duration::from_millis(3);

/// Pause after erasing a hotstring trigger via `Backspace` before typing or pasting the replacement.
pub const POST_BACKSPACE_DELAY: Duration = Duration::from_millis(8);

/// Delay after `wl-copy` exits so the Wayland compositor registers the new clipboard offer
/// before the paste chord is emitted.
pub const CLIPBOARD_SETTLE_DELAY: Duration = Duration::from_millis(50);

/// Delay between each phase of the paste chord: modifier down -> `V` down -> `V` up -> modifier up.
pub const PASTE_CHORD_STEP_DELAY: Duration = Duration::from_millis(10);

/// Asynchronous delay after releasing the paste chord (`Ctrl+V` / `Ctrl+Shift+V`) before restoring
/// the original clipboard content, giving the target application time to read the Wayland selection.
pub const CLIPBOARD_RESTORE_DELAY: Duration = Duration::from_millis(150);

/// Error returned while injecting hotstring expansions or `type_text` strings.
#[derive(Debug, Error)]
pub enum TextInjectError {
    #[error(transparent)]
    Input(#[from] InputError),
    #[error(transparent)]
    Clipboard(#[from] ClipboardError),
}

/// Returns `true` if `code` is a Shift, Alt, or Super modifier that would corrupt a
/// `Ctrl+V` or `Ctrl+Shift+V` paste chord if left physically depressed.
#[inline]
const fn is_paste_interfering_modifier(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::LShift
            | KeyCode::RShift
            | KeyCode::LAlt
            | KeyCode::RAlt
            | KeyCode::LSuper
            | KeyCode::RSuper
    )
}

/// Sleep for `duration`, returning `true` if `cancel` fired before the sleep completed.
async fn cancellable_sleep(duration: Duration, cancel: &CancellationToken) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

/// Emit `count` `KEY_BACKSPACE` press/release pairs asynchronously with inter-event pacing
/// to erase a typed hotstring trigger without dropping events.
pub async fn emit_backspaces(
    sink: &dyn InputSink,
    count: usize,
    cancel: &CancellationToken,
) -> Result<(), InputError> {
    for i in 0..count {
        if cancel.is_cancelled() {
            return Ok(());
        }
        sink.emit(InputEvent::key_down(KeyCode::Backspace))?;
        sink.emit(InputEvent::Sync)?;
        let cancelled = cancellable_sleep(KEY_EVENT_DELAY, cancel).await;
        sink.emit(InputEvent::key_up(KeyCode::Backspace))?;
        sink.emit(InputEvent::Sync)?;
        if cancelled {
            return Ok(());
        }
        if i + 1 < count && cancellable_sleep(KEY_EVENT_DELAY, cancel).await {
            return Ok(());
        }
    }
    Ok(())
}

/// Execute a complete hotstring expansion (assuming US QWERTY layout).
pub async fn play_hotstring_expansion(
    expansion: HotstringExpansion,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    play_hotstring_expansion_with_layout(expansion, sink, clipboard, active_window, true, cancel)
        .await
}

/// Execute a complete hotstring expansion with active keyboard layout awareness.
///
/// For clipboard-based expansions, the existing clipboard is saved and the replacement text is
/// written via `wl-copy` **before** any backspaces are emitted — guaranteeing the user's typed
/// trigger text is never erased if `wl-copy` fails, times out, or encounters a sensitive
/// password-manager clipboard entry (`x-kde-passwordManagerHint`).
pub async fn play_hotstring_expansion_with_layout(
    expansion: HotstringExpansion,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    is_us_qwerty: bool,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    if cancel.is_cancelled() {
        return Ok(());
    }

    let ascii_keys =
        resolve_fast_ascii_keys(&expansion.replacement, expansion.inject_mode, is_us_qwerty);

    if let Some(keys) = ascii_keys {
        // Release any physically held modifiers (e.g. LeftShift/RightShift while triggering
        // an immediate shifted hotstring like "!!") before backspaces and direct typing so
        // physical modifiers never alter Backspace or leak uppercase letters into the expansion.
        if release_held_modifiers(sink.as_ref(), &cancel).await? {
            return Ok(());
        }
        if expansion.backspaces > 0 {
            emit_backspaces(sink.as_ref(), expansion.backspaces, &cancel).await?;
            if cancellable_sleep(POST_BACKSPACE_DELAY, &cancel).await {
                return Ok(());
            }
        }
        return type_ascii_keys(keys, sink.as_ref(), &cancel).await;
    }

    inject_via_clipboard(
        &expansion.replacement,
        expansion.backspaces,
        sink,
        clipboard,
        active_window,
        cancel,
    )
    .await
}

/// Inject UTF-8 `text` using either the fast ASCII `uinput` path (when on US QWERTY)
/// or clipboard save -> paste -> restore.
pub async fn inject_text(
    text: &str,
    mode: InjectMode,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    inject_text_with_layout(text, mode, sink, clipboard, active_window, true, cancel).await
}

/// Inject UTF-8 `text` with active keyboard layout awareness.
///
/// Automatically falls back to clipboard injection when `is_us_qwerty` is `false` or when
/// any character cannot be mapped cleanly to a US-QWERTY keycode.
pub async fn inject_text_with_layout(
    text: &str,
    mode: InjectMode,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    is_us_qwerty: bool,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    if text.is_empty() || cancel.is_cancelled() {
        return Ok(());
    }

    if let Some(keys) = resolve_fast_ascii_keys(text, mode, is_us_qwerty) {
        return type_ascii_keys(keys, sink.as_ref(), &cancel).await;
    }

    inject_via_clipboard(text, 0, sink, clipboard, active_window, cancel).await
}

fn resolve_fast_ascii_keys(
    text: &str,
    mode: InjectMode,
    is_us_qwerty: bool,
) -> Option<Vec<(KeyCode, bool)>> {
    // Never emit hardcoded US-QWERTY scancodes when a non-US layout (e.g. Cyrillic, German,
    // Dvorak) is active — always fall back to clipboard injection.
    if !is_us_qwerty || matches!(mode, InjectMode::Clipboard) {
        return None;
    }

    let ascii_keys: Vec<(KeyCode, bool)> =
        text.chars().map(ascii_char_to_key).collect::<Option<_>>()?;
    match mode {
        InjectMode::Clipboard => None,
        InjectMode::Type => Some(ascii_keys),
        InjectMode::Auto => (ascii_keys.len() <= FAST_ASCII_MAX_LEN).then_some(ascii_keys),
    }
}

/// Release any physically depressed Shift/Ctrl/Alt/Super keys on the virtual `uinput` device
/// so they do not interfere with direct-typed keystrokes or backspaces.
///
/// Returns `Ok(true)` if `cancel` fired during the settle pause.
async fn release_held_modifiers(
    sink: &dyn InputSink,
    cancel: &CancellationToken,
) -> Result<bool, TextInjectError> {
    let held_modifiers = sink.pressed_modifiers();
    if held_modifiers.is_empty() {
        return Ok(false);
    }
    for &modifier in &held_modifiers {
        sink.emit(InputEvent::key_up(modifier))?;
        sink.emit(InputEvent::Sync)?;
    }
    Ok(cancellable_sleep(SHIFT_MODIFIER_DELAY, cancel).await)
}

async fn type_ascii_keys(
    keys: Vec<(KeyCode, bool)>,
    sink: &dyn InputSink,
    cancel: &CancellationToken,
) -> Result<(), TextInjectError> {
    // Release any physically held Shift/Ctrl/Alt/Super modifiers before typing so
    // shifted triggers (e.g. "!!") or hotkey modifiers never leak into typed output.
    if release_held_modifiers(sink, cancel).await? {
        return Ok(());
    }

    let total = keys.len();
    for (idx, (code, shifted)) in keys.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if shifted {
            sink.emit(InputEvent::key_down(KeyCode::LShift))?;
            sink.emit(InputEvent::Sync)?;
            if cancellable_sleep(SHIFT_MODIFIER_DELAY, cancel).await {
                sink.emit(InputEvent::key_up(KeyCode::LShift))?;
                sink.emit(InputEvent::Sync)?;
                return Ok(());
            }
        }

        // If the target key is already depressed on the virtual uinput device (for example,
        // the user is still physically holding Spacebar while `:btw ` expands into
        // `"by the way "`), release it first so Linux `uinput` does not drop the synthetic
        // `value == 1` press as a duplicate.
        if sink.is_key_pressed(code) {
            sink.emit(InputEvent::key_up(code))?;
            sink.emit(InputEvent::Sync)?;
            if cancellable_sleep(KEY_EVENT_DELAY, cancel).await {
                if shifted {
                    sink.emit(InputEvent::key_up(KeyCode::LShift))?;
                    sink.emit(InputEvent::Sync)?;
                }
                return Ok(());
            }
        }

        sink.emit(InputEvent::key_down(code))?;
        sink.emit(InputEvent::Sync)?;
        let cancelled = cancellable_sleep(KEY_EVENT_DELAY, cancel).await;
        sink.emit(InputEvent::key_up(code))?;
        sink.emit(InputEvent::Sync)?;

        if shifted {
            if !cancelled {
                let _ = cancellable_sleep(SHIFT_MODIFIER_DELAY, cancel).await;
            }
            sink.emit(InputEvent::key_up(KeyCode::LShift))?;
            sink.emit(InputEvent::Sync)?;
        }

        if cancelled || cancel.is_cancelled() {
            return Ok(());
        }

        if idx + 1 < total && cancellable_sleep(KEY_EVENT_DELAY, cancel).await {
            return Ok(());
        }
    }
    Ok(())
}

async fn inject_via_clipboard(
    text: &str,
    backspaces: usize,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    if text.is_empty() || cancel.is_cancelled() {
        return Ok(());
    }

    // 1. Save current clipboard snapshot FIRST (preserving images/binary MIME types and
    //    detecting sensitive password-manager entries before modifying anything).
    let saved = match clipboard.save_snapshot().await {
        Ok(ClipboardSnapshot::Sensitive) => {
            return Err(TextInjectError::Clipboard(
                ClipboardError::SensitiveClipboard,
            ));
        }
        Ok(snap) => snap,
        Err(_) => ClipboardSnapshot::Empty,
    };

    // 2. Write replacement text to clipboard FIRST (with Klipper sensitive hint).
    //    If this fails or times out, return immediately WITHOUT emitting any backspaces
    //    so the user's typed trigger text is never lost.
    clipboard.set_temporary_text(text.to_string()).await?;

    // 3..8. Execute backspaces, settle delay, paste chord, and post-paste delay inside an inner
    //       async block so clipboard restoration in step 9 ALWAYS runs afterwards — even if
    //       emission errors or cancellation occurs mid-paste — preventing `wl-copy --sensitive`
    //       from ever leaving `x-kde-passwordManagerHint` behind and locking WayKey out.
    let paste_result: Result<(), TextInjectError> = async {
        // 3. Only AFTER wl-copy has succeeded, erase the trigger text via backspaces (if any).
        if backspaces > 0 {
            emit_backspaces(sink.as_ref(), backspaces, &cancel).await?;
            if cancellable_sleep(POST_BACKSPACE_DELAY, &cancel).await {
                return Ok(());
            }
        }

        // 4. Wait for the Wayland compositor to register the new clipboard offer before pasting.
        if cancellable_sleep(CLIPBOARD_SETTLE_DELAY, &cancel).await {
            return Ok(());
        }

        // 5. Temporarily release any physically held Shift/Alt/Super modifiers that would corrupt
        //    the Ctrl+V / Ctrl+Shift+V paste chord.
        let temporarily_released: Vec<KeyCode> = sink
            .pressed_modifiers()
            .into_iter()
            .filter(|&m| is_paste_interfering_modifier(m))
            .collect();

        if !temporarily_released.is_empty() {
            for &m in &temporarily_released {
                sink.emit(InputEvent::key_up(m))?;
                sink.emit(InputEvent::Sync)?;
            }
            if cancellable_sleep(PASTE_CHORD_STEP_DELAY, &cancel).await {
                return Ok(());
            }
        }

        // 6. Emit terminal-aware paste chord: Ctrl+Shift+V in terminals, Ctrl+V elsewhere.
        //    Hold modifier(s) -> wait 10 ms -> V down -> wait 10 ms -> V up -> wait 10 ms -> release modifier(s).
        let modifiers: &[KeyCode] = if active_window.is_terminal {
            &[KeyCode::LCtrl, KeyCode::LShift]
        } else {
            &[KeyCode::LCtrl]
        };

        for &modifier in modifiers {
            sink.emit(InputEvent::key_down(modifier))?;
            sink.emit(InputEvent::Sync)?;
        }

        let mut aborted = cancellable_sleep(PASTE_CHORD_STEP_DELAY, &cancel).await;
        if !aborted {
            sink.emit(InputEvent::key_down(KeyCode::V))?;
            sink.emit(InputEvent::Sync)?;
            aborted = cancellable_sleep(PASTE_CHORD_STEP_DELAY, &cancel).await;
            sink.emit(InputEvent::key_up(KeyCode::V))?;
            sink.emit(InputEvent::Sync)?;
            if !aborted {
                aborted = cancellable_sleep(PASTE_CHORD_STEP_DELAY, &cancel).await;
            }
        }

        for &modifier in modifiers.iter().rev() {
            sink.emit(InputEvent::key_up(modifier))?;
            sink.emit(InputEvent::Sync)?;
        }

        // 7. Restore any temporarily released physical modifiers cleanly (unless cancelled).
        if !aborted && !cancel.is_cancelled() && !temporarily_released.is_empty() {
            for &m in &temporarily_released {
                sink.emit(InputEvent::key_down(m))?;
                sink.emit(InputEvent::Sync)?;
            }
        }

        // 8. Wait asynchronously for the target app to consume the paste before restoring clipboard.
        if !aborted {
            let _ = cancellable_sleep(CLIPBOARD_RESTORE_DELAY, &cancel).await;
        }

        Ok(())
    }
    .await;

    // 9. Always restore original clipboard snapshot (empty -> clear, plain text, or binary MIME
    //    like image/png) without the sensitive hint so WayKey never locks itself out.
    if let Err(err) = clipboard.restore_snapshot(saved).await {
        tracing::warn!(error = %err, "failed to restore clipboard snapshot after hotstring paste");
    }

    paste_result
}
