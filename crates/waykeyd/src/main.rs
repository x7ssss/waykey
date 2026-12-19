use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use waykey_core::{
    default_config_path, default_socket_path, shared_active_window, ActiveWindow, CompiledConfig,
};

use waykeyd::clipboard::WaylandClipboard;
use waykeyd::daemon::{run_daemon_loop, DaemonExit, DaemonRuntimeHandles};
use waykeyd::input::{EvdevInputSource, UinputWriter, UINPUT_SETTLE_DELAY};
use waykeyd::ipc_server::run_ipc_server;
use waykeyd::lock::{default_lock_path, InstanceLock};
use waykeyd::tray::spawn_tray;
use waykeyd::window_backends::detect_window_provider;
use waykeyd::window_backends::kde::{watch_kde_keyboard_layout, KdeWindowProvider};

#[derive(Debug, Parser)]
#[command(
    name = "waykeyd",
    version,
    about = "WayKey — Wayland-first Linux input remapper and macro daemon"
)]
struct Cli {
    /// Path to TOML configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Path to Unix domain socket for `waykeyctl` IPC (default: `$XDG_RUNTIME_DIR/waykey.sock`).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Validate configuration and exit without grabbing hardware input devices.
    #[arg(long)]
    dry_run: bool,

    /// Disable the system tray icon (for headless setups).
    #[arg(long)]
    no_tray: bool,

    /// Enable verbose debug logging.
    #[arg(short, long)]
    verbose: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_level = if cli.verbose { "debug" } else { "info" };
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    let (config, active_config_path) = match cli.config {
        Some(path) => {
            info!(path = %path.display(), "loading configuration");
            let cfg = CompiledConfig::from_file(&path)
                .with_context(|| format!("failed to load config from {}", path.display()))?;
            (cfg, Some(path))
        }
        None => match default_config_path() {
            Some(path) if path.is_file() => {
                info!(path = %path.display(), "auto-loading default user configuration");
                let cfg = CompiledConfig::from_file(&path)
                    .with_context(|| format!("failed to load config from {}", path.display()))?;
                (cfg, Some(path))
            }
            Some(path) => {
                info!(
                    path = %path.display(),
                    "no --config provided and default config not found; using default empty configuration"
                );
                (CompiledConfig::default(), Some(path))
            }
            None => {
                info!("no --config provided; using default empty configuration");
                (CompiledConfig::default(), None)
            }
        },
    };

    info!(
        remaps = config.remaps.len(),
        hotstrings = config.hotstrings.len(),
        hotkeys = config.hotkeys.len(),
        "configuration validated"
    );

    if cli.dry_run {
        info!("--dry-run enabled; exiting without grabbing devices");
        return Ok(());
    }

    // Acquire exclusive single-instance lock before touching uinput, IPC, or evdev devices.
    let lock_path = default_lock_path();
    let Some(_instance_lock) = InstanceLock::try_acquire(&lock_path)? else {
        warn!(
            path = %lock_path.display(),
            "another waykeyd instance is already running; exiting cleanly"
        );
        return Ok(());
    };
    info!(path = %lock_path.display(), "acquired single-instance lock");

    // Two-phase shutdown tokens:
    // 1. `daemon_cancel` stops the event loop, aborts macros/Lua, and flushes all held virtual keys.
    // 2. `ungrab_cancel` is triggered ONLY AFTER virtual keys are flushed, releasing all EVIOCGRAB locks.
    let daemon_cancel = CancellationToken::new();
    let ungrab_cancel = CancellationToken::new();

    // Panic hook: cancel both tokens so background device tasks release grabs immediately.
    let panic_daemon_cancel = daemon_cancel.clone();
    let panic_ungrab_cancel = ungrab_cancel.clone();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        panic_daemon_cancel.cancel();
        panic_ungrab_cancel.cancel();
        default_hook(panic_info);
    }));

    // Handle SIGINT and SIGTERM cleanly: cancel daemon loop first so virtual keys are flushed
    // BEFORE releasing EVIOCGRAB locks and destroying the virtual uinput device.
    let signal_cancel = daemon_cancel.clone();
    tokio::spawn(async move {
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(err) => {
                error!(error = %err, "failed to register SIGINT handler");
                return;
            }
        };
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(err) => {
                error!(error = %err, "failed to register SIGTERM handler");
                return;
            }
        };

        tokio::select! {
            _ = sigint.recv() => {
                info!("received SIGINT — flushing virtual keys and releasing grabs");
                signal_cancel.cancel();
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM — flushing virtual keys and releasing grabs");
                signal_cancel.cancel();
            }
        }
    });

    let sink: Arc<dyn waykey_core::InputSink> =
        Arc::new(UinputWriter::new().context("failed to initialize uinput virtual device")?);

    // Wait briefly so libinput / KWin / Hyprland finishes enumerating the new virtual uinput device
    // before we grab any physical keyboard or emit the first forwarded event.
    tokio::time::sleep(UINPUT_SETTLE_DELAY).await;

    let clipboard: Arc<dyn waykey_core::ClipboardBackend> = Arc::new(WaylandClipboard::new());
    let active_window = shared_active_window(ActiveWindow::default());

    // Start compositor active-window watcher in the background.
    let window_provider = detect_window_provider();
    let window_backend_name = window_provider.backend_name().to_string();
    info!(backend = %window_backend_name, "active-window provider selected");
    let (win_change_tx, win_change_rx) = mpsc::unbounded_channel();
    let window_task = {
        let wp_state = Arc::clone(&active_window);
        let wp_terms = config.terminal_app_ids.clone();
        let wp_cancel = daemon_cancel.clone();
        tokio::spawn(async move {
            if let Err(err) = window_provider
                .run(wp_state, wp_terms, Some(win_change_tx), wp_cancel)
                .await
            {
                warn!(error = %err, "active-window provider exited with error");
            }
        })
    };

    // Start Unix domain socket IPC server for `waykeyctl`.
    let socket_path = cli.socket.unwrap_or_else(default_socket_path);
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let (inspect_tx, _) = broadcast::channel(64);
    let (paused_tx, paused_rx) = watch::channel(false);
    let tray_control_tx = control_tx.clone();
    {
        let ipc_cancel = daemon_cancel.clone();
        let ipc_inspect = inspect_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = run_ipc_server(socket_path, control_tx, ipc_inspect, ipc_cancel).await
            {
                warn!(error = %err, "IPC server stopped with error");
            }
        });
    }

    // Start native StatusNotifierItem system tray icon unless `--no-tray` is passed.
    let tray_task = if cli.no_tray {
        info!("--no-tray enabled; skipping system tray registration");
        None
    } else {
        Some(spawn_tray(
            active_config_path.clone(),
            tray_control_tx,
            paused_rx,
            daemon_cancel.clone(),
        ))
    };

    let grab_pointer_devices = config.needs_pointer_grab();
    let mut source = EvdevInputSource::start(
        config.include_devices.clone(),
        config.exclude_devices.clone(),
        grab_pointer_devices,
        Some(config.kill_switch.clone()),
        daemon_cancel.clone(),
        ungrab_cancel.clone(),
    )
    .context("failed to start evdev input reader")?;

    // Start dynamic KDE keyboard layout tracker over D-Bus when running on KDE Plasma.
    let layout_change_rx = if KdeWindowProvider::is_kde_session() {
        let (layout_tx, layout_rx) = mpsc::unbounded_channel();
        let layout_cancel = daemon_cancel.clone();
        tokio::spawn(async move {
            watch_kde_keyboard_layout(layout_tx, layout_cancel).await;
        });
        Some(layout_rx)
    } else {
        None
    };

    let handles = DaemonRuntimeHandles {
        config_path: active_config_path,
        window_backend_name,
        window_change_rx: Some(win_change_rx),
        layout_change_rx,
        control_rx: Some(control_rx),
        inspect_tx: Some(inspect_tx),
        paused_tx: Some(paused_tx),
    };

    info!("waykeyd running (emergency kill-switch: LCtrl + Space + Esc)");
    let exit_reason = run_daemon_loop(
        &mut source,
        Arc::clone(&sink),
        clipboard,
        active_window,
        config,
        handles,
        daemon_cancel.clone(),
    )
    .await;

    // Strict shutdown sequence:
    // 1. `run_daemon_loop` has already aborted background tasks and called `sink.release_all_keys()`.
    //    Ensure `daemon_cancel` is triggered so background providers (e.g. KWin script unload) stop.
    daemon_cancel.cancel();
    // 2. Immediately release all EVIOCGRAB locks on physical devices.
    ungrab_cancel.cancel();
    source.shutdown().await;
    // 3. Destroy the virtual uinput device.
    drop(sink);
    // 4. Give background desktop integrations (KWin script unload, SNI tray) a brief window to shut down cleanly.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), window_task).await;
    if let Some(task) = tray_task {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), task).await;
    }

    match exit_reason {
        DaemonExit::KillSwitch => warn!("waykeyd exited via emergency kill-switch"),
        DaemonExit::Cancelled => info!("waykeyd shut down cleanly"),
        DaemonExit::InputClosed => info!("input source closed; waykeyd exiting"),
    }

    Ok(())
}
