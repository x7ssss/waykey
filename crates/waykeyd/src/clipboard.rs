use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use waykey_core::io::BoxFuture;
use waykey_core::{ClipboardBackend, ClipboardError};

/// Wayland clipboard backend backed by `wl-paste` and `wl-copy` (`wl-clipboard`).
#[derive(Debug, Default, Clone)]
pub struct WaylandClipboard;

impl WaylandClipboard {
    pub fn new() -> Self {
        Self
    }
}

impl ClipboardBackend for WaylandClipboard {
    fn get_text(&self) -> BoxFuture<'_, Result<Option<String>, ClipboardError>> {
        Box::pin(async move {
            let output = Command::new("wl-paste")
                .arg("--no-newline")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
                .map_err(|e| ClipboardError::Backend(format!("failed to invoke wl-paste: {e}")))?;

            if !output.status.success() {
                // Non-zero exit is normal when clipboard is empty or contains non-text MIME data.
                return Ok(None);
            }

            let text = String::from_utf8(output.stdout).map_err(|e| {
                ClipboardError::Backend(format!("wl-paste returned non-UTF-8 data: {e}"))
            })?;
            Ok(Some(text))
        })
    }

    fn set_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            let mut child = Command::new("wl-copy")
                .args(["--type", "text/plain;charset=utf-8"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| ClipboardError::Backend(format!("failed to spawn wl-copy: {e}")))?;

            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes()).await.map_err(|e| {
                    ClipboardError::Backend(format!("failed writing to wl-copy stdin: {e}"))
                })?;
                stdin.shutdown().await.map_err(|e| {
                    ClipboardError::Backend(format!("failed closing wl-copy stdin: {e}"))
                })?;
                drop(stdin);
            }

            let status = child
                .wait()
                .await
                .map_err(|e| ClipboardError::Backend(format!("wl-copy wait failed: {e}")))?;

            if !status.success() {
                return Err(ClipboardError::Backend(format!(
                    "wl-copy exited with status {status}"
                )));
            }

            Ok(())
        })
    }
}
