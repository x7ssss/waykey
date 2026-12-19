mod config_store;
mod daemon_launcher;
mod ipc;

use anyhow::Result;
use clap::Parser;
use config_store::{
    add_hotkey, add_hotstring, add_remap, default_config_path, delete_hotkey, delete_hotstring,
    delete_remap, format_hotkey_summary, inject_mode_from_index, inject_mode_to_index, load_config,
    save_config_atomic, HotkeyActionKind,
};
use daemon_launcher::{start_daemon_and_wait, START_WAIT_TIMEOUT};
use ipc::{fetch_status, reload_daemon, set_paused, IpcError};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Duration;
use waykey_core::{default_socket_path, import_ahk_file, Config, DaemonStatus};

slint::include_modules!();

#[derive(Debug, Parser)]
#[command(
    name = "waykey-gui",
    version,
    about = "Ultra-lightweight native configuration GUI for WayKey"
)]
struct Cli {
    /// Path to config.toml (defaults to active daemon config or $XDG_CONFIG_HOME/waykey/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override the Unix domain socket path (default: $XDG_RUNTIME_DIR/waykey.sock).
    #[arg(long)]
    socket: Option<PathBuf>,
}

struct AppState {
    config_path: PathBuf,
    socket_path: PathBuf,
    config: Config,
    daemon_paused: bool,
    import_rx: Option<std::sync::mpsc::Receiver<Result<Option<PathBuf>, String>>>,
    start_rx: Option<std::sync::mpsc::Receiver<Result<DaemonStatus, String>>>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let socket_path = cli.socket.unwrap_or_else(default_socket_path);

    let initial_status = fetch_status(&socket_path).ok();
    let config_path = cli.config.unwrap_or_else(|| {
        initial_status
            .as_ref()
            .and_then(|s| s.config_path.as_deref())
            .filter(|p| !p.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_config_path)
    });

    let (config, initial_msg, initial_err) = match load_config(&config_path) {
        Ok(cfg) => (cfg, "Loaded config".to_string(), false),
        Err(err) => (Config::default(), format!("Load error: {err:#}"), true),
    };

    let ui = AppWindow::new()?;
    if let Err(err) = slint::set_xdg_app_id("waykey") {
        eprintln!("warning: failed to set Wayland/X11 app_id: {err}");
    }
    let state = Rc::new(RefCell::new(AppState {
        config_path: config_path.clone(),
        socket_path: socket_path.clone(),
        config,
        daemon_paused: false,
        import_rx: None,
        start_rx: None,
    }));

    ui.set_config_path_text(SharedString::from(config_path.display().to_string()));
    set_footer(&ui, &initial_msg, initial_err);
    sync_config_to_ui(&ui, &state.borrow().config);
    poll_and_apply_status(&ui, &state);

    // 1-second live IPC status polling while the window is open.
    let status_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        status_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = ui_weak.upgrade() {
                poll_and_apply_status(&ui, &state);
            }
        });
    }

    // 80ms polling timer used only while the native file picker dialog is open.
    let import_timer = Rc::new(Timer::default());
    // 80ms polling timer used while starting waykeyd in the background.
    let start_timer = Rc::new(Timer::default());

    // Footer: Start Daemon button (shown when offline)
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        let start_timer = Rc::clone(&start_timer);
        ui.on_start_daemon(move || {
            if let Some(ui) = ui_weak.upgrade() {
                trigger_start_daemon(&ui, &state, &start_timer);
            }
        });
    }

    // Auto-start waykeyd on GUI launch if the IPC socket is offline.
    if initial_status.is_none() {
        trigger_start_daemon(&ui, &state, &start_timer);
    }

    // Header: Import .ahk
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        let import_timer = Rc::clone(&import_timer);
        ui.on_import_ahk(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if ui.get_import_picking() {
                return;
            }
            ui.set_import_picking(true);
            set_footer(&ui, "Select an .ahk file to import...", false);

            let (tx, rx) = std::sync::mpsc::channel::<Result<Option<PathBuf>, String>>();
            state.borrow_mut().import_rx = Some(rx);

            std::thread::spawn(move || {
                let res = pick_ahk_file();
                let _ = tx.send(res);
            });

            let ui_weak_poll = ui.as_weak();
            let state_poll = Rc::clone(&state);
            let timer_weak = Rc::downgrade(&import_timer);
            import_timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
                let recv_outcome = {
                    let st = state_poll.borrow();
                    st.import_rx.as_ref().map(|rx| rx.try_recv())
                };

                match recv_outcome {
                    Some(Ok(picker_res)) => {
                        state_poll.borrow_mut().import_rx = None;
                        if let Some(t) = timer_weak.upgrade() {
                            t.stop();
                        }
                        let Some(ui) = ui_weak_poll.upgrade() else {
                            return;
                        };
                        ui.set_import_picking(false);

                        match picker_res {
                            Ok(Some(ahk_path)) => {
                                handle_ahk_import(&ui, &state_poll, &ahk_path);
                            }
                            Ok(None) => {
                                set_footer(&ui, "Import cancelled", false);
                            }
                            Err(err) => {
                                set_footer(&ui, &err, true);
                            }
                        }
                    }
                    Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {}
                    Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) | None => {
                        state_poll.borrow_mut().import_rx = None;
                        if let Some(t) = timer_weak.upgrade() {
                            t.stop();
                        }
                        if let Some(ui) = ui_weak_poll.upgrade() {
                            ui.set_import_picking(false);
                        }
                    }
                }
            });
        });
    }

    // Header: Pause / Resume
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_toggle_pause(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let (sock, target_pause) = {
                let st = state.borrow();
                (st.socket_path.clone(), !st.daemon_paused)
            };
            match set_paused(&sock, target_pause) {
                Ok(msg) => set_footer(&ui, &msg, false),
                Err(err) => set_footer(&ui, &format!("IPC error: {err}"), true),
            }
            poll_and_apply_status(&ui, &state);
        });
    }

    // Header: Reload
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_reload_daemon(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let (cfg_path, sock) = {
                let st = state.borrow();
                (st.config_path.clone(), st.socket_path.clone())
            };
            if let Ok(reloaded_cfg) = load_config(&cfg_path) {
                state.borrow_mut().config = reloaded_cfg;
                sync_config_to_ui(&ui, &state.borrow().config);
            }
            match reload_daemon(&sock) {
                Ok(msg) => set_footer(&ui, &msg, false),
                Err(err) => set_footer(&ui, &format!("Reload failed: {err}"), true),
            }
            poll_and_apply_status(&ui, &state);
        });
    }

    // Status: Open config.toml
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_open_config(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let path = state.borrow().config_path.clone();
            if !path.exists() {
                let cfg = state.borrow().config.clone();
                if let Err(err) = save_config_atomic(&path, &cfg) {
                    set_footer(&ui, &format!("Cannot create config: {err:#}"), true);
                    return;
                }
            }
            match open_in_editor(&path) {
                Ok(()) => set_footer(&ui, "Opened config.toml", false),
                Err(err) => set_footer(&ui, &format!("Failed to open config: {err}"), true),
            }
        });
    }

    // Status: default_hotstring_mode
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_set_hotstring_mode(move |mode_idx| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mode = inject_mode_from_index(mode_idx);
            mutate_save_and_reload(&ui, &state, |cfg| {
                cfg.general.default_hotstring_mode = mode;
                Ok(())
            });
        });
    }

    // Hotstrings: Add
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_add_hotstring(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let trigger = ui.get_hs_trigger().to_string();
            let replace = ui.get_hs_replace().to_string();
            let immediate = ui.get_hs_immediate();
            let match_case = ui.get_hs_match_case();

            if mutate_save_and_reload(&ui, &state, |cfg| {
                add_hotstring(cfg, &trigger, &replace, immediate, match_case)
            }) {
                ui.set_hs_trigger(SharedString::default());
                ui.set_hs_replace(SharedString::default());
                ui.set_hs_immediate(false);
                ui.set_hs_match_case(false);
            }
        });
    }

    // Hotstrings: Delete
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_delete_hotstring(move |idx| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(index) = usize::try_from(idx) else {
                return;
            };
            mutate_save_and_reload(&ui, &state, |cfg| delete_hotstring(cfg, index));
        });
    }

    // Remaps: Add
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_add_remap(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let from = ui.get_rm_from().to_string();
            let to = ui.get_rm_to().to_string();
            let hold = ui.get_rm_hold().to_string();
            let timeout = ui.get_rm_timeout().to_string();

            if mutate_save_and_reload(&ui, &state, |cfg| {
                add_remap(cfg, &from, &to, &hold, &timeout)
            }) {
                ui.set_rm_from(SharedString::default());
                ui.set_rm_to(SharedString::default());
                ui.set_rm_hold(SharedString::default());
                ui.set_rm_timeout(SharedString::from("180"));
            }
        });
    }

    // Remaps: Delete
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_delete_remap(move |idx| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(index) = usize::try_from(idx) else {
                return;
            };
            mutate_save_and_reload(&ui, &state, |cfg| delete_remap(cfg, index));
        });
    }

    // Hotkeys: Add
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_add_hotkey(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let keys = ui.get_hk_keys().to_string();
            let app_id = ui.get_hk_app_id().to_string();
            let kind = HotkeyActionKind::from_index(ui.get_hk_action_kind());
            let value = ui.get_hk_action_value().to_string();

            if mutate_save_and_reload(&ui, &state, |cfg| {
                add_hotkey(cfg, &keys, &app_id, kind, &value)
            }) {
                ui.set_hk_keys(SharedString::default());
                ui.set_hk_app_id(SharedString::default());
                ui.set_hk_action_value(SharedString::default());
            }
        });
    }

    // Hotkeys: Delete
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_delete_hotkey(move |idx| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(index) = usize::try_from(idx) else {
                return;
            };
            mutate_save_and_reload(&ui, &state, |cfg| delete_hotkey(cfg, index));
        });
    }

    ui.run()?;
    Ok(())
}

fn mutate_save_and_reload<F>(ui: &AppWindow, state: &Rc<RefCell<AppState>>, mutator: F) -> bool
where
    F: FnOnce(&mut Config) -> Result<()>,
{
    let (mut candidate, config_path, socket_path) = {
        let st = state.borrow();
        (
            st.config.clone(),
            st.config_path.clone(),
            st.socket_path.clone(),
        )
    };

    if let Err(err) = mutator(&mut candidate) {
        set_footer(ui, &format!("{err:#}"), true);
        return false;
    }

    if let Err(err) = save_config_atomic(&config_path, &candidate) {
        set_footer(ui, &format!("Save failed: {err:#}"), true);
        return false;
    }

    state.borrow_mut().config = candidate;
    sync_config_to_ui(ui, &state.borrow().config);

    match reload_daemon(&socket_path) {
        Ok(_) => {
            set_footer(ui, "Saved and reloaded", false);
            poll_and_apply_status(ui, state);
        }
        Err(IpcError::Offline(_)) => {
            set_footer(ui, "Saved config.toml (daemon offline)", false);
        }
        Err(err) => {
            set_footer(ui, &format!("Saved, reload error: {err}"), true);
        }
    }

    true
}

fn sync_config_to_ui(ui: &AppWindow, config: &Config) {
    let hotstrings: Vec<HotstringRow> = config
        .hotstrings
        .iter()
        .map(|h| HotstringRow {
            trigger: SharedString::from(h.trigger.as_str()),
            replace: SharedString::from(h.replace.replace('\n', "\\n")),
            immediate: h.immediate,
            match_case: h.match_case,
        })
        .collect();
    ui.set_hotstrings(ModelRc::new(VecModel::from(hotstrings)));

    let remaps: Vec<RemapRow> = config
        .remaps
        .iter()
        .map(|r| RemapRow {
            from: SharedString::from(r.from.as_str()),
            to: SharedString::from(r.to.as_str()),
            hold: SharedString::from(r.hold.as_deref().unwrap_or("")),
            tap_timeout_ms: SharedString::from(r.tap_timeout_ms.to_string()),
        })
        .collect();
    ui.set_remaps(ModelRc::new(VecModel::from(remaps)));

    let hotkeys: Vec<HotkeyRow> = config
        .hotkeys
        .iter()
        .map(|hk| HotkeyRow {
            keys: SharedString::from(hk.keys.join(" + ")),
            app_id: SharedString::from(hk.app_id.as_deref().unwrap_or("")),
            summary: SharedString::from(format_hotkey_summary(hk)),
        })
        .collect();
    ui.set_hotkeys(ModelRc::new(VecModel::from(hotkeys)));

    ui.set_default_hotstring_mode(inject_mode_to_index(config.general.default_hotstring_mode));
}

fn trigger_start_daemon(ui: &AppWindow, state: &Rc<RefCell<AppState>>, start_timer: &Rc<Timer>) {
    if ui.get_daemon_starting() {
        return;
    }

    ui.set_daemon_starting(true);
    ui.set_daemon_state_text(SharedString::from("Starting..."));
    set_footer(ui, "Starting waykeyd...", false);

    let (config_path, socket_path) = {
        let st = state.borrow();
        (st.config_path.clone(), st.socket_path.clone())
    };

    let (tx, rx) = std::sync::mpsc::channel::<Result<DaemonStatus, String>>();
    state.borrow_mut().start_rx = Some(rx);

    std::thread::spawn(move || {
        let res = start_daemon_and_wait(&config_path, &socket_path, START_WAIT_TIMEOUT);
        let _ = tx.send(res);
    });

    let ui_weak = ui.as_weak();
    let state_poll = Rc::clone(state);
    let timer_weak = Rc::downgrade(start_timer);
    start_timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
        let recv_outcome = {
            let st = state_poll.borrow();
            st.start_rx.as_ref().map(|rx| rx.try_recv())
        };

        match recv_outcome {
            Some(Ok(start_res)) => {
                state_poll.borrow_mut().start_rx = None;
                if let Some(t) = timer_weak.upgrade() {
                    t.stop();
                }
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                ui.set_daemon_starting(false);

                match start_res {
                    Ok(status) => {
                        apply_online_status(&ui, &state_poll, status);
                        set_footer(&ui, "Daemon started", false);
                    }
                    Err(err) => {
                        poll_and_apply_status(&ui, &state_poll);
                        set_footer(&ui, &err, true);
                    }
                }
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {}
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) | None => {
                state_poll.borrow_mut().start_rx = None;
                if let Some(t) = timer_weak.upgrade() {
                    t.stop();
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_daemon_starting(false);
                    poll_and_apply_status(&ui, &state_poll);
                }
            }
        }
    });
}

fn apply_online_status(ui: &AppWindow, state: &Rc<RefCell<AppState>>, status: DaemonStatus) {
    state.borrow_mut().daemon_paused = status.paused;
    ui.set_daemon_online(true);
    ui.set_daemon_paused(status.paused);

    let state_label = if status.paused { "Paused" } else { "Running" };
    ui.set_daemon_state_text(SharedString::from(state_label));
    ui.set_telemetry_state(SharedString::from(state_label));
    ui.set_telemetry_window_backend(SharedString::from(status.window_backend));
    let app_id_display = if status.active_window.app_id.trim().is_empty() {
        "<none>"
    } else {
        status.active_window.app_id.as_str()
    };
    ui.set_telemetry_active_app_id(SharedString::from(app_id_display));
    ui.set_telemetry_is_terminal(SharedString::from(if status.active_window.is_terminal {
        "true"
    } else {
        "false"
    }));
    ui.set_telemetry_rule_counts(SharedString::from(format!(
        "remaps={}  hotstrings={}  hotkeys={}",
        status.remaps_count, status.hotstrings_count, status.hotkeys_count
    )));
}

fn poll_and_apply_status(ui: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let socket_path = state.borrow().socket_path.clone();
    match fetch_status(&socket_path) {
        Ok(status) => {
            apply_online_status(ui, state, status);
        }
        Err(_) => {
            state.borrow_mut().daemon_paused = false;
            ui.set_daemon_online(false);
            ui.set_daemon_paused(false);
            let label = if ui.get_daemon_starting() {
                "Starting..."
            } else {
                "Offline"
            };
            ui.set_daemon_state_text(SharedString::from(label));
            ui.set_telemetry_state(SharedString::from("Daemon not running"));
            ui.set_telemetry_window_backend(SharedString::from("-"));
            ui.set_telemetry_active_app_id(SharedString::from("-"));
            ui.set_telemetry_is_terminal(SharedString::from("-"));
            ui.set_telemetry_rule_counts(SharedString::from("-"));
        }
    }
}

fn set_footer(ui: &AppWindow, msg: &str, is_error: bool) {
    ui.set_footer_message(SharedString::from(msg));
    ui.set_footer_is_error(is_error);
}

fn open_in_editor(path: &Path) -> std::io::Result<()> {
    Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Open the native KDE file picker (`kdialog --getopenfilename`, with `zenity` fallback)
/// filtered to `*.ahk`. Returns `Ok(None)` if the user cancelled.
fn pick_ahk_file() -> Result<Option<PathBuf>, String> {
    let start_dir = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());

    let kdialog_attempt = Command::new("kdialog")
        .args([
            "--title",
            "Import AutoHotkey Script",
            "--getopenfilename",
            &start_dir,
            "AutoHotkey Scripts (*.ahk);;All Files (*)",
        ])
        .output();

    match kdialog_attempt {
        Ok(out) => {
            if !out.status.success() {
                return Ok(None);
            }
            let selected = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if selected.is_empty() {
                Ok(None)
            } else {
                Ok(Some(PathBuf::from(selected)))
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let zenity_out = Command::new("zenity")
                .args([
                    "--file-selection",
                    "--title=Import AutoHotkey Script",
                    "--file-filter=AutoHotkey Scripts (*.ahk) | *.ahk",
                    "--file-filter=All Files | *",
                ])
                .output()
                .map_err(|zerr| {
                    format!("No native file picker found (tried kdialog and zenity): {zerr}")
                })?;

            if !zenity_out.status.success() {
                return Ok(None);
            }
            let selected = String::from_utf8_lossy(&zenity_out.stdout)
                .trim()
                .to_string();
            if selected.is_empty() {
                Ok(None)
            } else {
                Ok(Some(PathBuf::from(selected)))
            }
        }
        Err(err) => Err(format!("Failed to launch kdialog: {err}")),
    }
}

fn handle_ahk_import(ui: &AppWindow, state: &Rc<RefCell<AppState>>, ahk_path: &Path) {
    let (mut candidate, config_path, socket_path) = {
        let st = state.borrow();
        (
            st.config.clone(),
            st.config_path.clone(),
            st.socket_path.clone(),
        )
    };

    let report = match import_ahk_file(ahk_path, &mut candidate) {
        Ok(r) => r,
        Err(err) => {
            set_footer(ui, &format!("Failed to read .ahk file: {err}"), true);
            return;
        }
    };

    if let Err(err) = save_config_atomic(&config_path, &candidate) {
        set_footer(ui, &format!("Import validation/save failed: {err:#}"), true);
        return;
    }

    state.borrow_mut().config = candidate;
    sync_config_to_ui(ui, &state.borrow().config);

    match reload_daemon(&socket_path) {
        Ok(_) => {
            set_footer(ui, "Imported .ahk and reloaded daemon", false);
            poll_and_apply_status(ui, state);
        }
        Err(IpcError::Offline(_)) => {
            set_footer(ui, "Imported .ahk (daemon offline)", false);
        }
        Err(err) => {
            set_footer(ui, &format!("Imported .ahk, reload error: {err}"), true);
        }
    }

    let unsupported_lines: Vec<SharedString> = report
        .unsupported
        .iter()
        .map(|u| SharedString::from(format!("Line {}: {}", u.line_no, u.reason)))
        .collect();

    ui.set_import_summary(SharedString::from(report.summary_line()));
    ui.set_import_unsupported(ModelRc::new(VecModel::from(unsupported_lines)));
    ui.set_import_panel_visible(true);
}
