//! Well-known file locations. Everything here is derived from the environment at runtime.

use std::path::PathBuf;

/// Numeric user id of this process, without needing libc: /proc/self is owned by us.
pub fn uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand a leading `~` or `~/` to `$HOME`.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        home_dir()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(path)
    }
}

/// `$XDG_CONFIG_HOME/clipper/clipper.toml`, defaulting to `~/.config/clipper/clipper.toml`.
pub fn config_file() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("clipper").join("clipper.toml")
}

/// `$XDG_RUNTIME_DIR` if it is set and exists (normally a per-user tmpfs).
fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// Where the replay-buffer segments live: RAM-backed, never the SSD.
pub fn buffer_dir() -> PathBuf {
    match runtime_dir() {
        Some(dir) => dir.join("clipper"),
        None => PathBuf::from(format!("/dev/shm/clipper-{}", uid())),
    }
}

/// Single-instance lock file (flock'd by the running daemon).
pub fn lock_file() -> PathBuf {
    match runtime_dir() {
        Some(dir) => dir.join("clipper.lock"),
        None => PathBuf::from(format!("/tmp/clipper-{}.lock", uid())),
    }
}

/// The daemon's control socket.
#[allow(dead_code)] // used from milestone 2 (IPC)
pub fn socket_path() -> PathBuf {
    match runtime_dir() {
        Some(dir) => dir.join("clipper.sock"),
        None => PathBuf::from(format!("/tmp/clipper-{}.sock", uid())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expansion() {
        let home = home_dir();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/Videos/Clips"), home.join("Videos/Clips"));
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde("~other/x"), PathBuf::from("~other/x"));
    }
}
