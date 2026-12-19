use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use waykey_core::io::BoxFuture;
use waykey_core::{ActiveWindow, ActiveWindowProvider, SharedActiveWindow, WindowError};

/// Hyprland IPC active-window backend subscribing to `.socket2.sock`.
#[derive(Debug, Clone)]
pub struct HyprlandWindowProvider {
    socket_path: PathBuf,
}

impl HyprlandWindowProvider {
    /// Detect Hyprland's IPC event socket (`socket2.sock`) from environment variables.
    pub fn from_env() -> Option<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
        if sig.trim().is_empty() {
            return None;
        }
        let path = resolve_hyprland_socket_path(&sig);
        Some(Self { socket_path: path })
    }

    pub fn with_socket_path(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }
}

/// Resolve Hyprland's `socket2.sock` path (`$XDG_RUNTIME_DIR/hypr/<sig>/.socket2.sock` or `/tmp/hypr/...`).
pub fn resolve_hyprland_socket_path(signature: &str) -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let xdg_path = PathBuf::from(runtime_dir)
            .join("hypr")
            .join(signature)
            .join(".socket2.sock");
        if xdg_path.exists() {
            return xdg_path;
        }
        // Prefer XDG_RUNTIME_DIR on Hyprland >= 0.40 even if socket isn't created yet.
        let tmp_path = PathBuf::from("/tmp/hypr")
            .join(signature)
            .join(".socket2.sock");
        if tmp_path.exists() {
            return tmp_path;
        }
        return xdg_path;
    }

    PathBuf::from("/tmp/hypr")
        .join(signature)
        .join(".socket2.sock")
}

/// Parse a Hyprland `socket2.sock` line such as `activewindow>>kitty,bash — kitty`.
///
/// Returns `Some((app_id, title))` for `activewindow>>...` lines, or `None` for other events.
pub fn parse_hyprland_event_line(line: &str) -> Option<(String, String)> {
    let payload = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("activewindow>>")?;
    let (class, title) = match payload.split_once(',') {
        Some((c, t)) => (c.trim().to_string(), t.trim().to_string()),
        None => (payload.trim().to_string(), String::new()),
    };
    Some((class, title))
}

impl ActiveWindowProvider for HyprlandWindowProvider {
    fn backend_name(&self) -> &'static str {
        "hyprland"
    }

    fn run(
        &self,
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), WindowError>> {
        let socket_path = self.socket_path.clone();
        Box::pin(async move {
            let stream = match UnixStream::connect(&socket_path).await {
                Ok(s) => s,
                Err(err) => {
                    warn!(
                        path = %socket_path.display(),
                        error = %err,
                        "failed to connect to Hyprland IPC socket2; continuing without active window updates"
                    );
                    cancel.cancelled().await;
                    return Ok(());
                }
            };

            info!(path = %socket_path.display(), "connected to Hyprland IPC socket2");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();

            loop {
                line.clear();
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = reader.read_line(&mut line) => {
                        match res {
                            Ok(0) => {
                                debug!("Hyprland IPC socket2 closed");
                                break;
                            }
                            Ok(_) => {
                                if let Some((app_id, title)) = parse_hyprland_event_line(&line) {
                                    let win = ActiveWindow::new(app_id, title, &terminal_app_ids);
                                    debug!(app_id = %win.app_id, is_terminal = win.is_terminal, "Hyprland active window updated");
                                    *state.write() = win.clone();
                                    if let Some(tx) = &on_change {
                                        let _ = tx.send(win);
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "error reading Hyprland IPC stream");
                                break;
                            }
                        }
                    }
                }
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;
    use waykey_core::shared_active_window;

    #[test]
    fn parse_hyprland_activewindow_lines() {
        assert_eq!(
            parse_hyprland_event_line("activewindow>>kitty,bash — kitty\n"),
            Some(("kitty".to_string(), "bash — kitty".to_string()))
        );
        assert_eq!(
            parse_hyprland_event_line("activewindow>>firefox,Hello, World\n"),
            Some(("firefox".to_string(), "Hello, World".to_string()))
        );
        assert_eq!(parse_hyprland_event_line("workspace>>2\n"), None);
    }

    #[tokio::test]
    async fn hyprland_provider_streams_updates_over_unix_socket() {
        let sock_path = std::env::temp_dir().join(format!(
            "waykey-hypr-test-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let provider = HyprlandWindowProvider::with_socket_path(sock_path.clone());
        let state = shared_active_window(ActiveWindow::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        let p_state = state.clone();
        let p_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            provider
                .run(p_state, vec!["kitty".to_string()], Some(tx), p_cancel)
                .await
                .unwrap();
        });

        let (mut server_stream, _) = listener.accept().await.unwrap();
        server_stream
            .write_all(b"workspace>>1\nactivewindow>>kitty,zsh\n")
            .await
            .unwrap();
        server_stream.flush().await.unwrap();

        let win = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(win.app_id, "kitty");
        assert_eq!(win.title, "zsh");
        assert!(win.is_terminal);
        assert_eq!(state.read().app_id, "kitty");

        cancel.cancel();
        let _ = handle.await;
        let _ = std::fs::remove_file(&sock_path);
    }
}
