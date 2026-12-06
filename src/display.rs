//! X11 display and monitor detection (x11rb + RandR).

use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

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
