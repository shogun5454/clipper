//! `clipper autostart on|off|status`: an XDG autostart entry
//! (`~/.config/autostart/clipper.desktop`), started at login by XFCE, LXQt, MATE, KDE,
//! GNOME, and by `dex -a` for plain window managers.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::process::find_in_path;

pub fn desktop_file() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home_dir().join(".config"));
    base.join("autostart").join("clipper.desktop")
}

/// What to put in `Exec=`: plain `clipper` if that is this very binary on $PATH,
/// otherwise the absolute path of the running executable.
fn exec_command() -> Result<String> {
    let me = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("cannot find the path of the clipper binary")?;
    let on_path = find_in_path("clipper").and_then(|p| p.canonicalize().ok());
    Ok(if on_path.as_deref() == Some(me.as_path()) {
        "clipper".into()
    } else {
        quote_exec(&me)
    })
}

/// Quote a path for a desktop-entry Exec key if needed.
fn quote_exec(p: &Path) -> String {
    let s = p.display().to_string();
    if s.chars()
        .any(|c| c.is_whitespace() || "\"'\\$`".contains(c))
    {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
                .replace('`', "\\`")
        )
    } else {
        s
    }
}

pub fn desktop_entry(exec: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Clipper\n\
         Comment=Instant replay: save the last seconds of your screen with a hotkey\n\
         Exec={exec} run\n\
         Icon=media-record\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

pub fn run(action: &str) -> Result<String> {
    let path = desktop_file();
    match action {
        "on" => {
            let exec = exec_command()?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("could not create {}", dir.display()))?;
            }
            std::fs::write(&path, desktop_entry(&exec))
                .with_context(|| format!("could not write {}", path.display()))?;
            let mut msg = format!(
                "Autostart enabled: Clipper will start when you log in.\nWrote {} (runs `{exec} run`).",
                path.display()
            );
            if exec != "clipper" {
                msg.push_str(
                    "\nNote: this points at the binary's current location. If you move or \
                     install clipper elsewhere (e.g. ~/.local/bin), run `clipper autostart on` again.",
                );
            }
            Ok(msg)
        }
        "off" => match std::fs::remove_file(&path) {
            Ok(()) => Ok(format!("Autostart disabled (removed {}).", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok("Autostart was already off.".into())
            }
            Err(e) => Err(e).with_context(|| format!("could not remove {}", path.display())),
        },
        _ => Ok(if path.exists() {
            format!("Autostart is on ({}).", path.display())
        } else {
            "Autostart is off. Enable it with `clipper autostart on`.".into()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_contents() {
        let e = desktop_entry("clipper");
        assert!(e.starts_with("[Desktop Entry]\n"));
        assert!(e.contains("\nExec=clipper run\n"));
        assert!(e.contains("\nType=Application\n"));
    }

    #[test]
    fn exec_quoting() {
        assert_eq!(
            quote_exec(Path::new("/usr/bin/clipper")),
            "/usr/bin/clipper"
        );
        assert_eq!(
            quote_exec(Path::new("/home/a b/clipper")),
            "\"/home/a b/clipper\""
        );
    }
}
