use crate::event::{InputEvent, KeyState};
use crate::keycodes::KeyCode;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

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

    /// Return currently depressed modifier keys tracked by this sink (sorted for determinism).
    ///
    /// Used by the text injector to temporarily release interfering physical modifiers
    /// (Shift/Alt/Super) before emitting a clipboard paste chord (`Ctrl+V` / `Ctrl+Shift+V`).
    fn pressed_modifiers(&self) -> Vec<KeyCode> {
        Vec::new()
    }

    /// Return `true` if `code` is currently marked as pressed on this virtual sink.
    ///
    /// Used by the direct text injector to release a physically held trigger key (such as
    /// `Space` held slightly too long after triggering `:btw `) before emitting a synthetic
    /// press of that same key, preventing Linux `uinput` from dropping duplicate `value == 1`.
    fn is_key_pressed(&self, _code: KeyCode) -> bool {
        false
    }
}

enum SinkCommand {
    Emit(InputEvent),
    EmitBatch(Vec<InputEvent>),
    ReleaseAllKeys,
    Flush(oneshot::Sender<()>),
}

/// Single-writer serialized async queue wrapping any [`InputSink`].
///
/// Guarantees that every event and atomic batch from physical passthrough, macros,
/// hotstrings, and Lua scripts is written to the underlying `uinput` sink in strict FIFO
/// order from a single consumer task without interleaving.
pub struct SerializedInputSink {
    tx: mpsc::UnboundedSender<SinkCommand>,
    pressed_keys: Arc<Mutex<HashSet<KeyCode>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl SerializedInputSink {
    /// Wrap `inner` in a serialized async writer queue.
    pub fn new(inner: Arc<dyn InputSink>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<SinkCommand>();
        let worker = tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    SinkCommand::Emit(ev) => {
                        let _ = inner.emit(ev);
                    }
                    SinkCommand::EmitBatch(batch) => {
                        let _ = inner.emit_batch(&batch);
                    }
                    SinkCommand::ReleaseAllKeys => {
                        let _ = inner.release_all_keys();
                    }
                    SinkCommand::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self {
            tx,
            pressed_keys: Arc::new(Mutex::new(HashSet::new())),
            worker: Mutex::new(Some(worker)),
        }
    }

    /// Wait until all previously queued events have been written to the underlying sink.
    pub async fn flush(&self) {
        let (done_tx, done_rx) = oneshot::channel();
        if self.tx.send(SinkCommand::Flush(done_tx)).is_ok() {
            let _ = done_rx.await;
        }
    }

    /// Flush all queued events and stop the writer worker task cleanly.
    pub async fn shutdown(&self) {
        self.flush().await;
        let handle = self.worker.lock().take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn track_key(&self, event: InputEvent) {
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
    }
}

impl InputSink for SerializedInputSink {
    fn emit(&self, event: InputEvent) -> Result<(), InputError> {
        self.track_key(event);
        self.tx
            .send(SinkCommand::Emit(event))
            .map_err(|_| InputError::Closed)
    }

    fn emit_batch(&self, events: &[InputEvent]) -> Result<(), InputError> {
        if events.is_empty() {
            return Ok(());
        }
        for &ev in events {
            self.track_key(ev);
        }
        self.tx
            .send(SinkCommand::EmitBatch(events.to_vec()))
            .map_err(|_| InputError::Closed)
    }

    fn release_all_keys(&self) -> Result<(), InputError> {
        self.pressed_keys.lock().clear();
        self.tx
            .send(SinkCommand::ReleaseAllKeys)
            .map_err(|_| InputError::Closed)
    }

    fn pressed_modifiers(&self) -> Vec<KeyCode> {
        let mut mods: Vec<KeyCode> = self
            .pressed_keys
            .lock()
            .iter()
            .copied()
            .filter(|k| k.is_modifier())
            .collect();
        mods.sort();
        mods
    }

    fn is_key_pressed(&self, code: KeyCode) -> bool {
        self.pressed_keys.lock().contains(&code)
    }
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

    fn pressed_modifiers(&self) -> Vec<KeyCode> {
        let mut mods: Vec<KeyCode> = self
            .pressed_keys
            .lock()
            .iter()
            .copied()
            .filter(|k| k.is_modifier())
            .collect();
        mods.sort();
        mods
    }

    fn is_key_pressed(&self, code: KeyCode) -> bool {
        self.pressed_keys.lock().contains(&code)
    }
}
