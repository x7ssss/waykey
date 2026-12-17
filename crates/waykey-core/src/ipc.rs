use crate::window::ActiveWindow;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Returns the default Unix domain socket path (`$XDG_RUNTIME_DIR/waykey.sock`, or `/tmp/waykey.sock`).
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.trim().is_empty() {
            return PathBuf::from(runtime_dir).join("waykey.sock");
        }
    }
    PathBuf::from("/tmp/waykey.sock")
}

/// JSON request sent from `waykeyctl` to `waykeyd` over the Unix domain socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    Reload,
    Pause,
    Resume,
    InspectKeys,
}

/// Snapshot of live daemon state returned by [`IpcRequest::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub paused: bool,
    pub config_path: Option<String>,
    pub window_backend: String,
    pub active_window: ActiveWindow,
    pub remaps_count: usize,
    pub hotstrings_count: usize,
    pub hotkeys_count: usize,
}

/// Live key inspection event streamed to `waykeyctl inspect-keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInspectEvent {
    pub key: String,
    pub state: String,
    pub evdev_code: u16,
    pub utf8: Option<String>,
}

/// JSON response sent from `waykeyd` back to `waykeyctl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Status { data: DaemonStatus },
    Ok { message: String },
    Error { message: String },
    KeyInspect { event: KeyInspectEvent },
}
