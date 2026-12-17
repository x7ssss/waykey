use crate::io::BoxFuture;
use parking_lot::Mutex;
use std::sync::Arc;
use thiserror::Error;

/// Errors returned by clipboard read/write operations.
#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("clipboard backend error: {0}")]
    Backend(String),
}

/// Async abstraction over the desktop clipboard (`wl-paste`/`wl-copy` or in-memory mock).
pub trait ClipboardBackend: Send + Sync {
    /// Read current plain-text clipboard contents (`Ok(None)` if empty or non-text).
    fn get_text(&self) -> BoxFuture<'_, Result<Option<String>, ClipboardError>>;

    /// Write plain-text contents to the clipboard.
    fn set_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>>;
}

/// Recorded operation for deterministic assertions in [`MockClipboard`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardOp {
    Get,
    Set(String),
}

/// In-memory [`ClipboardBackend`] for headless, deterministic tests.
#[derive(Clone, Default)]
pub struct MockClipboard {
    content: Arc<Mutex<Option<String>>>,
    ops: Arc<Mutex<Vec<ClipboardOp>>>,
}

impl MockClipboard {
    pub fn new(initial: Option<impl Into<String>>) -> Self {
        Self {
            content: Arc::new(Mutex::new(initial.map(Into::into))),
            ops: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Current clipboard contents.
    pub fn current(&self) -> Option<String> {
        self.content.lock().clone()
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
            self.content.lock().clone()
        };
        Box::pin(async move { Ok(val) })
    }

    fn set_text(&self, text: String) -> BoxFuture<'_, Result<(), ClipboardError>> {
        {
            self.ops.lock().push(ClipboardOp::Set(text.clone()));
            *self.content.lock() = Some(text);
        }
        Box::pin(async move { Ok(()) })
    }
}
