use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use waykey_core::{IpcRequest, IpcResponse, KeyInspectEvent};

/// Control command dispatched from the IPC server into the main daemon loop.
pub struct ControlMessage {
    pub request: IpcRequest,
    pub reply: oneshot::Sender<IpcResponse>,
}

/// Start listening on `socket_path` and serving JSON-line IPC requests until `cancel` triggers.
pub async fn run_ipc_server(
    socket_path: PathBuf,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    inspect_tx: broadcast::Sender<KeyInspectEvent>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    prepare_socket_path(&socket_path)?;

    let listener = UnixListener::bind(&socket_path)?;
    info!(path = %socket_path.display(), "IPC server listening");

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        let ctrl = control_tx.clone();
                        let insp = inspect_tx.clone();
                        let conn_cancel = cancel.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_client(stream, ctrl, insp, conn_cancel).await {
                                debug!(error = %err, "IPC client disconnected");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "IPC accept error");
                    }
                }
            }
        }
    }

    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

fn prepare_socket_path(socket_path: &Path) -> std::io::Result<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    inspect_tx: broadcast::Sender<KeyInspectEvent>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }

    let request: IpcRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            let resp = IpcResponse::Error {
                message: format!("invalid IPC JSON request: {err}"),
            };
            write_json_line(&mut write_half, &resp).await?;
            return Ok(());
        }
    };

    if matches!(request, IpcRequest::InspectKeys) {
        let mut rx = inspect_tx.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv_res = rx.recv() => {
                    match recv_res {
                        Ok(event) => {
                            let resp = IpcResponse::KeyInspect { event };
                            if write_json_line(&mut write_half, &resp).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        return Ok(());
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    if control_tx
        .send(ControlMessage {
            request,
            reply: reply_tx,
        })
        .is_err()
    {
        let resp = IpcResponse::Error {
            message: "daemon loop is shutting down".to_string(),
        };
        write_json_line(&mut write_half, &resp).await?;
        return Ok(());
    }

    let response = match reply_rx.await {
        Ok(resp) => resp,
        Err(_) => IpcResponse::Error {
            message: "daemon dropped IPC reply channel".to_string(),
        },
    };

    write_json_line(&mut write_half, &response).await?;
    Ok(())
}

async fn write_json_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &IpcResponse,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_string(resp).unwrap_or_else(|e| {
        format!("{{\"status\":\"error\",\"message\":\"serialization error: {e}\"}}")
    });
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await
}
