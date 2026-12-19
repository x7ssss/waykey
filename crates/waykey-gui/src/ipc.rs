use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use waykey_core::{DaemonStatus, IpcRequest, IpcResponse};

const IPC_TIMEOUT: Duration = Duration::from_millis(350);

/// Result of a synchronous IPC request to `waykeyd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcError {
    Offline(String),
    Protocol(String),
    Daemon(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline(msg) | Self::Protocol(msg) | Self::Daemon(msg) => f.write_str(msg),
        }
    }
}

/// Send a single JSON-line [`IpcRequest`] over the Unix domain socket and read one [`IpcResponse`].
pub fn send_ipc(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse, IpcError> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|err| IpcError::Offline(format!("daemon offline ({err})")))?;
    let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

    let mut payload = serde_json::to_string(request)
        .map_err(|err| IpcError::Protocol(format!("failed to encode request: {err}")))?;
    payload.push('\n');

    stream
        .write_all(payload.as_bytes())
        .map_err(|err| IpcError::Offline(format!("failed to write to daemon: {err}")))?;
    stream
        .flush()
        .map_err(|err| IpcError::Offline(format!("failed to flush to daemon: {err}")))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let bytes = reader
        .read_line(&mut line)
        .map_err(|err| IpcError::Offline(format!("failed to read daemon response: {err}")))?;
    if bytes == 0 {
        return Err(IpcError::Offline(
            "daemon closed connection without replying".to_string(),
        ));
    }

    serde_json::from_str(line.trim())
        .map_err(|err| IpcError::Protocol(format!("invalid JSON from daemon: {err}")))
}

/// Query live [`DaemonStatus`] from `waykeyd`.
pub fn fetch_status(socket_path: &Path) -> Result<DaemonStatus, IpcError> {
    match send_ipc(socket_path, &IpcRequest::Status)? {
        IpcResponse::Status { data } => Ok(data),
        IpcResponse::Error { message } => Err(IpcError::Daemon(message)),
        other => Err(IpcError::Protocol(format!(
            "unexpected response: {other:?}"
        ))),
    }
}

/// Trigger a live config/script reload in `waykeyd`.
pub fn reload_daemon(socket_path: &Path) -> Result<String, IpcError> {
    send_simple(socket_path, &IpcRequest::Reload)
}

/// Pause or resume `waykeyd`.
pub fn set_paused(socket_path: &Path, pause: bool) -> Result<String, IpcError> {
    let req = if pause {
        IpcRequest::Pause
    } else {
        IpcRequest::Resume
    };
    send_simple(socket_path, &req)
}

fn send_simple(socket_path: &Path, request: &IpcRequest) -> Result<String, IpcError> {
    match send_ipc(socket_path, request)? {
        IpcResponse::Ok { message } => Ok(message),
        IpcResponse::Error { message } => Err(IpcError::Daemon(message)),
        other => Err(IpcError::Protocol(format!(
            "unexpected response: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};
    use waykey_core::ActiveWindow;

    #[test]
    fn ipc_client_talks_to_mock_unix_socket() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let sock_path = std::env::temp_dir().join(format!(
            "waykey-gui-ipc-test-{}-{nanos}.sock",
            std::process::id()
        ));

        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: IpcRequest = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(req, IpcRequest::Status);

            let resp = IpcResponse::Status {
                data: DaemonStatus {
                    running: true,
                    paused: false,
                    config_path: Some("/tmp/config.toml".to_string()),
                    window_backend: "hyprland".to_string(),
                    active_window: ActiveWindow {
                        app_id: "kitty".to_string(),
                        title: "shell".to_string(),
                        is_terminal: true,
                    },
                    remaps_count: 1,
                    hotstrings_count: 3,
                    hotkeys_count: 2,
                },
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            conn.write_all(out.as_bytes()).unwrap();
        });

        let status = fetch_status(&sock_path).unwrap();
        assert!(status.running);
        assert!(!status.paused);
        assert_eq!(status.window_backend, "hyprland");
        assert_eq!(status.active_window.app_id, "kitty");
        assert!(status.active_window.is_terminal);

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn offline_socket_returns_offline_error() {
        let missing = Path::new("/tmp/waykey-gui-definitely-nonexistent.sock");
        let err = fetch_status(missing).unwrap_err();
        assert!(matches!(err, IpcError::Offline(_)));
    }
}
