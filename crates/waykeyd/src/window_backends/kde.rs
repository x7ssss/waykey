use parking_lot::Mutex;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use waykey_core::io::BoxFuture;
use waykey_core::{
    ActiveWindow, ActiveWindowProvider, KeyboardLayout, SharedActiveWindow, WindowError,
};
use zbus::export::futures_core::Stream;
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

const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

static TEMP_SCRIPT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// KDE Plasma keyboard layout D-Bus service (`org.kde.keyboard`).
pub const KDE_KEYBOARD_BUS_NAME: &str = "org.kde.keyboard";
/// KDE Plasma keyboard layouts D-Bus object path (`/Layouts`).
pub const KDE_LAYOUTS_PATH: &str = "/Layouts";
/// KDE Plasma keyboard layouts D-Bus interface (`org.kde.KeyboardLayouts`).
pub const KDE_LAYOUTS_IFACE: &str = "org.kde.KeyboardLayouts";

/// Resolve a KDE `getLayoutsList()` entry (`(short_name, variant, display_name)`) at `index`
/// into a canonical [`KeyboardLayout`].
pub fn resolve_kde_layout(
    layouts_list: &[(String, String, String)],
    index: u32,
) -> Option<KeyboardLayout> {
    let (layout, variant, _display) = layouts_list.get(index as usize)?;
    Some(KeyboardLayout::new(layout, variant))
}

async fn next_signal_msg(
    stream: &mut zbus::proxy::SignalStream<'_>,
) -> Option<zbus::message::Message> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

/// Query KDE Plasma's active keyboard layout over D-Bus (`org.kde.keyboard` / `/Layouts`)
/// and stream updates whenever the `layoutChanged` or `layoutListChanged` signal fires.
///
/// Fails gracefully (logs and exits cleanly) if `org.kde.keyboard` is unavailable.
pub async fn watch_kde_keyboard_layout(
    layout_tx: mpsc::UnboundedSender<KeyboardLayout>,
    cancel: CancellationToken,
) {
    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(err) => {
            debug!(
                error = %err,
                "failed to connect to session D-Bus for KDE keyboard layout tracking"
            );
            return;
        }
    };

    let proxy = match Proxy::new(
        &conn,
        KDE_KEYBOARD_BUS_NAME,
        KDE_LAYOUTS_PATH,
        KDE_LAYOUTS_IFACE,
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            debug!(
                error = %err,
                "failed to create org.kde.keyboard /Layouts proxy"
            );
            return;
        }
    };

    let mut layouts_list: Vec<(String, String, String)> = match proxy
        .call("getLayoutsList", &())
        .await
    {
        Ok(list) => list,
        Err(err) => {
            debug!(
                error = %err,
                "org.kde.keyboard.getLayoutsList unavailable; skipping dynamic KDE layout tracking"
            );
            return;
        }
    };

    if let Ok(idx) = proxy.call::<_, _, u32>("getLayout", &()).await {
        if let Some(layout) = resolve_kde_layout(&layouts_list, idx) {
            info!(
                layout = %layout.layout,
                variant = %layout.variant,
                is_us_qwerty = layout.is_us_qwerty(),
                "detected initial KDE keyboard layout"
            );
            let _ = layout_tx.send(layout);
        }
    }

    let mut layout_changed_stream = match proxy.receive_signal("layoutChanged").await {
        Ok(s) => s,
        Err(err) => {
            debug!(
                error = %err,
                "failed to subscribe to org.kde.keyboard layoutChanged signal"
            );
            return;
        }
    };

    let mut list_changed_stream = match proxy.receive_signal("layoutListChanged").await {
        Ok(s) => s,
        Err(err) => {
            debug!(
                error = %err,
                "failed to subscribe to org.kde.keyboard layoutListChanged signal"
            );
            return;
        }
    };

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                break;
            }
            maybe_msg = next_signal_msg(&mut layout_changed_stream) => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                if let Ok(new_idx) = msg.body().deserialize::<u32>() {
                    if let Some(layout) = resolve_kde_layout(&layouts_list, new_idx) {
                        info!(
                            layout = %layout.layout,
                            variant = %layout.variant,
                            is_us_qwerty = layout.is_us_qwerty(),
                            "KDE keyboard layout changed"
                        );
                        if layout_tx.send(layout).is_err() {
                            break;
                        }
                    }
                }
            }
            maybe_msg = next_signal_msg(&mut list_changed_stream) => {
                if maybe_msg.is_none() {
                    break;
                }
                if let Ok(new_list) = proxy.call::<_, _, Vec<(String, String, String)>>("getLayoutsList", &()).await {
                    layouts_list = new_list;
                    if let Ok(idx) = proxy.call::<_, _, u32>("getLayout", &()).await {
                        if let Some(layout) = resolve_kde_layout(&layouts_list, idx) {
                            info!(
                                layout = %layout.layout,
                                variant = %layout.variant,
                                is_us_qwerty = layout.is_us_qwerty(),
                                "KDE keyboard layout list updated"
                            );
                            if layout_tx.send(layout).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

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
        std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|v| v.to_ascii_lowercase().contains("kde"))
    }
}

/// Generate the minimal KDE Plasma 6 KWin JS script that passively reports active window changes
/// back to `waykeyd` over the session D-Bus.
pub fn build_kwin_script() -> String {
    format!(
        r#"// Auto-generated temporary KWin 6 script for WayKey passive active-window tracking.
function reportActiveWindow(w) {{
    var appId = w ? String(w.resourceClass || "") : "";
    var title = w ? String(w.caption || "") : "";
    callDBus(
        "{bus}",
        "{path}",
        "{iface}",
        "{method}",
        appId,
        title
    );
}}

workspace.windowActivated.connect(reportActiveWindow);
reportActiveWindow(workspace.activeWindow);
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
    last_seen: Mutex<(String, String)>,
}

impl ActiveWindowReceiver {
    pub fn new(
        state: SharedActiveWindow,
        terminal_app_ids: Vec<String>,
        on_change: Option<mpsc::UnboundedSender<ActiveWindow>>,
    ) -> Self {
        let initial = {
            let guard = state.read();
            (guard.app_id.clone(), guard.title.clone())
        };
        Self {
            state,
            terminal_app_ids,
            on_change,
            last_seen: Mutex::new(initial),
        }
    }

    /// Apply an incoming `(app_id, title)` notification, deduplicating unchanged updates.
    ///
    /// Empty updates clear the stored active window so stale `app_id` values do not linger when
    /// KWin reports no active window.
    pub fn apply_update(&self, app_id: String, title: String) -> Option<ActiveWindow> {
        let app_id = app_id.trim().to_string();
        let title = title.trim().to_string();

        let current = (app_id.clone(), title.clone());
        {
            let mut last = self.last_seen.lock();
            if *last == current {
                return None;
            }
            *last = current;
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

fn kwin_script_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_dir() {
                return path;
            }
        }
    }
    std::env::temp_dir()
}

struct TempScriptFile {
    path: PathBuf,
}

impl TempScriptFile {
    fn create(contents: &str) -> std::io::Result<Self> {
        Self::create_in_dir(&kwin_script_dir(), contents)
    }

    fn create_in_dir(dir: &Path, contents: &str) -> std::io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = TEMP_SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("waykey-kwin-active-window-{pid}-{seq}.js"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    if let Err(err) = file.write_all(contents.as_bytes()) {
                        let _ = std::fs::remove_file(&path);
                        return Err(err);
                    }
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary KWin script file",
        ))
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

async fn retry_with_backoff<T, E, F, Fut>(
    cancel: &CancellationToken,
    initial_delay: Duration,
    max_delay: Duration,
    mut op: F,
    mut on_error: impl FnMut(&E, Duration),
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut delay = initial_delay;
    loop {
        match op().await {
            Ok(val) => return Some(val),
            Err(err) => {
                on_error(&err, delay);
                tokio::select! {
                    _ = cancel.cancelled() => return None,
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = delay.saturating_mul(2).min(max_delay);
            }
        }
    }
}

async fn load_and_start_kwin_script(
    conn: &Connection,
    script_path: &str,
    plugin_name: &str,
) -> Result<i32, String> {
    let proxy = Proxy::new(
        conn,
        KWIN_BUS_NAME,
        KWIN_SCRIPTING_PATH,
        KWIN_SCRIPTING_IFACE,
    )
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
    let Ok(proxy) = Proxy::new(
        conn,
        KWIN_BUS_NAME,
        KWIN_SCRIPTING_PATH,
        KWIN_SCRIPTING_IFACE,
    )
    .await
    else {
        return;
    };

    match proxy
        .call::<_, _, bool>("unloadScript", &(plugin_name,))
        .await
    {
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
            let Some(conn) = retry_with_backoff(
                &cancel,
                INITIAL_RETRY_BACKOFF,
                MAX_RETRY_BACKOFF,
                || {
                    let state = state.clone();
                    let terminal_app_ids = terminal_app_ids.clone();
                    let on_change = on_change.clone();
                    async move {
                        let receiver =
                            ActiveWindowReceiver::new(state, terminal_app_ids, on_change);
                        let builder = zbus::connection::Builder::session()
                            .and_then(|b| b.name(DBUS_BUS_NAME))
                            .and_then(|b| b.serve_at(DBUS_OBJECT_PATH, receiver))?;
                        builder.build().await
                    }
                },
                |err, delay| {
                    warn!(
                        error = %err,
                        bus = DBUS_BUS_NAME,
                        retry_in_secs = delay.as_secs(),
                        "failed to register KDE session D-Bus receiver; retrying with backoff"
                    );
                },
            )
            .await
            else {
                return Ok(());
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

            let Some(script_id) = retry_with_backoff(
                &cancel,
                INITIAL_RETRY_BACKOFF,
                MAX_RETRY_BACKOFF,
                || load_and_start_kwin_script(&conn, &script_path, KWIN_SCRIPT_PLUGIN_NAME),
                |err, delay| {
                    warn!(
                        error = %err,
                        retry_in_secs = delay.as_secs(),
                        "failed to load/start KWin active-window script; retrying with backoff"
                    );
                },
            )
            .await
            else {
                drop(temp_script);
                return Ok(());
            };

            info!(
                script_id,
                plugin = KWIN_SCRIPT_PLUGIN_NAME,
                dbus_name = DBUS_BUS_NAME,
                dbus_path = DBUS_OBJECT_PATH,
                "started passive KDE Plasma 6 KWin active-window script"
            );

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
        assert!(script.contains("var appId = w ?"));
        assert!(!script.contains("if (!w)"));
        assert!(!script.contains("queryWindowInfo"));
    }

    #[test]
    fn receiver_updates_shared_state_notifies_channel_and_deduplicates() {
        let state = shared_active_window(ActiveWindow::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let receiver =
            ActiveWindowReceiver::new(state.clone(), vec!["konsole".to_string()], Some(tx));

        // Empty updates when already empty are deduplicated.
        assert!(receiver
            .apply_update("   ".to_string(), "".to_string())
            .is_none());
        assert!(rx.try_recv().is_err());

        // First real update updates shared state and notifies channel.
        let win = receiver
            .apply_update("org.kde.konsole".to_string(), "bash — Konsole".to_string())
            .expect("expected active window update");
        assert_eq!(win.app_id, "org.kde.konsole");
        assert_eq!(win.title, "bash — Konsole");
        assert!(win.is_terminal);
        assert_eq!(*state.read(), win);
        assert_eq!(rx.try_recv().unwrap(), win);

        // Duplicate update is deduplicated.
        assert!(receiver
            .apply_update("org.kde.konsole".to_string(), "bash — Konsole".to_string(),)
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

        // Empty/null window update clears the stored active window instead of keeping stale app_id.
        let cleared = receiver
            .apply_update("".to_string(), "".to_string())
            .expect("expected empty update to clear stale active window");
        assert_eq!(cleared, ActiveWindow::default());
        assert_eq!(*state.read(), ActiveWindow::default());
        assert_eq!(rx.try_recv().unwrap(), ActiveWindow::default());

        // Consecutive empty update is deduplicated.
        assert!(receiver
            .apply_update("  ".to_string(), "".to_string())
            .is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn temp_script_file_uses_0600_permissions_and_cleans_up_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir();
        let temp = TempScriptFile::create_in_dir(&dir, "// test script").expect("create script");
        let path = temp.path.clone();

        let mode = std::fs::metadata(&path)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "// test script");

        drop(temp);
        assert!(!path.exists(), "temp script must be removed on drop");
    }

    #[tokio::test]
    async fn retry_with_backoff_retries_transient_failures_and_succeeds() {
        let cancel = CancellationToken::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let delays = std::sync::Arc::new(Mutex::new(Vec::new()));

        let attempts_ref = attempts.clone();
        let delays_ref = delays.clone();
        let result = retry_with_backoff(
            &cancel,
            Duration::from_millis(5),
            Duration::from_millis(12),
            move || {
                let n = attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err("kwin not ready")
                    } else {
                        Ok(42)
                    }
                }
            },
            move |_err, delay| {
                delays_ref.lock().push(delay);
            },
        )
        .await;

        assert_eq!(result, Some(42));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(
            *delays.lock(),
            vec![Duration::from_millis(5), Duration::from_millis(10)]
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_stops_when_cancelled() {
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let result: Option<()> = retry_with_backoff(
            &cancel,
            Duration::from_secs(10),
            Duration::from_secs(30),
            || async { Err("still unavailable") },
            move |_err, _delay| {
                cancel_trigger.cancel();
            },
        )
        .await;

        assert!(result.is_none());
    }

    #[test]
    fn resolve_kde_layout_maps_dbus_tuples_and_detects_us_vs_cyrillic() {
        let list = vec![
            ("us".to_string(), "".to_string(), "English (US)".to_string()),
            (
                "bg".to_string(),
                "phonetic".to_string(),
                "Bulgarian (traditional phonetic)".to_string(),
            ),
        ];

        let us = resolve_kde_layout(&list, 0).expect("index 0");
        assert_eq!(us, KeyboardLayout::new("us", ""));
        assert!(us.is_us_qwerty());

        let bg = resolve_kde_layout(&list, 1).expect("index 1");
        assert_eq!(bg, KeyboardLayout::new("bg", "phonetic"));
        assert!(!bg.is_us_qwerty());

        assert!(resolve_kde_layout(&list, 2).is_none());
    }
}
