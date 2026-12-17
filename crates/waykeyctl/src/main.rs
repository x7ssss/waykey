mod inspector;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use waykey_core::{
    default_socket_path, import_ahk_file, load_config_or_default, save_config_atomic,
    CompiledConfig, IpcRequest, IpcResponse, LuaRuntime,
};

#[derive(Debug, Parser)]
#[command(
    name = "waykeyctl",
    version,
    about = "CLI companion for controlling and diagnosing the WayKey daemon"
)]
struct Cli {
    /// Override the Unix domain socket path (default: `$XDG_RUNTIME_DIR/waykey.sock`).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print live daemon status, active window, and rule counts.
    Status,
    /// Hot-reload configuration and Lua scripts without dropping evdev grabs.
    Reload,
    /// Temporarily pass all input through untouched.
    Pause,
    /// Resume remapping, hotkeys, and hotstrings.
    Resume,
    /// Parse and validate a TOML config file and all referenced Lua scripts offline.
    Validate {
        /// Path to config.toml (defaults to `$XDG_CONFIG_HOME/waykey/config.toml`).
        path: Option<PathBuf>,
    },
    /// Stream live key names and xkbcommon characters from the running daemon.
    InspectKeys,
    /// Import hotstrings, remaps, and simple hotkeys from an AutoHotkey (.ahk) script.
    ImportAhk {
        /// Path to the .ahk script to import.
        path: PathBuf,
        /// Path to config.toml (defaults to `$XDG_CONFIG_HOME/waykey/config.toml`).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Preview imported rules without writing config.toml or reloading waykeyd.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run environment and permission diagnostics.
    Doctor,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let socket_path = cli.socket.unwrap_or_else(default_socket_path);

    match cli.command {
        Commands::Status => {
            let resp = send_ipc_request(&socket_path, &IpcRequest::Status).await?;
            match resp {
                IpcResponse::Status { data } => {
                    println!(
                        "State:          {}",
                        if data.paused { "Paused" } else { "Running" }
                    );
                    println!(
                        "Config:         {}",
                        data.config_path.as_deref().unwrap_or("<default>")
                    );
                    println!("Window Backend: {}", data.window_backend);
                    println!(
                        "Active Window:  app_id={:?} title={:?} is_terminal={}",
                        data.active_window.app_id,
                        data.active_window.title,
                        data.active_window.is_terminal
                    );
                    println!(
                        "Loaded Rules:   remaps={} hotstrings={} hotkeys={}",
                        data.remaps_count, data.hotstrings_count, data.hotkeys_count
                    );
                }
                IpcResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected IPC response: {other:?}"),
            }
        }
        Commands::Reload => {
            handle_simple_ipc(&socket_path, &IpcRequest::Reload).await?;
        }
        Commands::Pause => {
            handle_simple_ipc(&socket_path, &IpcRequest::Pause).await?;
        }
        Commands::Resume => {
            handle_simple_ipc(&socket_path, &IpcRequest::Resume).await?;
        }
        Commands::Validate { path } => {
            let config_path = path.unwrap_or_else(default_config_path);
            validate_config_and_scripts(&config_path)?;
        }
        Commands::InspectKeys => {
            inspector::run_key_inspector(&socket_path).await?;
        }
        Commands::ImportAhk {
            path,
            config,
            dry_run,
        } => {
            let config_path = config.unwrap_or_else(default_config_path);
            run_import_ahk(&path, &config_path, &socket_path, dry_run).await?;
        }
        Commands::Doctor => {
            run_doctor(&socket_path);
        }
    }

    Ok(())
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("waykey/config.toml");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config/waykey/config.toml");
    }
    PathBuf::from("config.toml")
}

async fn send_ipc_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    let mut stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "failed to connect to waykeyd IPC socket at {} (is waykeyd running?)",
            socket_path.display()
        )
    })?;

    let mut payload = serde_json::to_string(request)?;
    payload.push('\n');
    stream.write_all(payload.as_bytes()).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        bail!("daemon closed IPC connection without replying");
    }

    let resp: IpcResponse =
        serde_json::from_str(line.trim()).context("invalid JSON response from waykeyd")?;
    Ok(resp)
}

async fn handle_simple_ipc(socket_path: &Path, request: &IpcRequest) -> Result<()> {
    match send_ipc_request(socket_path, request).await? {
        IpcResponse::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected IPC response: {other:?}"),
    }
}

fn validate_config_and_scripts(path: &Path) -> Result<()> {
    let cfg = CompiledConfig::from_file(path)
        .with_context(|| format!("configuration validation failed for {}", path.display()))?;

    let mut lua_checked = 0usize;
    for hotkey in &cfg.hotkeys {
        if let Some(lua) = &hotkey.lua {
            LuaRuntime::validate_file(&lua.path, &lua.func).with_context(|| {
                format!(
                    "Lua script validation failed for {} (func '{}')",
                    lua.path.display(),
                    lua.func
                )
            })?;
            lua_checked += 1;
        }
    }

    println!(
        "OK: {} (remaps={}, hotstrings={}, hotkeys={}, lua_scripts={})",
        path.display(),
        cfg.remaps.len(),
        cfg.hotstrings.len(),
        cfg.hotkeys.len(),
        lua_checked
    );
    Ok(())
}

async fn run_import_ahk(
    ahk_path: &Path,
    config_path: &Path,
    socket_path: &Path,
    dry_run: bool,
) -> Result<()> {
    let mut cfg = load_config_or_default(config_path)
        .with_context(|| format!("failed to load config {}", config_path.display()))?;

    let report = import_ahk_file(ahk_path, &mut cfg)
        .with_context(|| format!("failed to read AHK file {}", ahk_path.display()))?;

    // Always validate merged configuration (even in --dry-run mode).
    CompiledConfig::compile_with_base_dir(cfg.clone(), config_path.parent())
        .context("merged configuration failed validation")?;

    if dry_run {
        println!("[dry-run] {}", report.summary_line());
        println!("Target config (unchanged): {}", config_path.display());
    } else {
        save_config_atomic(config_path, &cfg)
            .with_context(|| format!("failed to save {}", config_path.display()))?;
        println!("{}", report.summary_line());
        println!("Saved config: {}", config_path.display());

        match send_ipc_request(socket_path, &IpcRequest::Reload).await {
            Ok(IpcResponse::Ok { message }) => println!("Daemon reload: {message}"),
            Ok(IpcResponse::Error { message }) => {
                bail!("saved config, but waykeyd reload failed: {message}");
            }
            Ok(other) => bail!("unexpected IPC response on reload: {other:?}"),
            Err(_) => {
                println!("Daemon reload: skipped (waykeyd is not running)");
            }
        }
    }

    if !report.unsupported.is_empty() {
        println!(
            "\nSkipped {} unsupported line(s):",
            report.unsupported.len()
        );
        for item in &report.unsupported {
            let snippet = truncate_snippet(&item.raw, 80);
            println!("  Line {}: {} -> {}", item.line_no, item.reason, snippet);
        }
    }

    Ok(())
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

fn run_doctor(socket_path: &Path) {
    println!("WayKey Environment Doctor");
    println!("-------------------------");

    // 1. Check `input` group membership
    let in_input_group = Command::new("id")
        .arg("-Gn")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|groups| groups.split_whitespace().any(|g| g == "input"));
    print_check(
        "User in 'input' group",
        in_input_group,
        "run: sudo usermod -aG input $USER (then re-login)",
    );

    // 2. Check /dev/uinput writability
    let uinput_ok = OpenOptions::new().write(true).open("/dev/uinput").is_ok();
    print_check(
        "/dev/uinput writable",
        uinput_ok,
        "install packaging/99-waykey.rules and reload udev",
    );

    // 3. Check WAYLAND_DISPLAY
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    print_check(
        "WAYLAND_DISPLAY set",
        wayland_display.as_deref().is_some_and(|v| !v.is_empty()),
        "start waykeyd inside your graphical Wayland user session",
    );

    // 4. Check wl-copy & wl-paste
    let wl_copy_ok = command_in_path("wl-copy");
    let wl_paste_ok = command_in_path("wl-paste");
    print_check(
        "wl-copy / wl-paste installed",
        wl_copy_ok && wl_paste_ok,
        "install 'wl-clipboard' package for Unicode/long hotstring injection",
    );

    // 5. Detected compositor backend
    let compositor = detect_compositor_label();
    println!("[INFO] Compositor backend: {compositor}");

    // 6. IPC socket presence
    let sock_exists = socket_path.exists();
    print_check(
        &format!("IPC socket present ({})", socket_path.display()),
        sock_exists,
        "start waykeyd via `systemctl --user start waykeyd`",
    );
}

fn print_check(label: &str, ok: bool, hint: &str) {
    if ok {
        println!("[OK]   {label}");
    } else {
        println!("[WARN] {label} -> {hint}");
    }
}

fn command_in_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

fn detect_compositor_label() -> &'static str {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .is_ok_and(|v| !v.trim().is_empty())
    {
        "hyprland (HYPRLAND_INSTANCE_SIGNATURE)"
    } else if std::env::var("KDE_FULL_SESSION")
        .is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|v| v.to_ascii_lowercase().contains("kde"))
    {
        "kde-plasma (KWin D-Bus)"
    } else {
        "fallback (global rules only)"
    }
}
