pub mod hyprland;
pub mod kde;

use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use waykey_core::io::BoxFuture;
use waykey_core::{ActiveWindow, ActiveWindowProvider, SharedActiveWindow, WindowError};

use crate::window_backends::hyprland::HyprlandWindowProvider;
use crate::window_backends::kde::KdeWindowProvider;

/// Global fallback provider when running under an unsupported compositor or TTY.
#[derive(Debug, Default, Clone)]
pub struct FallbackWindowProvider;

impl ActiveWindowProvider for FallbackWindowProvider {
    fn backend_name(&self) -> &'static str {
        "fallback"
    }

    fn run(
        &self,
        _state: SharedActiveWindow,
        _terminal_app_ids: Vec<String>,
        _on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), WindowError>> {
        Box::pin(async move {
            cancel.cancelled().await;
            Ok(())
        })
    }
}

/// Auto-detect the best [`ActiveWindowProvider`] from the current desktop environment.
pub fn detect_window_provider() -> Arc<dyn ActiveWindowProvider> {
    if let Some(hypr) = HyprlandWindowProvider::from_env() {
        return Arc::new(hypr);
    }
    if KdeWindowProvider::is_kde_session() {
        return Arc::new(KdeWindowProvider::new());
    }
    Arc::new(FallbackWindowProvider)
}
