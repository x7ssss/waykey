use parking_lot::Mutex;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use waykey_core::io::BoxFuture;
use waykey_core::{ActiveWindow, ActiveWindowProvider, SharedActiveWindow, WindowError};
use zbus::{Connection, Proxy};

/// Session D-Bus well-known name exposed by `waykeyd` to receive KWin active-window notifications.
pub const DBUS_BUS_NAME: &str = "org.waykey.Daemon";
/// D-Bus object path for active-window callbacks from KWin.
pub const DBUS_OBJECT_PATH: &str = "/org/waykey/ActiveWindow";
/// D-Bus interface name for active-window callbacks from KWin.
pub const DBUS_INTERFACE_NAME: &str = "org.waykey.Daemon";
/// D-Bus method name invoked by the KWin script on window activation.
pub const DBUS_METHOD_NAME: &str = "SetActiveWindow";
/// Plugin name registered with `org.kde.kwin.Scripting` so it can be cleanly unloaded on exit.
pub const KWIN_SCRIPT_PLUGIN_NAME: &str = "waykey-active-window";

const KWIN_BUS_NAME: &str = "org.kde.KWin";
const KWIN_SCRIPTING_PATH: &str = "/Scripting";
const KWIN_SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";

/// Passive, event-driven KDE Plasma 6 active-window backend powered by a temporary KWin script.
///
/// Registers `org.waykey.Daemon` at `/org/waykey/ActiveWindow` on the session D-Bus and loads a
/// minimal KWin JS script via `org.kde.kwin.Scripting` that listens to `workspace.windowActivated`.
/// Never calls `org.kde.KWin.queryWindowInfo` and never polls.
#[derive(Debug, Default, Clone)]
pub struct KdeWindowProvider;

impl KdeWindowProvider {
    pub fn new() -> Self {
        Self
    }

    /// Detect KDE Plasma session from standard environment variables.
    pub fn is_kde_session() -> bool {
        if std::env::var("KDE_FULL_SESSION")
            .is_ok_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
        {
            return true;
        }
        std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|v| v.to_ascii_lowercase().contains("kde"))
    }
}

/// Generate the minimal KDE Plasma 6 KWin JS script that passively reports active window changes
/// back to `waykeyd` over the session D-Bus.
pub fn build_kwin_script() -> String {
    format!(
        r#"// Auto-generated temporary KWin 6 script for WayKey passive active-window tracking.
function reportActiveWindow(w) {{
    if (!w) {{
        return;
    }}
    callDBus(
        "{bus}",
        "{path}",
        "{iface}",
        "{method}",
        String(w.resourceClass || ""),
        String(w.caption || "")
    );
}}

workspace.windowActivated.connect(reportActiveWindow);
if (workspace.activeWindow) {{
    reportActiveWindow(workspace.activeWindow);
}}
"#,
        bus = DBUS_BUS_NAME,
        path = DBUS_OBJECT_PATH,
        iface = DBUS_INTERFACE_NAME,
        method = DBUS_METHOD_NAME,
    )
}

/// D-Bus receiver object exposed at `/org/waykey/ActiveWindow` on `org.waykey.Daemon`.
pub struct ActiveWindowReceiver {
    state: SharedActiveWindow,
    terminal_app_ids: Vec<String>,
    on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
    last_seen: Mutex<Option<(String, String)>>,
}

impl ActiveWindowReceiver {
    pub fn new(
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
    ) -> Self {
        Self {
            state,
            terminal_app_ids,
            on_change,
            last_seen: Mutex::new(None),
        }
    }

    /// Apply an incoming `(app_id, title)` notification, deduplicating unchanged updates.
    pub fn apply_update(&self, app_id: String, title: String) -> Option<ActiveWindow> {
        let app_id = app_id.trim().to_string();
        let title = title.trim().to_string();
        if app_id.is_empty() && title.is_empty() {
            return None;
        }

        let current = (app_id.clone(), title.clone());
        {
            let mut last = self.last_seen.lock();
            if last.as_ref() == Some(&current) {
                return None;
            }
            *last = Some(current);
        }

        let win = ActiveWindow::new(app_id, title, &self.terminal_app_ids);
        debug!(
            app_id = %win.app_id,
            is_terminal = win.is_terminal,
            "KDE active window updated via KWin script"
        );
        *self.state.write() = win.clone();
        if let Some(tx) = &self.on_change {
            let _ = tx.send(win.clone());
        }
        Some(win)
    }
}

#[zbus::interface(name = "org.waykey.Daemon")]
impl ActiveWindowReceiver {
    #[zbus(name = "SetActiveWindow")]
    fn set_active_window(&self, app_id: String, title: String) {
        self.apply_update(app_id, title);
    }
}

struct TempScriptFile {
    path: PathBuf,
}

impl TempScriptFile {
    fn create(contents: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "waykey-kwin-active-window-{}.js",
            std::process::id()
        ));
        std::fs::write(&path, contents)?;
        Ok(Self { path })
    }

    fn path_str(&self) -> Result<String, String> {
        self.path
            .to_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| format!("non-UTF-8 temporary script path: {}", self.path.display()))
    }
}

impl Drop for TempScriptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn load_and_start_kwin_script(
    conn: &Connection,
    script_path: &str,
    plugin_name: &str,
) -> Result<i32, String> {
    let proxy = Proxy::new(conn, KWIN_BUS_NAME, KWIN_SCRIPTING_PATH, KWIN_SCRIPTING_IFACE)
        .await
        .map_err(|e| format!("failed to create {KWIN_SCRIPTING_IFACE} proxy: {e}"))?;

    // Best-effort unload of any stale script left behind by a previous unclean exit.
    let _: Result<bool, _> = proxy.call("unloadScript", &(plugin_name,)).await;

    let script_id: i32 = proxy
        .call("loadScript", &(script_path, plugin_name))
        .await
        .map_err(|e| format!("{KWIN_SCRIPTING_IFACE}.loadScript failed: {e}"))?;

    if script_id < 0 {
        return Err(format!(
            "{KWIN_SCRIPTING_IFACE}.loadScript rejected script (returned {script_id})"
        ));
    }

    proxy
        .call::<_, _, ()>("start", &())
        .await
        .map_err(|e| format!("{KWIN_SCRIPTING_IFACE}.start failed: {e}"))?;

    Ok(script_id)
}

async fn unload_kwin_script(conn: &Connection, plugin_name: &str) {
    let Ok(proxy) =
        Proxy::new(conn, KWIN_BUS_NAME, KWIN_SCRIPTING_PATH, KWIN_SCRIPTING_IFACE).await
    else {
        return;
    };

    match proxy.call::<_, _, bool>("unloadScript", &(plugin_name,)).await {
        Ok(unloaded) => {
            debug!(
                plugin_name,
                unloaded, "unloaded temporary KWin active-window script"
            );
        }
        Err(err) => {
            debug!(
                plugin_name,
                error = %err,
                "failed to unload temporary KWin active-window script during shutdown"
            );
        }
    }
}

impl ActiveWindowProvider for KdeWindowProvider {
    fn backend_name(&self) -> &'static str {
        "kde-plasma"
    }

    fn run(
        &self,
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), WindowError>> {
        Box::pin(async move {
            let receiver = ActiveWindowReceiver::new(state, terminal_app_ids, on_change);

            let conn = match zbus::connection::Builder::session()
                .and_then(|b| b.name(DBUS_BUS_NAME))
                .and_then(|b| b.serve_at(DBUS_OBJECT_PATH, receiver))
            {
                Ok(builder) => match builder.build().await {
                    Ok(c) => c,
                    Err(err) => {
                        warn!(
                            error = %err,
                            bus = DBUS_BUS_NAME,
                            "failed to connect to KDE session D-Bus; falling back to global-only mode"
                        );
                        cancel.cancelled().await;
                        return Ok(());
                    }
                },
                Err(err) => {
                    warn!(
                        error = %err,
                        bus = DBUS_BUS_NAME,
                        "failed to configure KDE D-Bus receiver; falling back to global-only mode"
                    );
                    cancel.cancelled().await;
                    return Ok(());
                }
            };

            let script_contents = build_kwin_script();
            let temp_script = match TempScriptFile::create(&script_contents) {
                Ok(file) => file,
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to write temporary KWin active-window script; falling back to global-only mode"
                    );
                    cancel.cancelled().await;
                    return Ok(());
                }
            };

            let script_path = match temp_script.path_str() {
                Ok(path) => path,
                Err(err) => {
                    warn!(
                        error = %err,
                        "invalid temporary KWin script path; falling back to global-only mode"
                    );
                    drop(temp_script);
                    cancel.cancelled().await;
                    return Ok(());
                }
            };

            match load_and_start_kwin_script(&conn, &script_path, KWIN_SCRIPT_PLUGIN_NAME).await {
                Ok(script_id) => {
                    info!(
                        script_id,
                        plugin = KWIN_SCRIPT_PLUGIN_NAME,
                        dbus_name = DBUS_BUS_NAME,
                        dbus_path = DBUS_OBJECT_PATH,
                        "started passive KDE Plasma 6 KWin active-window script"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to load/start KWin active-window script; falling back to global-only mode"
                    );
                    drop(temp_script);
                    cancel.cancelled().await;
                    return Ok(());
                }
            }

            // Passive event-driven wait: zbus dispatches SetActiveWindow calls in the background.
            cancel.cancelled().await;

            unload_kwin_script(&conn, KWIN_SCRIPT_PLUGIN_NAME).await;
            drop(temp_script);

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use waykey_core::shared_active_window;

    #[test]
    fn kwin_script_uses_window_activated_and_call_dbus_without_polling() {
        let script = build_kwin_script();
        assert!(script.contains("workspace.windowActivated.connect"));
        assert!(script.contains("callDBus("));
        assert!(script.contains(DBUS_BUS_NAME));
        assert!(script.contains(DBUS_OBJECT_PATH));
        assert!(script.contains(DBUS_METHOD_NAME));
        assert!(script.contains("w.resourceClass"));
        assert!(script.contains("w.caption"));
        assert!(!script.contains("queryWindowInfo"));
    }

    #[test]
    fn receiver_updates_shared_state_notifies_channel_and_deduplicates() {
        let state = shared_active_window(ActiveWindow::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let receiver =
            ActiveWindowReceiver::new(state.clone(), vec!["konsole".to_string()], Some(tx));

        // Empty updates are ignored.
        assert!(receiver
            .apply_update("   ".to_string(), "".to_string())
            .is_none());
        assert!(rx.try_recv().is_err());

        // First real update updates shared state and notifies channel.
        let win = receiver
            .apply_update(
                "org.kde.konsole".to_string(),
                "bash — Konsole".to_string(),
            )
            .expect("expected active window update");
        assert_eq!(win.app_id, "org.kde.konsole");
        assert_eq!(win.title, "bash — Konsole");
        assert!(win.is_terminal);
        assert_eq!(*state.read(), win);
        assert_eq!(rx.try_recv().unwrap(), win);

        // Duplicate update is deduplicated.
        assert!(receiver
            .apply_update(
                "org.kde.konsole".to_string(),
                "bash — Konsole".to_string(),
            )
            .is_none());
        assert!(rx.try_recv().is_err());

        // Subsequent window switch updates state again.
        let win2 = receiver
            .apply_update("firefox".to_string(), "WayKey".to_string())
            .expect("expected second active window update");
        assert_eq!(win2.app_id, "firefox");
        assert!(!win2.is_terminal);
        assert_eq!(*state.read(), win2);
        assert_eq!(rx.try_recv().unwrap(), win2);
    }
}
