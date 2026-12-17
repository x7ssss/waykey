use anyhow::{Context, Result};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use waykey_core::{IpcRequest, IpcResponse};

/// Connect to the running `waykeyd` IPC socket and stream live keycode + UTF-8 inspection events.
pub async fn run_key_inspector(socket_path: &Path) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "failed to connect to waykeyd IPC socket at {} (is waykeyd running?)",
            socket_path.display()
        )
    })?;

    let mut req = serde_json::to_string(&IpcRequest::InspectKeys)?;
    req.push('\n');
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    println!(
        "Streaming live key events from {} (press Ctrl+C to stop)...",
        socket_path.display()
    );

    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nStopped key inspector.");
                break;
            }
            res = reader.read_line(&mut line) => {
                let n = res?;
                if n == 0 {
                    println!("Daemon closed IPC stream.");
                    break;
                }
                match serde_json::from_str::<IpcResponse>(line.trim()) {
                    Ok(IpcResponse::KeyInspect { event }) => {
                        match event.utf8 {
                            Some(ch) => println!(
                                "{:<12} {:<8} (evdev={:<3}) -> {:?}",
                                event.key, event.state, event.evdev_code, ch
                            ),
                            None => println!(
                                "{:<12} {:<8} (evdev={:<3})",
                                event.key, event.state, event.evdev_code
                            ),
                        }
                    }
                    Ok(IpcResponse::Error { message }) => {
                        anyhow::bail!("daemon error: {message}");
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("warning: unparseable IPC event: {err}");
                    }
                }
            }
        }
    }

    Ok(())
}
