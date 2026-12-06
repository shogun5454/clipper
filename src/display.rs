//! X11 display and monitor detection (x11rb + RandR).

use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone)]
pub struct DisplayInfo {
    /// Value of $DISPLAY, e.g. ":0.0".
    pub display: String,
    pub root_width: u32,
    pub root_height: u32,
    pub monitors: Vec<Monitor>,
}

impl DisplayInfo {
    /// The area to record: the primary monitor, else the first one, else the whole root
    /// window. Width/height are rounded down to even numbers (H.264 requirement).
    pub fn capture_area(&self) -> Monitor {
        let m = self
            .monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.monitors.first())
            .cloned()
            .unwrap_or_else(|| Monitor {
                name: "screen".into(),
                x: 0,
                y: 0,
                width: self.root_width,
                height: self.root_height,
                primary: true,
            });
        Monitor {
            width: m.width & !1,
            height: m.height & !1,
            ..m
        }
    }

    /// x11grab input string, e.g. ":0.0+1920,0".
    pub fn x11grab_input(&self, area: &Monitor) -> String {
        format!("{}+{},{}", self.display, area.x, area.y)
    }
}

pub fn query() -> Result<DisplayInfo> {
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.is_empty())
        .context("DISPLAY is not set (Clipper must run inside your X session)")?;
    let (conn, screen_num) = x11rb::connect(Some(&display))
        .with_context(|| format!("cannot connect to X display {display}"))?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .context("X server reported no screens")?;
    let root = screen.root;
    let mut info = DisplayInfo {
        display,
        root_width: screen.width_in_pixels.into(),
        root_height: screen.height_in_pixels.into(),
        monitors: Vec::new(),
    };

    // RandR is optional: without it we fall back to the root window size.
    if let Ok(cookie) = conn.randr_get_monitors(root, true) {
        if let Ok(reply) = cookie.reply() {
            for m in reply.monitors {
                let name = conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .unwrap_or_else(|| "monitor".into());
                info.monitors.push(Monitor {
                    name,
                    x: m.x.into(),
                    y: m.y.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                    primary: m.primary,
                });
            }
        }
    }
    Ok(info)
}

/// Reads the title of the focused window (for clip names).
pub struct ActiveWindow {
    conn: RustConnection,
    root: Window,
    net_active_window: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
}

impl ActiveWindow {
    pub fn connect() -> Result<ActiveWindow> {
        let (conn, screen) = x11rb::connect(None).context("cannot connect to the X display")?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .context("X server reported no screens")?
            .root;
        let atom =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        Ok(ActiveWindow {
            net_active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            net_wm_name: atom(b"_NET_WM_NAME")?,
            utf8_string: atom(b"UTF8_STRING")?,
            conn,
            root,
        })
    }

    /// The focused window's title (EWMH `_NET_WM_NAME`, else ICCCM `WM_NAME`).
    pub fn title(&self) -> Option<String> {
        let window = self
            .conn
            .get_property(
                false,
                self.root,
                self.net_active_window,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|w| *w != 0)?;
        let read = |prop: Atom, ty: Atom| -> Option<String> {
            let r = self
                .conn
                .get_property(false, window, prop, ty, 0, 256)
                .ok()?
                .reply()
                .ok()?;
            (!r.value.is_empty()).then(|| String::from_utf8_lossy(&r.value).into_owned())
        };
        read(self.net_wm_name, self.utf8_string)
            .or_else(|| read(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
    }
}

/// Browser names appended to page titles; they add nothing to a clip name.
const BROWSER_SUFFIXES: &[&str] = &[
    "Mozilla Firefox",
    "Firefox",
    "LibreWolf",
    "Google Chrome",
    "Chromium",
    "Brave",
    "Vivaldi",
    "Opera",
];

/// Drop unread counters like "(3) " in front and " — Mozilla Firefox" at the end.
fn strip_title_noise(title: &str) -> &str {
    let mut t = title.trim();
    if let Some(rest) = t.strip_prefix('(') {
        if let Some((n, after)) = rest.split_once(')') {
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '+') {
                t = after.trim_start();
            }
        }
    }
    for b in BROWSER_SUFFIXES {
        for sep in [" — ", " - ", " – "] {
            if let Some(rest) = t.strip_suffix(b).and_then(|r| r.strip_suffix(sep)) {
                return rest.trim_end();
            }
        }
    }
    t
}

/// Make a window title safe for a file name: `[A-Za-z0-9.-]` kept, everything else becomes
/// `_` (runs collapsed), trimmed, at most `max` characters. None if nothing is left.
pub fn sanitize_title(title: &str, max: usize) -> Option<String> {
    let title = strip_title_noise(title);
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            out.push(c);
        } else if c == '-' {
            // "A - B" → "A-B" rather than "A_-_B".
            if out.ends_with('_') {
                out.pop();
            }
            out.push('-');
        } else if !out.ends_with('_') && !out.ends_with('-') {
            out.push('_');
        }
    }
    let trim = |s: &str| {
        s.trim_matches(|c| c == '_' || c == '.' || c == '-')
            .to_string()
    };
    let mut out = trim(&out);
    if out.len() > max {
        out.truncate(max); // ASCII only, so this is a char boundary
        out = trim(&out);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, x: i32, w: u32, primary: bool) -> Monitor {
        Monitor {
            name: name.into(),
            x,
            y: 0,
            width: w,
            height: 1080,
            primary,
        }
    }

    #[test]
    fn title_sanitizing() {
        assert_eq!(
            sanitize_title("Counter-Strike 2", 40).as_deref(),
            Some("Counter-Strike_2")
        );
        assert_eq!(
            sanitize_title("  ~/clipper: cargo build — xfce4-terminal ", 40).as_deref(),
            Some("clipper_cargo_build_xfce4-terminal")
        );
        assert_eq!(
            sanitize_title("../../etc/passwd", 40).as_deref(),
            Some("etc_passwd")
        );
        assert_eq!(sanitize_title("日本語", 40), None);
        assert_eq!(sanitize_title("", 40), None);
        let long = sanitize_title(&"Very Long Window Title ".repeat(5), 40).unwrap();
        assert!(long.len() <= 40 && !long.ends_with('_'), "{long}");
        assert_eq!(sanitize_title("A B", 1).as_deref(), Some("A"));
        assert_eq!(
            sanitize_title("(1) Some Video - YouTube — Mozilla Firefox", 40).as_deref(),
            Some("Some_Video-YouTube")
        );
        assert_eq!(
            sanitize_title("(12+) Discord | #general - Chromium", 40).as_deref(),
            Some("Discord_general")
        );
        assert_eq!(sanitize_title("Firefox", 40).as_deref(), Some("Firefox"));
        assert_eq!(
            sanitize_title("(beta) Game", 40).as_deref(),
            Some("beta_Game")
        );
    }

    #[test]
    fn picks_primary_then_first_then_root() {
        let mut d = DisplayInfo {
            display: ":0".into(),
            root_width: 3841,
            root_height: 1080,
            monitors: vec![mon("A", 0, 1920, false), mon("B", 1920, 1921, true)],
        };
        let a = d.capture_area();
        assert_eq!((a.name.as_str(), a.x, a.width), ("B", 1920, 1920));
        assert_eq!(d.x11grab_input(&a), ":0+1920,0");

        d.monitors[1].primary = false;
        assert_eq!(d.capture_area().name, "A");

        d.monitors.clear();
        let r = d.capture_area();
        assert_eq!((r.width, r.height), (3840, 1080));
    }
}
