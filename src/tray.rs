//! System tray icon (StatusNotifierItem via ksni). Optional: if there is no session bus,
//! Clipper runs without it. If no tray host is running yet (e.g. Clipper autostarts before
//! the panel), the icon appears as soon as one shows up.
//!
//! The tray only forwards menu clicks as [`Action`]s; the daemon does the work.

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, OfflineReason, Status, ToolTip};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Save,
    OpenFolder,
    EditConfig,
    Quit,
}

/// What the icon and menu show. The daemon pushes updates with [`TrayHandle::set`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// Recording and ready to save (red dot); otherwise grey.
    pub recording: bool,
    /// One line: "Recording · 30 s ready", "Starting…", "Recording is down: …".
    pub status: String,
    /// "Super+F10", or None if the hotkey isn't active.
    pub hotkey: Option<String>,
}

struct ClipperTray {
    view: View,
    on_action: Box<dyn Fn(Action) + Send>,
}

impl ksni::Tray for ClipperTray {
    // User decision: a left click opens the menu too (no accidental saves).
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "clipper".into()
    }

    fn title(&self) -> String {
        "Clipper".into()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let rgb = if self.view.recording { RED } else { GREY };
        [16, 22, 24, 32, 48]
            .into_iter()
            .map(|size| dot_icon(size, rgb))
            .collect()
    }

    fn tool_tip(&self) -> ToolTip {
        let mut desc = self.view.status.clone();
        if let Some(hk) = &self.view.hotkey {
            desc.push_str(&format!("\n{hk} saves a clip"));
        }
        ToolTip {
            title: "Clipper".into(),
            description: desc,
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: String, enabled: bool, icon: &str, action: Action| -> MenuItem<Self> {
            StandardItem {
                label,
                enabled,
                icon_name: icon.into(),
                activate: Box::new(move |t: &mut Self| (t.on_action)(action)),
                ..Default::default()
            }
            .into()
        };
        let save_label = match &self.view.hotkey {
            Some(hk) => format!("Save clip ({hk})"),
            None => "Save clip".into(),
        };
        vec![
            // Status line (disabled = not clickable, shown greyed out).
            StandardItem {
                label: menu_text(&self.view.status),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item(
                menu_text(&save_label),
                self.view.recording,
                "media-record",
                Action::Save,
            ),
            item(
                "Open clips folder".into(),
                true,
                "folder-videos",
                Action::OpenFolder,
            ),
            item(
                "Edit config".into(),
                true,
                "document-edit",
                Action::EditConfig,
            ),
            MenuItem::Separator,
            item(
                "Quit Clipper".into(),
                true,
                "application-exit",
                Action::Quit,
            ),
        ]
    }

    fn watcher_online(&self) {
        log::debug!("tray: system tray found, icon shown");
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        // Keep the service: the icon reappears when a tray host (re)starts.
        log::info!(
            "tray: no system tray right now ({reason:?}); the icon will appear when one starts \
             (run `clipper doctor` if it never does)"
        );
        true
    }
}

/// Menu labels treat `_` as an access-key marker; double it to show it literally.
fn menu_text(s: &str) -> String {
    s.replace('_', "__")
}

pub struct TrayHandle {
    handle: Handle<ClipperTray>,
    last: View,
}

impl TrayHandle {
    /// Update the icon/menu (no D-Bus traffic if nothing changed).
    pub fn set(&mut self, view: View) {
        if view != self.last {
            self.last = view.clone();
            self.handle.update(|t| t.view = view);
        }
    }

    /// Remove the icon. Waits (≤1 s) so a reply to the panel's last menu click (e.g.
    /// "Quit") is sent before the process exits.
    pub fn shutdown(self) {
        let awaiter = self.handle.shutdown();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            awaiter.wait();
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(std::time::Duration::from_secs(1));
    }
}

pub fn start(
    view: View,
    on_action: impl Fn(Action) + Send + 'static,
) -> anyhow::Result<TrayHandle> {
    let tray = ClipperTray {
        view: view.clone(),
        on_action: Box::new(on_action),
    };
    let handle = tray
        // Don't fail if the panel isn't up yet (autostart races); wait for it instead.
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot create the tray icon: {e}"))?;
    Ok(TrayHandle { handle, last: view })
}

// ------------------------------------------------------------------------- icon

const RED: [u8; 3] = [0xe5, 0x2b, 0x2b];
const GREY: [u8; 3] = [0x8a, 0x8a, 0x8a];

/// A filled, anti-aliased circle with a thin darker rim, ARGB32 big-endian.
pub fn dot_icon(size: i32, [r, g, b]: [u8; 3]) -> Icon {
    let n = size.max(1) as usize;
    let c = n as f64 / 2.0;
    let radius = n as f64 * 0.36;
    let rim = (n as f64 / 16.0).max(1.0);
    let mut data = Vec::with_capacity(n * n * 4);
    for y in 0..n {
        for x in 0..n {
            // 4x4 supersampling for smooth edges.
            let (mut cover, mut inner) = (0u32, 0u32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f64 + (sx as f64 + 0.5) / 4.0 - c;
                    let py = y as f64 + (sy as f64 + 0.5) / 4.0 - c;
                    let d = (px * px + py * py).sqrt();
                    if d <= radius {
                        cover += 1;
                        if d <= radius - rim {
                            inner += 1;
                        }
                    }
                }
            }
            let alpha = (cover * 255 / 16) as u8;
            // Rim pixels are 30% darker.
            let shade = |v: u8| {
                let rim_part = f64::from(cover - inner) / f64::from(cover.max(1));
                (f64::from(v) * (1.0 - 0.3 * rim_part)) as u8
            };
            data.extend_from_slice(&[alpha, shade(r), shade(g), shade(b)]);
        }
    }
    Icon {
        width: size,
        height: size,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_is_round_and_sized() {
        let icon = dot_icon(22, RED);
        assert_eq!(icon.data.len(), 22 * 22 * 4);
        let px = |x: usize, y: usize| &icon.data[(y * 22 + x) * 4..(y * 22 + x) * 4 + 4];
        assert_eq!(px(0, 0)[0], 0, "corners transparent");
        assert_eq!(
            px(11, 11),
            &[255, RED[0], RED[1], RED[2]],
            "centre opaque red"
        );
        // Symmetric.
        assert_eq!(px(3, 11), px(18, 11));
        assert_eq!(px(11, 3), px(11, 18));
    }

    #[test]
    fn menu_text_escapes_underscores() {
        assert_eq!(menu_text("clip_2026"), "clip__2026");
    }
}
