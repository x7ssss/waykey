use parking_lot::Mutex;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, warn};
use waykey_core::io::BoxFuture;
use waykey_core::{ClipboardBackend, ClipboardError, ClipboardSnapshot, KDE_PASSWORD_HINT_MIME};

/// Strict timeout applied to every `wl-copy` and `wl-paste` subprocess invocation so
/// Wayland compositor focus bugs (e.g. Plasma 6.5) can never hang `waykeyd`.
pub const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(2);

/// Classification of the clipboard's advertised MIME types before saving a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotMimeChoice {
    /// Clipboard is empty.
    Empty,
    /// Clipboard contains `x-kde-passwordManagerHint`; must not be overwritten.
    Sensitive,
    /// Clipboard contains plain UTF-8 text.
    Text(String),
    /// Clipboard contains non-text binary data (e.g. `image/png`) to preserve verbatim.
    Binary(String),
}

/// Choose how to snapshot the clipboard given the list of offered MIME types from
/// `wl-paste --list-types`.
pub fn select_snapshot_mime(mime_types: &[String]) -> SnapshotMimeChoice {
    let cleaned: Vec<&str> = mime_types
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    if cleaned.is_empty() {
        return SnapshotMimeChoice::Empty;
    }

    // Never overwrite password-manager secrets.
    if cleaned
        .iter()
        .any(|m| m.eq_ignore_ascii_case(KDE_PASSWORD_HINT_MIME))
    {
        return SnapshotMimeChoice::Sensitive;
    }

    // Preserve images (e.g. screenshots / copied images) before falling back to plain text,
    // preferring lossless `image/png` when available.
    if let Some(png) = cleaned.iter().find(|m| m.eq_ignore_ascii_case("image/png")) {
        return SnapshotMimeChoice::Binary((*png).to_string());
    }
    if let Some(img) = cleaned
        .iter()
        .find(|m| m.to_ascii_lowercase().starts_with("image/"))
    {
        return SnapshotMimeChoice::Binary((*img).to_string());
    }

    // Standard UTF-8 plain text.
    for preferred in ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"] {
        if let Some(found) = cleaned.iter().find(|m| m.eq_ignore_ascii_case(preferred)) {
            return SnapshotMimeChoice::Text((*found).to_string());
        }
    }

    // Any other non-text MIME type: preserve as binary.
    SnapshotMimeChoice::Binary(cleaned[0].to_string())
}

/// Run a `tokio::process::Command` with a strict timeout, killing the child if it hangs.
pub async fn run_output_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output, ClipboardError> {
    cmd.kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| ClipboardError::Backend(format!("failed to spawn {label}: {e}")))?;

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(ClipboardError::Backend(format!("{label} wait failed: {e}"))),
        Err(_) => Err(ClipboardError::Timeout(format!(
            "{label} timed out after {}ms",
            timeout.as_millis()
        ))),
    }
}

/// Run a subprocess with `stdout` and `stderr` redirected to `/dev/null` and optional `stdin`
/// payload under a strict timeout.
///
/// Using `Stdio::null()` for stdout/stderr and `child.wait()` (rather than `Stdio::piped()` +
/// `wait_with_output()`) is critical for `wl-copy`: `wl-copy` forks a background daemon to serve
/// the Wayland clipboard, which inherits open pipe FDs and would otherwise cause `wait_with_output`
/// to hang until timeout even after the foreground process exits in ~5ms.
async fn run_command_null_stdio(
    program: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<(), ClipboardError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| ClipboardError::Backend(format!("failed to spawn {program}: {e}")))?;

    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            match tokio::time::timeout(timeout, async {
                stdin.write_all(bytes).await?;
                stdin.shutdown().await
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(ClipboardError::Backend(format!(
                        "failed writing to {program} stdin: {e}"
                    )));
                }
                Err(_) => {
                    return Err(ClipboardError::Timeout(format!(
                        "{program} stdin write timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
            }
            drop(stdin);
        }
    }

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            if !status.success() {
                return Err(ClipboardError::Backend(format!(
                    "{program} exited with status {status}"
                )));
            }
            Ok(())
        }
        Ok(Err(e)) => Err(ClipboardError::Backend(format!(
            "{program} wait failed: {e}"
        ))),
        Err(_) => Err(ClipboardError::Timeout(format!(
            "{program} timed out after {}ms",
            timeout.as_millis()
        ))),
    }
}

/// Write `bytes` to `wl-copy` with the given CLI arguments under a strict timeout.
async fn run_wl_copy_bytes(
    args: &[&str],
    bytes: &[u8],
    timeout: Duration,
) -> Result<(), ClipboardError> {
    run_command_null_stdio("wl-copy", args, Some(bytes), timeout).await
}

/// Clear the Wayland clipboard via `wl-copy --clear` under a strict timeout.
async fn run_wl_copy_clear(timeout: Duration) -> Result<(), ClipboardError> {
    run_command_null_stdio("wl-copy", &["--clear"], None, timeout).await
}

/// Wayland clipboard backend backed by `wl-paste` and `wl-copy` (`wl-clipboard`).
///
/// Features:
/// - Strict 2-second timeout on every subprocess call (with `kill_on_drop`)
/// - Spawns `wl-copy` with `Stdio::null()` for stdout/stderr so its forked background daemon
///   never blocks foreground exit
/// - Preserves non-text MIME types (e.g. `image/png`) across hotstring save/restore
/// - Skips overwriting sensitive password-manager entries (`x-kde-passwordManagerHint`), while
///   recognizing and recovering from any leftover temporary snippet written by WayKey itself
/// - Uses `wl-copy --sensitive` (which sets `x-kde-passwordManagerHint=secret` in `wl-clipboard >= 2.2`)
///   for temporary hotstring writes so Klipper does not record snippets in clipboard history,
///   automatically falling back to plain `wl-copy --type text/plain;charset=utf-8` on non-zero exit.
#[derive(Debug, Clone)]
pub struct WaylandClipboard {
    timeout: Duration,
    sensitive_supported: Arc<AtomicBool>,
    last_temp_text: Arc<Mutex<Option<String>>>,
}

impl Default for WaylandClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl WaylandClipboard {
    pub fn new() -> Self {
        Self {
            timeout: CLIPBOARD_CMD_TIMEOUT,
            sensitive_supported: Arc::new(AtomicBool::new(true)),
            last_temp_text: Arc::new(Mutex::new(None)),
        }
    }

    async fn list_mime_types(&self) -> Result<Vec<String>, ClipboardError> {
        let mut cmd = Command::new("wl-paste");
        cmd.arg("--list-types")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = run_output_with_timeout(cmd, self.timeout, "wl-paste --list-types").await?;
        if !output.status.success() {
            // Non-zero exit is normal when the clipboard is empty.
            return Ok(Vec::new());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.lines().map(|l| l.trim().to_string()).collect())
    }

    async fn paste_mime_bytes(&self, mime_type: &str) -> Result<Option<Vec<u8>>, ClipboardError> {
        let mut cmd = Command::new("wl-paste");
        cmd.args(["--no-newline", "--type", mime_type])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let output = run_output_with_timeout(cmd, self.timeout, "wl-paste").await?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(output.stdout))
    }
}

impl ClipboardBackend for WaylandClipboard {
    fn get_text(&self) -> BoxFuture<'_, Result<Option<String>, ClipboardError>> {
        Box::pin(async move {
            let mut cmd = Command::new("wl-paste");
            cmd.arg("--no-newline")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let output = run_output_with_timeout(cmd, self.timeout, "wl-paste").await?;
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
            run_wl_copy_bytes(
                &["--type", "text/plain;charset=utf-8"],
                text.as_bytes(),
                self.timeout,
            )
            .await?;
            *self.last_temp_text.lock() = None;
            Ok(())
        })
    }

    fn save_snapshot(&self) -> BoxFuture<'_, Result<ClipboardSnapshot, ClipboardError>> {
        Box::pin(async move {
            let mimes = self.list_mime_types().await?;
            match select_snapshot_mime(&mimes) {
                SnapshotMimeChoice::Empty => Ok(ClipboardSnapshot::Empty),
                SnapshotMimeChoice::Sensitive => {
                    let prev_temp = self.last_temp_text.lock().clone();
                    if let Some(prev) = prev_temp {
                        if let Ok(Some(current)) = self.get_text().await {
                            if current == prev {
                                debug!(
                                    "detected leftover WayKey temporary sensitive clipboard entry; treating as empty to prevent self-lockout"
                                );
                                return Ok(ClipboardSnapshot::Empty);
                            }
                        }
                    }
                    Ok(ClipboardSnapshot::Sensitive)
                }
                SnapshotMimeChoice::Text(mime) => {
                    let Some(bytes) = self.paste_mime_bytes(&mime).await? else {
                        return Ok(ClipboardSnapshot::Empty);
                    };
                    let text = String::from_utf8(bytes).map_err(|e| {
                        ClipboardError::Backend(format!("wl-paste returned non-UTF-8 data: {e}"))
                    })?;
                    Ok(ClipboardSnapshot::Text(text))
                }
                SnapshotMimeChoice::Binary(mime) => {
                    let Some(bytes) = self.paste_mime_bytes(&mime).await? else {
                        return Ok(ClipboardSnapshot::Empty);
                    };
                    Ok(ClipboardSnapshot::Binary {
                        mime_type: mime,
                        data: bytes,
                    })
                }
            }
        })
    }

    fn restore_snapshot(
        &self,
        snapshot: ClipboardSnapshot,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            match snapshot {
                ClipboardSnapshot::Sensitive => Ok(()),
                ClipboardSnapshot::Empty => {
                    run_wl_copy_clear(self.timeout).await?;
                    *self.last_temp_text.lock() = None;
                    Ok(())
                }
                ClipboardSnapshot::Text(text) => {
                    run_wl_copy_bytes(
                        &["--type", "text/plain;charset=utf-8"],
                        text.as_bytes(),
                        self.timeout,
                    )
                    .await?;
                    *self.last_temp_text.lock() = None;
                    Ok(())
                }
                ClipboardSnapshot::Binary { mime_type, data } => {
                    run_wl_copy_bytes(&["--type", &mime_type], &data, self.timeout).await?;
                    *self.last_temp_text.lock() = None;
                    Ok(())
                }
            }
        })
    }

    fn set_temporary_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            if self.sensitive_supported.load(Ordering::Relaxed) {
                match run_wl_copy_bytes(
                    &["--sensitive", "--type", "text/plain;charset=utf-8"],
                    text.as_bytes(),
                    self.timeout,
                )
                .await
                {
                    Ok(()) => {
                        *self.last_temp_text.lock() = Some(text);
                        return Ok(());
                    }
                    Err(ClipboardError::Backend(msg)) => {
                        debug!(
                            error = %msg,
                            "wl-copy --sensitive exited non-zero; falling back to plain wl-copy"
                        );
                        self.sensitive_supported.store(false, Ordering::Relaxed);
                    }
                    Err(err) => {
                        warn!(error = %err, "wl-copy --sensitive failed");
                        return Err(err);
                    }
                }
            }

            run_wl_copy_bytes(
                &["--type", "text/plain;charset=utf-8"],
                text.as_bytes(),
                self.timeout,
            )
            .await?;
            *self.last_temp_text.lock() = None;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_snapshot_mime_detects_sensitive_images_and_text() {
        assert_eq!(select_snapshot_mime(&[]), SnapshotMimeChoice::Empty);

        // Password manager hint always wins over text/plain.
        assert_eq!(
            select_snapshot_mime(&[
                "text/plain;charset=utf-8".to_string(),
                "x-kde-passwordManagerHint".to_string(),
            ]),
            SnapshotMimeChoice::Sensitive
        );

        // Image clipboard (e.g. screenshot) preserves image/png.
        assert_eq!(
            select_snapshot_mime(&["text/uri-list".to_string(), "image/png".to_string()]),
            SnapshotMimeChoice::Binary("image/png".to_string())
        );

        // Standard plain text.
        assert_eq!(
            select_snapshot_mime(&[
                "text/html".to_string(),
                "text/plain;charset=utf-8".to_string(),
            ]),
            SnapshotMimeChoice::Text("text/plain;charset=utf-8".to_string())
        );
    }

    #[tokio::test]
    async fn run_output_with_timeout_kills_hung_subprocess() {
        let mut cmd = Command::new("sleep");
        cmd.arg("10");
        let err = run_output_with_timeout(cmd, Duration::from_millis(50), "sleep")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClipboardError::Timeout(_)),
            "expected Timeout error, got {err:?}"
        );
    }

    #[tokio::test]
    async fn run_command_null_stdio_does_not_hang_when_child_forks_background_daemon() {
        // Simulates `wl-copy`, which reads stdin, forks a long-lived background process,
        // and exits immediately in the foreground. With Stdio::null() on stdout/stderr,
        // waiting on the foreground child must return immediately instead of timing out.
        let start = std::time::Instant::now();
        run_command_null_stdio(
            "sh",
            &["-c", "cat >/dev/null; (sleep 2) & exit 0"],
            Some(b"hello clipboard"),
            Duration::from_millis(500),
        )
        .await
        .expect("foreground child with forked background process must not time out");
        assert!(
            start.elapsed() < Duration::from_millis(400),
            "expected immediate return after foreground exit, took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn run_command_null_stdio_reports_nonzero_exit_as_backend_error() {
        let err = run_command_null_stdio("sh", &["-c", "exit 2"], None, Duration::from_millis(500))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClipboardError::Backend(_)),
            "expected Backend error on non-zero exit, got {err:?}"
        );
    }
}
