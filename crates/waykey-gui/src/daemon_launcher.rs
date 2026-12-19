use crate::ipc::fetch_status;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use waykey_core::DaemonStatus;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
pub const START_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// How `waykeyd` was started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMethod {
    SystemdService,
    DirectBinary(PathBuf),
}

/// Check silently whether `waykeyd.service` is installed for the user's systemd instance.
pub fn is_systemd_service_installed() -> bool {
    Command::new("systemctl")
        .args(["--user", "cat", "waykeyd.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Locate the `waykeyd` binary next to the current `waykey-gui` executable, falling back to `PATH`.
pub fn resolve_waykeyd_binary() -> PathBuf {
    let current_exe = std::env::current_exe().ok();
    resolve_waykeyd_binary_from(current_exe.as_deref())
}

/// Pure helper for [`resolve_waykeyd_binary`] to keep resolution unit-testable.
pub fn resolve_waykeyd_binary_from(current_exe: Option<&Path>) -> PathBuf {
    if let Some(exe) = current_exe {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("waykeyd");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("waykeyd")
}

/// Start `waykeyd` in the background, preferring `systemd --user` if `waykeyd.service` is
/// installed, and otherwise spawning the sibling (or `PATH`) `waykeyd` binary detached via
/// `setsid` and `Stdio::null()`.
pub fn start_daemon(config_path: &Path, socket_path: &Path) -> Result<LaunchMethod, String> {
    if is_systemd_service_installed() {
        let output = Command::new("systemctl")
            .args(["--user", "start", "waykeyd.service"])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("Failed to invoke systemctl: {err}"))?;

        if output.status.success() {
            return Ok(LaunchMethod::SystemdService);
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr
        };
        return Err(format!("Failed to start waykeyd.service: {detail}"));
    }

    let binary = resolve_waykeyd_binary();
    spawn_detached(&binary, config_path, socket_path)?;
    Ok(LaunchMethod::DirectBinary(binary))
}

fn spawn_detached(binary: &Path, config_path: &Path, socket_path: &Path) -> Result<(), String> {
    let mut cmd = Command::new(binary);
    if config_path.exists() {
        cmd.arg("--config").arg(config_path);
    }
    cmd.arg("--socket").arg(socket_path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: `setsid()` is async-signal-safe per POSIX and places `waykeyd` into its own
    // session so closing `waykey-gui` does not terminate the background daemon.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|err| format!("Failed to launch {}: {err}", binary.display()))?;
    Ok(())
}

/// Poll the IPC socket until `waykeyd` responds or `timeout` elapses.
pub fn wait_for_daemon(
    socket_path: &Path,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<DaemonStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(status) = fetch_status(socket_path) {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(
                "Started waykeyd, but daemon IPC socket did not come online in time".to_string(),
            );
        }
        let remaining = deadline.saturating_duration_since(now);
        std::thread::sleep(poll_interval.min(remaining));
    }
}

/// Start `waykeyd` if offline and wait up to `timeout` for its IPC socket to come online.
pub fn start_daemon_and_wait(
    config_path: &Path,
    socket_path: &Path,
    timeout: Duration,
) -> Result<DaemonStatus, String> {
    if let Ok(status) = fetch_status(socket_path) {
        return Ok(status);
    }
    let _method = start_daemon(config_path, socket_path)?;
    wait_for_daemon(socket_path, timeout, POLL_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::time::{SystemTime, UNIX_EPOCH};
    use waykey_core::{ActiveWindow, IpcRequest, IpcResponse};

    fn unique_temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "waykey-gui-launcher-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn resolve_waykeyd_binary_prefers_sibling_over_path() {
        let dir = unique_temp_path("sibling");
        std::fs::create_dir_all(&dir).unwrap();
        let fake_daemon = dir.join("waykeyd");
        std::fs::write(&fake_daemon, b"#!/bin/sh\n").unwrap();
        let fake_gui = dir.join("waykey-gui");

        let resolved = resolve_waykeyd_binary_from(Some(&fake_gui));
        assert_eq!(resolved, fake_daemon);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_waykeyd_binary_falls_back_to_path_when_sibling_missing() {
        let dir = unique_temp_path("fallback");
        std::fs::create_dir_all(&dir).unwrap();
        let fake_gui = dir.join("waykey-gui");

        let resolved = resolve_waykeyd_binary_from(Some(&fake_gui));
        assert_eq!(resolved, PathBuf::from("waykeyd"));
        assert_eq!(resolve_waykeyd_binary_from(None), PathBuf::from("waykeyd"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_for_daemon_connects_when_socket_appears() {
        let sock_path = unique_temp_path("wait").with_extension("sock");
        let server_sock = sock_path.clone();

        let server = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let listener = UnixListener::bind(&server_sock).unwrap();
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
                    config_path: None,
                    window_backend: "kde".to_string(),
                    active_window: ActiveWindow::default(),
                    remaps_count: 0,
                    hotstrings_count: 0,
                    hotkeys_count: 0,
                },
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            conn.write_all(out.as_bytes()).unwrap();
        });

        let status = wait_for_daemon(
            &sock_path,
            Duration::from_secs(2),
            Duration::from_millis(25),
        )
        .expect("should connect once mock daemon binds socket");
        assert!(status.running);
        assert_eq!(status.window_backend, "kde");

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn wait_for_daemon_times_out_when_socket_never_appears() {
        let sock_path = unique_temp_path("timeout").with_extension("sock");
        let err = wait_for_daemon(
            &sock_path,
            Duration::from_millis(80),
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert!(err.contains("did not come online"));
    }
}
