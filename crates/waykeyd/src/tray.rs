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

/// Active state back keycap color (`#3b82f6`).
const COLOR_BACK_ACTIVE: (u8, u8, u8) = (0x3b, 0x82, 0xf6);

/// Paused state muted gray back keycap color (`#6b7280`).
const COLOR_BACK_PAUSED: (u8, u8, u8) = (0x6b, 0x72, 0x80);

/// Front keycap charcoal fill color (`#181b22`).
const COLOR_FRONT_FILL: (u8, u8, u8) = (0x18, 0x1b, 0x22);

/// Front keycap border stroke color (`#cbd5e1`).
const COLOR_FRONT_STROKE: (u8, u8, u8) = (0xcb, 0xd5, 0xe1);

/// Bidirectional swap arrow stroke color (`#f8fafc`).
const COLOR_ARROWS: (u8, u8, u8) = (0xf8, 0xfa, 0xfc);

/// Generate 32x32 and 64x64 ARGB32 dual-keycap tray icons for the requested state.
pub fn generate_tray_icons(paused: bool) -> Vec<Icon> {
    TRAY_ICON_SIZES
        .iter()
        .map(|&size| render_tray_icon(size, paused))
        .collect()
}

/// Render a single `size x size` ARGB32 (`[A, R, G, B]` network byte order) dual-keycap icon
/// matching `packaging/waykey.svg`:
/// - Transparent background (`alpha = 0`)
/// - Back rounded-square keycap: blue (`#3b82f6`) when active, muted gray (`#6b7280`) when paused
/// - Front overlapping charcoal keycap (`#181b22`) with `#cbd5e1` stroke
/// - Crisp `#f8fafc` bidirectional remap arrows inside the front keycap
pub fn render_tray_icon(size: i32, paused: bool) -> Icon {
    let dim = size.max(1) as usize;
    let mut data = vec![0u8; dim * dim * 4];
    let scale = dim as f32 / 64.0;
    let aa = 1.0 / scale;
    let back_color = if paused {
        COLOR_BACK_PAUSED
    } else {
        COLOR_BACK_ACTIVE
    };

    for y in 0..dim {
        let py = (y as f32 + 0.5) / scale;
        for x in 0..dim {
            let px = (x as f32 + 0.5) / scale;

            let mut dst = [0.0f32; 4];

            // 1. Back keycap: rect x=6 y=6 width=32 height=32 rx=7
            let sd_back = sd_rounded_box(px - 22.0, py - 22.0, 16.0, 16.0, 7.0);
            let back_cov = (0.5 - sd_back / aa).clamp(0.0, 1.0);
            dst = composite_over(dst, back_color, back_cov);

            // 2. Front keycap fill: rect x=20 y=20 width=38 height=38 rx=7
            let sd_front = sd_rounded_box(px - 39.0, py - 39.0, 19.0, 19.0, 7.0);
            let front_fill_cov = (0.5 - sd_front / aa).clamp(0.0, 1.0);
            dst = composite_over(dst, COLOR_FRONT_FILL, front_fill_cov);

            // 3. Front keycap stroke: stroke-width=2.5
            let sd_front_stroke = sd_front.abs() - 1.25;
            let front_stroke_cov = (0.5 - sd_front_stroke / aa).clamp(0.0, 1.0);
            dst = composite_over(dst, COLOR_FRONT_STROKE, front_stroke_cov);

            // 4. Bidirectional arrows: stroke-width=3, round caps & joins
            //    Top:    M29 34h19m-5-4.5L48 34l-5 4.5
            //    Bottom: M49 44H30m5-4.5L30 44l5 4.5
            let d_arrows = sd_segment((px, py), (29.0, 34.0), (48.0, 34.0))
                .min(sd_segment((px, py), (43.0, 29.5), (48.0, 34.0)))
                .min(sd_segment((px, py), (48.0, 34.0), (43.0, 38.5)))
                .min(sd_segment((px, py), (49.0, 44.0), (30.0, 44.0)))
                .min(sd_segment((px, py), (35.0, 39.5), (30.0, 44.0)))
                .min(sd_segment((px, py), (30.0, 44.0), (35.0, 48.5)));
            let sd_arrows = d_arrows - 1.5;
            let arrow_cov = (0.5 - sd_arrows / aa).clamp(0.0, 1.0);
            dst = composite_over(dst, COLOR_ARROWS, arrow_cov);

            let alpha_f = dst[3].clamp(0.0, 1.0);
            let alpha = (alpha_f * 255.0).round() as u8;
            if alpha > 0 {
                let r = ((dst[0] / alpha_f).clamp(0.0, 1.0) * 255.0).round() as u8;
                let g = ((dst[1] / alpha_f).clamp(0.0, 1.0) * 255.0).round() as u8;
                let b = ((dst[2] / alpha_f).clamp(0.0, 1.0) * 255.0).round() as u8;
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

/// Porter-Duff source-over compositing in premultiplied RGBA space.
fn composite_over(dst: [f32; 4], rgb: (u8, u8, u8), alpha: f32) -> [f32; 4] {
    if alpha <= 0.0 {
        return dst;
    }
    let inv = 1.0 - alpha;
    [
        (rgb.0 as f32 / 255.0) * alpha + dst[0] * inv,
        (rgb.1 as f32 / 255.0) * alpha + dst[1] * inv,
        (rgb.2 as f32 / 255.0) * alpha + dst[2] * inv,
        alpha + dst[3] * inv,
    ]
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

            let exp_back = if paused {
                COLOR_BACK_PAUSED
            } else {
                COLOR_BACK_ACTIVE
            };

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

                // Sample exposed back keycap (12, 12 in 64x64 space), front charcoal interior (25, 25),
                // and arrow shaft (39, 34).
                let back_px = pixel_at(icon, (12 * icon.width) / 64, (12 * icon.height) / 64);
                assert_eq!(
                    back_px,
                    [255, exp_back.0, exp_back.1, exp_back.2],
                    "exposed back keycap must match state color for {}x{} paused={paused}",
                    icon.width,
                    icon.height
                );

                let front_px = pixel_at(icon, (25 * icon.width) / 64, (25 * icon.height) / 64);
                assert_eq!(
                    front_px,
                    [
                        255,
                        COLOR_FRONT_FILL.0,
                        COLOR_FRONT_FILL.1,
                        COLOR_FRONT_FILL.2
                    ],
                    "front keycap interior must be charcoal for {}x{} paused={paused}",
                    icon.width,
                    icon.height
                );

                let arrow_px = pixel_at(icon, (39 * icon.width) / 64, (34 * icon.height) / 64);
                assert_eq!(
                    arrow_px[0], 255,
                    "arrow shaft must be fully opaque for {}x{} paused={paused}",
                    icon.width, icon.height
                );
                assert!(
                    arrow_px[1] >= 180 && arrow_px[2] >= 180 && arrow_px[3] >= 180,
                    "arrow shaft must be bright light foreground for {}x{} paused={paused}, got {:?}",
                    icon.width,
                    icon.height,
                    arrow_px
                );
                if icon.width == 64 {
                    assert_eq!(
                        arrow_px,
                        [255, COLOR_ARROWS.0, COLOR_ARROWS.1, COLOR_ARROWS.2],
                        "arrow shaft at 64x64 must match #f8fafc"
                    );
                }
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
