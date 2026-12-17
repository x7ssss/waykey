use crate::config::DEFAULT_TERMINAL_APP_IDS;
use crate::io::BoxFuture;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Errors returned by compositor active-window backends.
#[derive(Debug, Error)]
pub enum WindowError {
    #[error("window backend error: {0}")]
    Backend(String),
}

/// Snapshot of the currently focused desktop window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindow {
    pub app_id: String,
    pub title: String,
    pub is_terminal: bool,
}

impl ActiveWindow {
    /// Construct an [`ActiveWindow`] and automatically classify `is_terminal` using `terminal_app_ids`.
    pub fn new(
        app_id: impl Into<String>,
        title: impl Into<String>,
        terminal_app_ids: &[String],
    ) -> Self {
        let app_id = app_id.into();
        let is_terminal = is_terminal_app_id(&app_id, terminal_app_ids);
        Self {
            app_id,
            title: title.into(),
            is_terminal,
        }
    }

    /// Construct an [`ActiveWindow`] using [`DEFAULT_TERMINAL_APP_IDS`].
    pub fn with_defaults(app_id: impl Into<String>, title: impl Into<String>) -> Self {
        let defaults: Vec<String> = DEFAULT_TERMINAL_APP_IDS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        Self::new(app_id, title, &defaults)
    }
}

/// Returns `true` if `app_id` matches any configured terminal emulator identifier.
///
/// Matching is case-insensitive and supports both exact names (e.g. `"kitty"`, `"Alacritty"`)
/// and reverse-DNS Wayland app IDs (e.g. `"org.kde.konsole"`, `"org.wezfurlong.wezterm"`).
pub fn is_terminal_app_id(app_id: &str, terminal_app_ids: &[String]) -> bool {
    let normalized = app_id.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    terminal_app_ids.iter().any(|candidate| {
        let cand = candidate.trim().to_ascii_lowercase();
        if cand.is_empty() {
            return false;
        }
        normalized == cand
            || normalized.ends_with(&format!(".{cand}"))
            || normalized.contains(&cand)
    })
}

/// Returns `true` if an `ActiveWindow.app_id` matches a hotkey rule's `app_id` filter.
pub fn matches_app_id(active_app_id: &str, rule_app_id: &str) -> bool {
    let active = active_app_id.trim().to_ascii_lowercase();
    let rule = rule_app_id.trim().to_ascii_lowercase();
    if active.is_empty() || rule.is_empty() {
        return false;
    }
    active == rule || active.ends_with(&format!(".{rule}")) || active.contains(&rule)
}

/// Thread-safe shared cache of the currently focused [`ActiveWindow`].
pub type SharedActiveWindow = Arc<RwLock<ActiveWindow>>;

/// Create a new [`SharedActiveWindow`] initialized with `initial`.
pub fn shared_active_window(initial: ActiveWindow) -> SharedActiveWindow {
    Arc::new(RwLock::new(initial))
}

/// Pluggable compositor active-window tracker (Hyprland IPC, KDE Plasma 6 D-Bus, or Mock).
pub trait ActiveWindowProvider: Send + Sync {
    /// Human-readable backend name (e.g., `"hyprland"`, `"kde-plasma"`, `"mock"`, `"fallback"`).
    fn backend_name(&self) -> &'static str;

    /// Run the background focus watcher until `cancel` is triggered, updating `state` and
    /// optionally notifying `on_change` whenever the active window changes.
    fn run(
        &self,
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), WindowError>>;
}

/// In-memory [`ActiveWindowProvider`] for headless, deterministic tests.
pub struct MockWindowProvider {
    rx: parking_lot::Mutex<Option<mpsc::UnboundedReceiver<(String, String)>>>,
}

/// Handle to push active-window changes into a [`MockWindowProvider`].
#[derive(Clone)]
pub struct MockWindowHandle {
    tx: mpsc::UnboundedSender<(String, String)>,
}

impl MockWindowProvider {
    pub fn channel() -> (MockWindowHandle, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            MockWindowHandle { tx },
            Self {
                rx: parking_lot::Mutex::new(Some(rx)),
            },
        )
    }
}

impl MockWindowHandle {
    pub fn set_window(&self, app_id: impl Into<String>, title: impl Into<String>) {
        let _ = self.tx.send((app_id.into(), title.into()));
    }
}

impl ActiveWindowProvider for MockWindowProvider {
    fn backend_name(&self) -> &'static str {
        "mock"
    }

    fn run(
        &self,
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), WindowError>> {
        let maybe_rx = self.rx.lock().take();
        Box::pin(async move {
            let Some(mut rx) = maybe_rx else {
                return Ok(());
            };
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    maybe_update = rx.recv() => {
                        let Some((app_id, title)) = maybe_update else {
                            break;
                        };
                        let win = ActiveWindow::new(app_id, title, &terminal_app_ids);
                        *state.write() = win.clone();
                        if let Some(tx) = &on_change {
                            let _ = tx.send(win);
                        }
                    }
                }
            }
            Ok(())
        })
    }
}
