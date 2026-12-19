use crate::io::BoxFuture;
use parking_lot::Mutex;
use std::sync::Arc;
use thiserror::Error;

/// MIME type used by KDE Plasma / Klipper and password managers (KeePassXC, Bitwarden, etc.)
/// to mark sensitive clipboard entries that must not be recorded in clipboard history or
/// overwritten by automation.
pub const KDE_PASSWORD_HINT_MIME: &str = "x-kde-passwordManagerHint";

/// Errors returned by clipboard read/write operations.
#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("clipboard backend error: {0}")]
    Backend(String),
    #[error("clipboard command timed out: {0}")]
    Timeout(String),
    #[error("clipboard contains sensitive password-manager data; refusing to overwrite")]
    SensitiveClipboard,
}

/// Snapshot of clipboard contents before a temporary hotstring/macro paste so it can be
/// restored faithfully (including non-text MIME types like `image/png`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardSnapshot {
    /// Clipboard was empty.
    Empty,
    /// Plain UTF-8 text.
    Text(String),
    /// Non-text binary data (e.g. `image/png`) with its MIME type.
    Binary { mime_type: String, data: Vec<u8> },
    /// Clipboard holds a sensitive password-manager entry (`x-kde-passwordManagerHint`);
    /// automation must not overwrite it.
    Sensitive,
}

/// Async abstraction over the desktop clipboard (`wl-paste`/`wl-copy` or in-memory mock).
pub trait ClipboardBackend: Send + Sync {
    /// Read current plain-text clipboard contents (`Ok(None)` if empty or non-text).
    fn get_text(&self) -> BoxFuture<'_, Result<Option<String>, ClipboardError>>;

    /// Write plain-text contents to the clipboard.
    fn set_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>>;

    /// Save the current clipboard snapshot (preserving non-text MIME types like `image/png`
    /// and detecting `x-kde-passwordManagerHint` sensitive entries).
    fn save_snapshot(&self) -> BoxFuture<'_, Result<ClipboardSnapshot, ClipboardError>> {
        Box::pin(async move {
            match self.get_text().await? {
                Some(text) => Ok(ClipboardSnapshot::Text(text)),
                None => Ok(ClipboardSnapshot::Empty),
            }
        })
    }

    /// Restore a previously saved clipboard snapshot.
    fn restore_snapshot(
        &self,
        snapshot: ClipboardSnapshot,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            match snapshot {
                ClipboardSnapshot::Text(text) => self.set_text(text).await,
                ClipboardSnapshot::Empty
                | ClipboardSnapshot::Binary { .. }
                | ClipboardSnapshot::Sensitive => Ok(()),
            }
        })
    }

    /// Write temporary hotstring/macro text to the clipboard, hinting to clipboard managers
    /// (such as KDE Klipper via `x-kde-passwordManagerHint=secret` / `wl-copy --sensitive`)
    /// not to pollute clipboard history.
    fn set_temporary_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        self.set_text(text)
    }
}

/// Recorded operation for deterministic assertions in [`MockClipboard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardOp {
    Get,
    Set(String),
    SetBinary { mime_type: String, len: usize },
    Clear,
}

/// In-memory [`ClipboardBackend`] for headless, deterministic tests.
#[derive(Clone)]
pub struct MockClipboard {
    snapshot: Arc<Mutex<ClipboardSnapshot>>,
    ops: Arc<Mutex<Vec<ClipboardOp>>>,
    fail_set: Arc<Mutex<Option<String>>>,
}

impl Default for MockClipboard {
    fn default() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(ClipboardSnapshot::Empty)),
            ops: Arc::new(Mutex::new(Vec::new())),
            fail_set: Arc::new(Mutex::new(None)),
        }
    }
}

impl MockClipboard {
    pub fn new(initial: Option<impl Into<String>>) -> Self {
        let snapshot = match initial {
            Some(s) => ClipboardSnapshot::Text(s.into()),
            None => ClipboardSnapshot::Empty,
        };
        Self {
            snapshot: Arc::new(Mutex::new(snapshot)),
            ops: Arc::new(Mutex::new(Vec::new())),
            fail_set: Arc::new(Mutex::new(None)),
        }
    }

    /// Create a mock clipboard pre-populated with binary data (e.g. `image/png`).
    pub fn with_binary(mime_type: impl Into<String>, data: Vec<u8>) -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(ClipboardSnapshot::Binary {
                mime_type: mime_type.into(),
                data,
            })),
            ops: Arc::new(Mutex::new(Vec::new())),
            fail_set: Arc::new(Mutex::new(None)),
        }
    }

    /// Create a mock clipboard holding a sensitive password-manager entry (`x-kde-passwordManagerHint`).
    pub fn with_sensitive() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(ClipboardSnapshot::Sensitive)),
            ops: Arc::new(Mutex::new(Vec::new())),
            fail_set: Arc::new(Mutex::new(None)),
        }
    }

    /// Configure subsequent `set_text` / `set_temporary_text` calls to fail with a timeout error.
    pub fn set_fail_on_write(&self, error_msg: Option<String>) {
        *self.fail_set.lock() = error_msg;
    }

    /// Current plain-text clipboard contents (`None` if empty, binary, or sensitive).
    pub fn current(&self) -> Option<String> {
        match &*self.snapshot.lock() {
            ClipboardSnapshot::Text(s) => Some(s.clone()),
            _ => None,
        }
    }

    /// Current full clipboard snapshot (including binary or sensitive state).
    pub fn current_snapshot(&self) -> ClipboardSnapshot {
        self.snapshot.lock().clone()
    }

    /// Ordered history of clipboard operations performed so far.
    pub fn ops(&self) -> Vec<ClipboardOp> {
        self.ops.lock().clone()
    }
}

impl ClipboardBackend for MockClipboard {
    fn get_text(&self) -> BoxFuture<'_, Result<Option<String>, ClipboardError>> {
        let val = {
            self.ops.lock().push(ClipboardOp::Get);
            match &*self.snapshot.lock() {
                ClipboardSnapshot::Text(s) => Some(s.clone()),
                _ => None,
            }
        };
        Box::pin(async move { Ok(val) })
    }

    fn set_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        if let Some(err_msg) = self.fail_set.lock().clone() {
            return Box::pin(async move { Err(ClipboardError::Timeout(err_msg)) });
        }
        {
            self.ops.lock().push(ClipboardOp::Set(text.clone()));
            *self.snapshot.lock() = ClipboardSnapshot::Text(text);
        }
        Box::pin(async move { Ok(()) })
    }

    fn save_snapshot(&self) -> BoxFuture<'_, Result<ClipboardSnapshot, ClipboardError>> {
        let snap = {
            self.ops.lock().push(ClipboardOp::Get);
            self.snapshot.lock().clone()
        };
        Box::pin(async move { Ok(snap) })
    }

    fn restore_snapshot(
        &self,
        snapshot: ClipboardSnapshot,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        Box::pin(async move {
            match snapshot {
                ClipboardSnapshot::Text(text) => {
                    self.ops.lock().push(ClipboardOp::Set(text.clone()));
                    *self.snapshot.lock() = ClipboardSnapshot::Text(text);
                }
                ClipboardSnapshot::Binary { mime_type, data } => {
                    self.ops.lock().push(ClipboardOp::SetBinary {
                        mime_type: mime_type.clone(),
                        len: data.len(),
                    });
                    *self.snapshot.lock() = ClipboardSnapshot::Binary { mime_type, data };
                }
                ClipboardSnapshot::Empty => {
                    self.ops.lock().push(ClipboardOp::Clear);
                    *self.snapshot.lock() = ClipboardSnapshot::Empty;
                }
                ClipboardSnapshot::Sensitive => {}
            }
            Ok(())
        })
    }

    fn set_temporary_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        if let Some(err_msg) = self.fail_set.lock().clone() {
            return Box::pin(async move { Err(ClipboardError::Timeout(err_msg)) });
        }
        {
            self.ops.lock().push(ClipboardOp::Set(text));
            // Simulate `wl-copy --sensitive` marking the clipboard with `x-kde-passwordManagerHint`
            // until `restore_snapshot` clears or overwrites it without the sensitive hint.
            *self.snapshot.lock() = ClipboardSnapshot::Sensitive;
        }
        Box::pin(async move { Ok(()) })
    }
}
