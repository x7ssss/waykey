use crate::clipboard::ClipboardBackend;
use crate::config::{CompiledMacroAction, InjectMode};
use crate::engine::text_injector::{inject_text, TextInjectError};
use crate::event::InputEvent;
use crate::io::InputSink;
use crate::window::ActiveWindow;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Execute a compiled macro sequence asynchronously against `sink`.
///
/// Designed to run on a dedicated `tokio::spawn` task so `Sleep` delays and clipboard
/// operations never block the main `evdev` input loop. Honors `cancel` immediately.
pub async fn play_macro(
    actions: Vec<CompiledMacroAction>,
    sink: Arc<dyn InputSink>,
    clipboard: Arc<dyn ClipboardBackend>,
    active_window: ActiveWindow,
    default_inject_mode: InjectMode,
    cancel: CancellationToken,
) -> Result<(), TextInjectError> {
    for action in actions {
        if cancel.is_cancelled() {
            return Ok(());
        }

        match action {
            CompiledMacroAction::SendKeys(keys) => {
                for &code in &keys {
                    sink.emit(InputEvent::key_down(code))?;
                }
                sink.emit(InputEvent::Sync)?;
                for &code in keys.iter().rev() {
                    sink.emit(InputEvent::key_up(code))?;
                }
                sink.emit(InputEvent::Sync)?;
            }
            CompiledMacroAction::KeyDown(code) => {
                sink.emit(InputEvent::key_down(code))?;
                sink.emit(InputEvent::Sync)?;
            }
            CompiledMacroAction::KeyUp(code) => {
                sink.emit(InputEvent::key_up(code))?;
                sink.emit(InputEvent::Sync)?;
            }
            CompiledMacroAction::Sleep(duration) => {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(duration) => {}
                }
            }
            CompiledMacroAction::TypeText(text) => {
                inject_text(
                    &text,
                    default_inject_mode,
                    Arc::clone(&sink),
                    Arc::clone(&clipboard),
                    active_window.clone(),
                    cancel.clone(),
                )
                .await?;
            }
            CompiledMacroAction::MouseMove { dx, dy } => {
                sink.emit(InputEvent::MouseMove { dx, dy })?;
                sink.emit(InputEvent::Sync)?;
            }
            CompiledMacroAction::MouseClick(button) => {
                sink.emit(InputEvent::key_down(button))?;
                sink.emit(InputEvent::Sync)?;
                sink.emit(InputEvent::key_up(button))?;
                sink.emit(InputEvent::Sync)?;
            }
            CompiledMacroAction::MouseWheel(delta) => {
                sink.emit(InputEvent::MouseWheel { delta })?;
                sink.emit(InputEvent::Sync)?;
            }
        }
    }

    Ok(())
}
