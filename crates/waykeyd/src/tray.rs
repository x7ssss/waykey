use crate::ipc_server::ControlMessage;
use ksni::menu::StandardItem;
use ksni::{Category, Icon, MenuItem, Status, ToolTip, Tray, TrayMethods};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use waykey_core::{IpcRequest, IpcResponse};

/// Standard ARGB32 icon sizes exported to StatusNotifierHost (KDE Plasma, Waybar, etc.).
pub const TRAY_ICON_SIZES: [i32; 2] = [32, 64];

/// Active state monochrome foreground color (`#e4e6eb`).
const COLOR_ACTIVE: (u8, u8, u8) = (0xe4, 0xe6, 0xeb);

/// Paused state muted foreground color (`#6b7280`).
const COLOR_PAUSED: (u8, u8, u8) = (0x6b, 0x72, 0x80);

/// Generate 32x32 and 64x64 ARGB32 geometric tray icons for the requested state.
pub fn generate_tray_icons(paused: bool) -> Vec<Icon> {
    TRAY_ICON_SIZES
        .iter()
        .map(|&size| render_tray_icon(size, paused))
        .collect()
}

/// Render a single `size x size` ARGB32 (`[A, R, G, B]` network byte order) geometric keycap icon.
///
/// The icon consists of:
/// - Transparent background (`alpha = 0`)
/// - Crisp rounded-square keycap outline
/// - Sharp minimal geometric `W` glyph centered inside
/// - When `paused == true`, muted palette with a clean diagonal slash and knockout halo
pub fn render_tray_icon(size: i32, paused: bool) -> Icon {
    let dim = size.max(1) as usize;
    let mut data = vec![0u8; dim * dim * 4];
    let s = dim as f32;
    let (r, g, b) = if paused { COLOR_PAUSED } else { COLOR_ACTIVE };

    // Keycap rounded-square geometry.
    let cx = s * 0.5;
    let cy = s * 0.5;
    let half_extent = s * 0.40;
    let corner_radius = s * 0.14;
    let stroke_width = (s * 0.085).max(2.0);

    // Sharp minimal `W` polyline vertices inside the keycap.
    let w_pts = [
        (0.27 * s, 0.30 * s),
        (0.37 * s, 0.70 * s),
        (0.50 * s, 0.43 * s),
        (0.63 * s, 0.70 * s),
        (0.73 * s, 0.30 * s),
    ];

    // Paused diagonal slash endpoints (kept well inside the canvas so corners stay alpha = 0).
    let slash_a = (0.17 * s, 0.17 * s);
    let slash_b = (0.83 * s, 0.83 * s);
    let slash_width = (s * 0.09).max(2.0);
    let halo_pad = (s * 0.055).max(1.25);

    for y in 0..dim {
        let py = y as f32 + 0.5;
        for x in 0..dim {
            let px = x as f32 + 0.5;

            // Signed distance to rounded-square keycap outline.
            let sd_box = sd_rounded_box(px - cx, py - cy, half_extent, half_extent, corner_radius);
            let sd_outline = sd_box.abs() - stroke_width * 0.5;

            // Signed distance to the 4 segments forming the `W` glyph.
            let d_w = sd_segment((px, py), w_pts[0], w_pts[1])
                .min(sd_segment((px, py), w_pts[1], w_pts[2]))
                .min(sd_segment((px, py), w_pts[2], w_pts[3]))
                .min(sd_segment((px, py), w_pts[3], w_pts[4]));
            let sd_w = d_w - stroke_width * 0.5;

            let sd_base = sd_outline.min(sd_w);
            let base_cov = (0.5 - sd_base).clamp(0.0, 1.0);

            let coverage = if paused {
                let d_slash = sd_segment((px, py), slash_a, slash_b);
                let sd_slash = d_slash - slash_width * 0.5;
                let sd_halo = d_slash - (slash_width * 0.5 + halo_pad);
                let slash_cov = (0.5 - sd_slash).clamp(0.0, 1.0);
                let halo_cov = (0.5 - sd_halo).clamp(0.0, 1.0);
                (base_cov * (1.0 - halo_cov)).max(slash_cov)
            } else {
                base_cov
            };

            let alpha = (coverage * 255.0).round() as u8;
            if alpha > 0 {
                let idx = (y * dim + x) * 4;
                data[idx] = alpha;
                data[idx + 1] = r;
                data[idx + 2] = g;
                data[idx + 3] = b;
            }
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}

/// Signed distance to an axis-aligned rounded box centered at the origin.
fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, radius: f32) -> f32 {
    let qx = px.abs() - (hx - radius);
    let qy = py.abs() - (hy - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Unsigned Euclidean distance from point `p` to line segment `a..b`.
fn sd_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = p.0 - a.0;
    let pay = p.1 - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

/// Native StatusNotifierItem tray service for `waykeyd`.
pub struct WayKeyTray {
    paused: bool,
    config_path: Option<PathBuf>,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    cancel: CancellationToken,
    active_icons: Vec<Icon>,
    paused_icons: Vec<Icon>,
}

impl WayKeyTray {
    pub fn new(
        config_path: Option<PathBuf>,
        control_tx: mpsc::UnboundedSender<ControlMessage>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            paused: false,
            config_path,
            control_tx,
            cancel,
            active_icons: generate_tray_icons(false),
            paused_icons: generate_tray_icons(true),
        }
    }

    fn status_label(&self) -> String {
        if self.paused {
            "WayKey - Paused".to_string()
        } else {
            "WayKey - Running".to_string()
        }
    }

    fn dispatch_control(&self, request: IpcRequest, action_name: &'static str) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .control_tx
            .send(ControlMessage {
                request,
                reply: reply_tx,
            })
            .is_err()
        {
            warn!(
                action = action_name,
                "failed to send tray command: daemon loop closed"
            );
            return;
        }

        tokio::spawn(async move {
            match reply_rx.await {
                Ok(IpcResponse::Ok { message }) => {
                    info!(action = action_name, message = %message, "tray action completed");
                }
                Ok(IpcResponse::Error { message }) => {
                    warn!(action = action_name, error = %message, "tray action failed");
                }
                Ok(other) => {
                    debug!(action = action_name, response = ?other, "tray action response");
                }
                Err(_) => {
                    warn!(
                        action = action_name,
                        "daemon dropped tray command reply channel"
                    );
                }
            }
        });
    }
}

impl Tray for WayKeyTray {
    fn id(&self) -> String {
        "waykey".to_string()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn title(&self) -> String {
        "WayKey".to_string()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_theme_path(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        if self.paused {
            self.paused_icons.clone()
        } else {
            self.active_icons.clone()
        }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
            title: self.status_label(),
            description: "Click to open WayKey".to_string(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let token = ksni::current_xdg_activation_token();
        launch_waykey_gui(token);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let header = MenuItem::Standard(StandardItem {
            label: self.status_label(),
            enabled: false,
            ..Default::default()
        });

        let open_gui = MenuItem::Standard(StandardItem {
            label: "Open WayKey".to_string(),
            activate: Box::new(|_| {
                let token = ksni::current_xdg_activation_token();
                launch_waykey_gui(token);
            }),
            ..Default::default()
        });

        let toggle_pause = MenuItem::Standard(StandardItem {
            label: if self.paused {
                "Resume".to_string()
            } else {
                "Pause".to_string()
            },
            activate: Box::new(|this: &mut Self| {
                this.paused = !this.paused;
                let (req, name) = if this.paused {
                    (IpcRequest::Pause, "pause")
                } else {
                    (IpcRequest::Resume, "resume")
                };
                this.dispatch_control(req, name);
            }),
            ..Default::default()
        });

        let reload_config = MenuItem::Standard(StandardItem {
            label: "Reload Config".to_string(),
            activate: Box::new(|this: &mut Self| {
                this.dispatch_control(IpcRequest::Reload, "reload");
            }),
            ..Default::default()
        });

        let edit_config = MenuItem::Standard(StandardItem {
            label: "Edit Config File".to_string(),
            enabled: self.config_path.is_some(),
            activate: Box::new(|this: &mut Self| {
                if let Some(path) = &this.config_path {
                    open_config_file(path);
                }
            }),
            ..Default::default()
        });

        let quit = MenuItem::Standard(StandardItem {
            label: "Quit".to_string(),
            activate: Box::new(|this: &mut Self| {
                info!("quit requested from system tray — initiating clean shutdown");
                this.cancel.cancel();
            }),
            ..Default::default()
        });

        vec![
            header,
            open_gui,
            MenuItem::Separator,
            toggle_pause,
            reload_config,
            edit_config,
            MenuItem::Separator,
            quit,
        ]
    }
}

/// Spawn the `ksni` system tray service and synchronize its icon/menu state with the daemon.
///
/// If no `StatusNotifierWatcher` D-Bus service is available, logs a warning and returns cleanly
/// so `waykeyd` continues running headless.
pub fn spawn_tray(
    config_path: Option<PathBuf>,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    mut paused_rx: watch::Receiver<bool>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let tray = WayKeyTray::new(config_path, control_tx, cancel.clone());
        let spawn_result = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tray.spawn() => res,
        };

        let handle = match spawn_result {
            Ok(h) => {
                info!("system tray icon registered via StatusNotifierItem");
                h
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "system tray unavailable (no StatusNotifierWatcher); continuing headless"
                );
                return;
            }
        };

        // Sync initial paused state if it changed before registration completed.
        let initial_paused = *paused_rx.borrow_and_update();
        if initial_paused {
            handle.update(|t| t.paused = true).await;
        }

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    handle.shutdown().await;
                    break;
                }
                changed = paused_rx.changed() => {
                    if changed.is_err() {
                        handle.shutdown().await;
                        break;
                    }
                    let is_paused = *paused_rx.borrow_and_update();
                    handle.update(|t| {
                        t.paused = is_paused;
                    }).await;
                }
            }
        }
    })
}

/// Locate `waykey-gui`: check next to the running `waykeyd` executable first, then fall back to `$PATH`.
pub fn resolve_waykey_gui_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("waykey-gui");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("waykey-gui")
}

fn launch_waykey_gui(activation_token: Option<String>) {
    let bin = resolve_waykey_gui_binary();
    tokio::spawn(async move {
        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(token) = activation_token {
            cmd.env("XDG_ACTIVATION_TOKEN", token);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                debug!(binary = %bin.display(), "launched waykey-gui from tray");
                let _ = child.wait().await;
            }
            Err(err) => {
                warn!(
                    binary = %bin.display(),
                    error = %err,
                    "failed to launch waykey-gui"
                );
            }
        }
    });
}

fn open_config_file(path: &Path) {
    let target = path.to_path_buf();
    tokio::spawn(async move {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(&target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                debug!(path = %target.display(), "opened config file via xdg-open");
                let _ = child.wait().await;
            }
            Err(err) => {
                warn!(
                    path = %target.display(),
                    error = %err,
                    "failed to open config file with xdg-open"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(icon: &Icon, x: i32, y: i32) -> [u8; 4] {
        let idx = ((y * icon.width + x) * 4) as usize;
        [
            icon.data[idx],
            icon.data[idx + 1],
            icon.data[idx + 2],
            icon.data[idx + 3],
        ]
    }

    #[test]
    fn geometric_icons_have_expected_dimensions_non_empty_pixels_and_transparent_corners() {
        for paused in [false, true] {
            let icons = generate_tray_icons(paused);
            assert_eq!(icons.len(), 2);
            assert_eq!(icons[0].width, 32);
            assert_eq!(icons[0].height, 32);
            assert_eq!(icons[1].width, 64);
            assert_eq!(icons[1].height, 64);

            let (exp_r, exp_g, exp_b) = if paused { COLOR_PAUSED } else { COLOR_ACTIVE };

            for icon in &icons {
                assert_eq!(
                    icon.data.len(),
                    (icon.width * icon.height * 4) as usize,
                    "ARGB32 buffer must be width * height * 4 bytes"
                );

                // All four corners must be completely transparent (alpha = 0).
                for &(cx, cy) in &[
                    (0, 0),
                    (icon.width - 1, 0),
                    (0, icon.height - 1),
                    (icon.width - 1, icon.height - 1),
                ] {
                    let px = pixel_at(icon, cx, cy);
                    assert_eq!(
                        px[0], 0,
                        "corner ({cx}, {cy}) must have alpha = 0 for {}x{} paused={paused}",
                        icon.width, icon.height
                    );
                }

                // Must contain non-empty foreground pixels matching the state's monochrome palette.
                let mut opaque_count = 0usize;
                for chunk in icon.data.as_chunks::<4>().0 {
                    if chunk[0] > 0 {
                        assert_eq!(
                            (chunk[1], chunk[2], chunk[3]),
                            (exp_r, exp_g, exp_b),
                            "non-transparent pixels must match monochrome palette"
                        );
                        if chunk[0] >= 200 {
                            opaque_count += 1;
                        }
                    }
                }
                assert!(
                    opaque_count > (icon.width as usize),
                    "icon {}x{} paused={paused} must render visible geometry (got {opaque_count} opaque pixels)",
                    icon.width,
                    icon.height
                );
            }
        }
    }

    #[test]
    fn active_and_paused_icons_are_visually_distinct() {
        let active = render_tray_icon(32, false);
        let paused = render_tray_icon(32, true);
        assert_ne!(active.data, paused.data);
    }
}
