use crate::clipboard::{ClipboardBackend, ClipboardError};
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
pub const KEY_EVENT_DELAY: Duration = Duration::from_millis(4);

/// Delay around `LShift` press and release for shifted characters during direct `uinput` typing.
pub const SHIFT_MODIFIER_DELAY: Duration = Duration::from_millis(5);

/// Pause after erasing a hotstring trigger via `Backspace` before typing or pasting the replacement.
pub const POST_BACKSPACE_DELAY: Duration = Duration::from_millis(15);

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

/// Execute a complete hotstring expansion: erase trigger via backspaces, then inject replacement.
pub async fn play_hotstring_expansion(
    expansion: HotstringExpansion,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    if cancel.is_cancelled() {
        return Ok(());
    }

    if expansion.backspaces > 0 {
        emit_backspaces(sink.as_ref(), expansion.backspaces, &cancel).await?;
        if cancellable_sleep(POST_BACKSPACE_DELAY, &cancel).await {
            return Ok(());
        }
    }

    inject_text(
        &expansion.replacement,
        expansion.inject_mode,
        sink,
        clipboard,
        active_window,
        cancel,
    )
    .await
}

/// Inject UTF-8 `text` using either the fast ASCII `uinput` path or clipboard save -> paste -> restore.
pub async fn inject_text(
    text: &str,
    mode: InjectMode,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    if text.is_empty() || cancel.is_cancelled() {
        return Ok(());
    }

    let ascii_keys: Option<Vec<(KeyCode, bool)>> = text.chars().map(ascii_char_to_key).collect();
    let use_fast_ascii = match mode {
        InjectMode::Clipboard => false,
        InjectMode::Type => ascii_keys.is_some(),
        InjectMode::Auto => ascii_keys
            .as_ref()
            .is_some_and(|keys| keys.len() <= FAST_ASCII_MAX_LEN),
    };

    if use_fast_ascii {
        if let Some(keys) = ascii_keys {
            let total = keys.len();
            for (idx, (code, shifted)) in keys.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if shifted {
                    sink.emit(InputEvent::key_down(KeyCode::LShift))?;
                    sink.emit(InputEvent::Sync)?;
                    if cancellable_sleep(SHIFT_MODIFIER_DELAY, &cancel).await {
                        sink.emit(InputEvent::key_up(KeyCode::LShift))?;
                        sink.emit(InputEvent::Sync)?;
                        return Ok(());
                    }
                }

                sink.emit(InputEvent::key_down(code))?;
                sink.emit(InputEvent::Sync)?;
                let cancelled = cancellable_sleep(KEY_EVENT_DELAY, &cancel).await;
                sink.emit(InputEvent::key_up(code))?;
                sink.emit(InputEvent::Sync)?;

                if shifted {
                    if !cancelled {
                        let _ = cancellable_sleep(SHIFT_MODIFIER_DELAY, &cancel).await;
                    }
                    sink.emit(InputEvent::key_up(KeyCode::LShift))?;
                    sink.emit(InputEvent::Sync)?;
                }

                if cancelled || cancel.is_cancelled() {
                    return Ok(());
                }

                if idx + 1 < total && cancellable_sleep(KEY_EVENT_DELAY, &cancel).await {
                    return Ok(());
                }
            }
            return Ok(());
        }
    }

    // Unicode / long string / explicit clipboard path:
    // 1. Save current clipboard contents (best-effort; None if clipboard was empty).
    let saved = clipboard.get_text().await.ok().flatten();

    // 2. Write replacement text to clipboard.
    clipboard.set_text(text.to_string()).await?;

    // 3. Wait for the Wayland compositor to register the new clipboard offer before pasting.
    if cancellable_sleep(CLIPBOARD_SETTLE_DELAY, &cancel).await {
        if let Some(orig) = saved {
            let _ = clipboard.set_text(orig).await;
        }
        return Ok(());
    }

    // 4. Emit terminal-aware paste chord: Ctrl+Shift+V in terminals, Ctrl+V elsewhere.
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

    // 5. Wait asynchronously for the target app to consume the paste before restoring clipboard.
    if !aborted {
        let _ = cancellable_sleep(CLIPBOARD_RESTORE_DELAY, &cancel).await;
    }

    // 6. Restore original clipboard content if any was present.
    if let Some(orig) = saved {
        let _ = clipboard.set_text(orig).await;
    }

    Ok(())
}
