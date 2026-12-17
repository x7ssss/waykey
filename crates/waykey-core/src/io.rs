use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::mpsc;

/// Errors returned by input sources and sinks.
#[derive(Debug, Error)]
pub enum InputError {
    #[error("input stream closed")]
    Closed,
    #[error("input backend error: {0}")]
    Backend(String),
}

/// Boxed future helper for async trait methods without external proc-macro crates.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Abstraction over a source of normalized [`InputEvent`]s (real `evdev` or in-memory mock).
pub trait InputSource: Send {
    /// Receive the next normalized input event, or `None` when the source terminates cleanly.
    fn next_event(&mut self) -> BoxFuture<'_, Option<InputEvent>>;

    /// Non-blocking drain of any additional already-queued input event without awaiting.
    ///
    /// Used by the daemon loop to drain bursts of queued events in exact order on every wakeup.
    fn try_next_event(&mut self) -> Option<InputEvent> {
        None
    }
}

/// Abstraction over a sink for virtual [`InputEvent`]s (real `uinput` or in-memory mock).
pub trait InputSink: Send + Sync {
    /// Emit a single input event.
    fn emit(&self, event: InputEvent) -> Result<(), InputError>;

    /// Emit a batch of input events in order.
    fn emit_batch(&self, events: &[InputEvent]) -> Result<(), InputError> {
        for &event in events {
            self.emit(event)?;
        }
        Ok(())
    }

    /// Release all currently depressed virtual keys so no modifier remains stuck on exit.
    fn release_all_keys(&self) -> Result<(), InputError>;
}

/// In-memory [`InputSource`] backed by a Tokio channel for deterministic, rootless tests.
pub struct MockInputSource {
    rx: mpsc::UnboundedReceiver<InputEvent>,
}

/// Handle to feed events into a [`MockInputSource`].
#[derive(Clone)]
pub struct MockInputFeeder {
    tx: mpsc::UnboundedSender<InputEvent>,
}

impl MockInputSource {
    /// Create a paired `(MockInputFeeder, MockInputSource)` channel.
    pub fn channel() -> (MockInputFeeder, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (MockInputFeeder { tx }, Self { rx })
    }

    /// Create a [`MockInputSource`] pre-populated with a fixed sequence of events.
    pub fn from_events<I: IntoIterator<Item = InputEvent>>(events: I) -> Self {
        let (feeder, source) = Self::channel();
        for ev in events {
            let _ = feeder.send(ev);
        }
        source
    }
}

impl MockInputFeeder {
    /// Push a single event into the mock stream.
    pub fn send(&self, event: InputEvent) -> Result<(), InputError> {
        self.tx.send(event).map_err(|_| InputError::Closed)
    }
}

impl InputSource for MockInputSource {
    fn next_event(&mut self) -> BoxFuture<'_, Option<InputEvent>> {
        Box::pin(async move { self.rx.recv().await })
    }

    fn try_next_event(&mut self) -> Option<InputEvent> {
        self.rx.try_recv().ok()
    }
}

/// In-memory [`InputSink`] that records every emitted event and tracks currently depressed keys.
#[derive(Clone, Default)]
pub struct MockInputSink {
    recorded: Arc<Mutex<Vec<InputEvent>>>,
    pressed_keys: Arc<Mutex<HashSet<KeyCode>>>,
}

impl MockInputSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of all events emitted so far.
    pub fn events(&self) -> Vec<InputEvent> {
        self.recorded.lock().clone()
    }

    /// Clear recorded events (keeps pressed key state intact).
    pub fn clear(&self) {
        self.recorded.lock().clear();
    }

    /// Currently depressed virtual keys tracked by this sink.
    pub fn pressed_keys(&self) -> HashSet<KeyCode> {
        self.pressed_keys.lock().clone()
    }
}

impl InputSink for MockInputSink {
    fn emit(&self, event: InputEvent) -> Result<(), InputError> {
        if let InputEvent::Key { code, state } = event {
            let mut pressed = self.pressed_keys.lock();
            match state {
                KeyState::Pressed | KeyState::Repeat => {
                    pressed.insert(code);
                }
                KeyState::Released => {
                    pressed.remove(&code);
                }
            }
        }
        self.recorded.lock().push(event);
        Ok(())
    }

    fn release_all_keys(&self) -> Result<(), InputError> {
        let keys: Vec<KeyCode> = {
            let mut pressed = self.pressed_keys.lock();
            let drained: Vec<KeyCode> = pressed.iter().copied().collect();
            pressed.clear();
            drained
        };
        let mut recorded = self.recorded.lock();
        for code in keys {
            recorded.push(InputEvent::key_up(code));
        }
        if !recorded.is_empty() {
            recorded.push(InputEvent::Sync);
        }
        Ok(())
    }
}
