//! `~/.config/clipper/clipper.toml`: parsing, defaults and validation.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::encoder::{EncoderPref, VideoParams};
use crate::paths;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub buffer_seconds: u32,
    pub fps: Fps,
    pub bitrate: String,
    pub encoder: EncoderPref,
    pub nvenc_lookahead: u32,
    pub nvenc_bframes: u32,
    pub resolution: String,
    pub hotkey: String,
    pub output_dir: String,
    pub audio_desktop: String,
    pub audio_mic: String,
    pub mic_volume: f64,
    pub notify: bool,
    pub sound: bool,
    pub tray: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            buffer_seconds: 30,
            fps: Fps::Fixed(60),
            bitrate: "auto".into(),
            encoder: EncoderPref::Auto,
            nvenc_lookahead: 0,
            nvenc_bframes: 2,
            resolution: "auto".into(),
            hotkey: "Super+F10".into(),
            output_dir: "~/Videos/Clips".into(),
            audio_desktop: "auto".into(),
            audio_mic: "auto".into(),
            mic_volume: 1.0,
            notify: true,
            sound: true,
            tray: true,
        }
    }
}

/// Written to the config path on first run. Must stay in sync with `Config::default()`
/// (a unit test enforces it).
pub const DEFAULT_TOML: &str = r#"# Clipper configuration. Lines starting with # are comments.
# A running Clipper applies changes as soon as you save this file (if something is
# wrong, a notification names the setting and the old settings stay in use).
# `clipper doctor` checks everything.

# How many seconds a saved clip covers. Clips are cut on 1-second keyframes, so a
# 30-second buffer gives 30-31 second clips. RAM use is about bitrate x seconds.
buffer_seconds = 30

# Frames per second to record: a number (30, 60, 120, 144...) or "auto" to match the
# refresh rate of the recorded monitor (falls back to 60 if it can't be read).
fps = 60

# Video bitrate (constant). "auto" = 20 Mbit/s at 1080p60, scaled to the recording size
# and frame rate (about 39M at 1080p144, 12M at 1080p30). Or a fixed value like "12M".
# At 20M a 30 s clip is about 75 MB, and the buffer uses ~90 MB of RAM.
bitrate = "auto"

# Video encoder: "auto" picks the first that works: nvenc (NVIDIA), vaapi (AMD/Intel),
# x264 (CPU, slowest). Forcing one that doesn't work on this PC falls back to auto.
encoder = "auto"

# NVIDIA only: rate-control lookahead in frames (0-32). Slightly better quality,
# but uses GPU time that games may want. 0 = off.
nvenc_lookahead = 0

# NVIDIA only: B-frames (0-4). They improve quality on motion (2 gives about +2 dB) but
# each one costs ~57 MB more RAM inside ffmpeg. 0 = lightest.
nvenc_bframes = 2

# Recording size: "auto" = the monitor's native resolution, or e.g. "1280x720" to scale
# down (the scaling costs some CPU).
resolution = "auto"

# Global hotkey that saves a clip. Modifiers: Ctrl, Shift, Alt, Super.
hotkey = "Super+F10"

# Where clips are saved. ~ means your home folder.
output_dir = "~/Videos/Clips"

# Desktop audio: "auto" = whatever your default output is playing, "none" to disable,
# or a PulseAudio/PipeWire source name from `pactl list short sources`.
audio_desktop = "auto"

# Microphone: "auto" = your default input, "none" to disable, or a source name.
audio_mic = "auto"

# Microphone loudness in the mix (1.0 = unchanged, 0.5 = half, 2.0 = double).
mic_volume = 1.0

# Show a desktop notification when a clip is saved or something goes wrong.
notify = true

# Play a short sound when a clip is saved.
sound = true

# Show a tray icon (needs a StatusNotifierItem tray; see `clipper doctor`).
tray = true
"#;

/// Create the config file with commented defaults if it doesn't exist.
/// Returns the path if it was just created.
pub fn ensure_exists() -> Result<Option<PathBuf>> {
    let path = paths::config_file();
    if path.exists() {
        return Ok(None);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    std::fs::write(&path, DEFAULT_TOML)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(Some(path))
}

/// `resolution` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Auto,
    Fixed { width: u32, height: u32 },
}

/// How the config was obtained, for `doctor`/logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    /// No file yet: built-in defaults are in use.
    Defaults(PathBuf),
}

impl Config {
    /// Parse and validate TOML text. Errors name the offending key.
    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load from the standard location; a missing file means defaults.
    pub fn load() -> Result<(Config, Source)> {
        Self::load_from(&paths::config_file())
    }

    pub fn load_from(path: &Path) -> Result<(Config, Source)> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let cfg = Config::parse(&text)
                    .with_context(|| format!("invalid config file {}", path.display()))?;
                Ok((cfg, Source::File(path.to_path_buf())))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok((Config::default(), Source::Defaults(path.to_path_buf())))
            }
            Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// Every problem in the config, each naming its key. Empty = valid.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !(5..=600).contains(&self.buffer_seconds) {
            p.push(format!(
                "`buffer_seconds` must be between 5 and 600 (got {})",
                self.buffer_seconds
            ));
        }
        if let Fps::Fixed(n) = self.fps {
            if !(1..=FPS_MAX).contains(&n) {
                p.push(format!(
                    "`fps` must be \"auto\" or between 1 and {FPS_MAX} (got {n})"
                ));
            }
        }
        match self.fixed_bitrate() {
            Err(e) => p.push(format!("`bitrate` = {:?} is not valid: {e}", self.bitrate)),
            Ok(Some(bps)) if !(500_000..=200_000_000).contains(&bps) => p.push(format!(
                "`bitrate` must be \"auto\" or between 500k and 200M (got {:?})",
                self.bitrate
            )),
            Ok(_) => {}
        }
        if self.nvenc_lookahead > 32 {
            p.push(format!(
                "`nvenc_lookahead` must be between 0 and 32 frames (got {})",
                self.nvenc_lookahead
            ));
        }
        if self.nvenc_bframes > 4 {
            p.push(format!(
                "`nvenc_bframes` must be between 0 and 4 (got {})",
                self.nvenc_bframes
            ));
        }
        if let Err(e) = parse_resolution(&self.resolution) {
            p.push(format!(
                "`resolution` = {:?} is not valid: {e:#}",
                self.resolution
            ));
        }
        if !(0.0..=4.0).contains(&self.mic_volume) {
            p.push(format!(
                "`mic_volume` must be between 0.0 and 4.0 (got {})",
                self.mic_volume
            ));
        }
        if let Err(e) = crate::hotkey::parse(&self.hotkey) {
            p.push(format!("`hotkey`: {e}"));
        }
        if self.output_dir.trim().is_empty() {
            p.push("`output_dir` must not be empty".into());
        }
        if self.audio_desktop.trim().is_empty() {
            p.push("`audio_desktop` must be \"auto\", \"none\" or a source name".into());
        }
        if self.audio_mic.trim().is_empty() {
            p.push("`audio_mic` must be \"auto\", \"none\" or a source name".into());
        }
        p
    }

    pub fn validate(&self) -> Result<()> {
        let p = self.problems();
        match p.len() {
            0 => Ok(()),
            1 => bail!("{}", p[0]),
            n => bail!("{n} problems: {}", p.join("; ")),
        }
    }

    /// `bitrate`: Ok(None) for "auto", Ok(Some(bps)) for a fixed value.
    pub fn fixed_bitrate(&self) -> Result<Option<u64>> {
        if self.bitrate.trim().eq_ignore_ascii_case("auto") {
            Ok(None)
        } else {
            parse_bitrate(&self.bitrate).map(Some)
        }
    }

    /// The frame rate to record at. `detected_hz` is the recorded monitor's refresh rate
    /// (None if unknown). Returns (fps, note to log if "auto" couldn't be honoured).
    pub fn resolve_fps(&self, detected_hz: Option<f64>) -> (u32, Option<String>) {
        match self.fps {
            Fps::Fixed(n) => (n, None),
            Fps::Auto => match detected_hz {
                Some(hz) if hz >= 1.0 => (fps_from_refresh(hz), None),
                _ => (
                    FPS_FALLBACK,
                    Some(format!(
                        "fps = \"auto\": couldn't read the monitor's refresh rate; using {FPS_FALLBACK}"
                    )),
                ),
            },
        }
    }

    /// Encoder settings for a recording of `width`x`height` at `fps`.
    pub fn video_params(&self, width: u32, height: u32, fps: u32) -> VideoParams {
        let bitrate_bps = match self.fixed_bitrate() {
            Ok(Some(b)) => b,
            _ => auto_bitrate(width, height, fps),
        };
        VideoParams {
            fps,
            bitrate_bps,
            nvenc_lookahead: self.nvenc_lookahead,
            nvenc_bframes: self.nvenc_bframes,
        }
    }

    pub fn resolution(&self) -> Resolution {
        parse_resolution(&self.resolution).unwrap_or(Resolution::Auto)
    }

    pub fn output_dir(&self) -> PathBuf {
        paths::expand_tilde(self.output_dir.trim())
    }
}

/// One-line TOML error that always shows the offending line (and so the key), e.g.
/// "line 1 (`fps = "sixty"`): invalid type: string "sixty", expected u32".
fn toml_error(text: &str, e: &toml::de::Error) -> anyhow::Error {
    let raw = e.message().trim().replace('\n', " ");
    let msg = did_you_mean(&raw).unwrap_or(raw);
    let Some(span) = e.span() else {
        return anyhow::anyhow!("{msg}");
    };
    let start = span.start.min(text.len());
    let line_no = text[..start].matches('\n').count() + 1;
    let line = text.lines().nth(line_no - 1).unwrap_or("").trim();
    if line.is_empty() || line.chars().count() > 80 {
        anyhow::anyhow!("line {line_no}: {msg}")
    } else {
        anyhow::anyhow!("line {line_no} (`{line}`): {msg}")
    }
}

/// Highest `fps` accepted.
pub const FPS_MAX: u32 = 240;
/// Used when `fps = "auto"` can't read the refresh rate.
pub const FPS_FALLBACK: u32 = 60;

/// `fps` setting: "auto" (monitor refresh rate) or a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fps {
    Auto,
    Fixed(u32),
}

impl<'de> Deserialize<'de> for Fps {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Fps, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(i64),
            Float(#[allow(dead_code)] f64),
            Text(String),
        }
        let bad =
            || serde::de::Error::custom("`fps` must be \"auto\" or a whole number like 60 or 144");
        match Raw::deserialize(d).map_err(|_| bad())? {
            Raw::Int(n) => u32::try_from(n).map(Fps::Fixed).map_err(|_| bad()),
            Raw::Float(_) => Err(bad()),
            Raw::Text(t) if t.trim().eq_ignore_ascii_case("auto") => Ok(Fps::Auto),
            Raw::Text(t) => t.trim().parse().map(Fps::Fixed).map_err(|_| bad()),
        }
    }
}

impl std::fmt::Display for Fps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fps::Auto => write!(f, "auto"),
            Fps::Fixed(n) => write!(f, "{n}"),
        }
    }
}

/// A monitor refresh rate → recording fps: 59.94 → 60, 143.98 → 144, capped at FPS_MAX.
pub fn fps_from_refresh(hz: f64) -> u32 {
    (hz.round() as u32).clamp(1, FPS_MAX)
}

/// `bitrate = "auto"`: 20 Mbit/s at 1080p60, proportional to the pixel count and to
/// fps^0.75 (more frames per second → each frame differs less from the last, so bits per
/// frame can drop). Rounded to 0.1 Mbit/s, kept within 1..=200 Mbit/s.
pub fn auto_bitrate(width: u32, height: u32, fps: u32) -> u64 {
    const BASE_BPS: f64 = 20_000_000.0;
    let pixels = f64::from(width) * f64::from(height) / (1920.0 * 1080.0);
    let rate = (f64::from(fps.max(1)) / 60.0).powf(0.75);
    let bps = (BASE_BPS * pixels * rate / 100_000.0).round() * 100_000.0;
    (bps as u64).clamp(1_000_000, 200_000_000)
}

/// Settings whose change needs a new encoder setup (and a recording restart).
pub const VIDEO_KEYS: &[&str] = &[
    "buffer_seconds",
    "fps",
    "bitrate",
    "encoder",
    "nvenc_lookahead",
    "nvenc_bframes",
    "resolution",
];
/// Settings whose change needs a recording restart (audio is re-resolved on every start).
pub const AUDIO_KEYS: &[&str] = &["audio_desktop", "audio_mic"];
/// Mic settings the audio relay applies while recording (no restart). In test mode
/// (`--test-source`) the mic volume is part of ffmpeg's command, so it restarts there.
pub const LIVE_MIC_KEYS: &[&str] = &["mic_volume"];

/// Names of the settings that differ between `a` and `b`, in file order.
pub fn changed_keys(a: &Config, b: &Config) -> Vec<&'static str> {
    let mut out = Vec::new();
    macro_rules! cmp {
        ($($f:ident),*) => { $( if a.$f != b.$f { out.push(stringify!($f)); } )* };
    }
    cmp!(
        buffer_seconds,
        fps,
        bitrate,
        encoder,
        nvenc_lookahead,
        nvenc_bframes,
        resolution,
        hotkey,
        output_dir,
        audio_desktop,
        audio_mic,
        mic_volume,
        notify,
        sound,
        tray
    );
    out
}

/// Identifies one version of the config file (None = no file), to notice edits.
pub type Stamp = Option<(std::time::SystemTime, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Turn serde's "unknown field `bitrat`, expected one of `a`, `b`, ..." (and the same for
/// enum variants) into "unknown setting `bitrat` (did you mean `bitrate`?)".
fn did_you_mean(msg: &str) -> Option<String> {
    let (what, rest) = if let Some(r) = msg.strip_prefix("unknown field `") {
        ("setting", r)
    } else {
        ("value", msg.strip_prefix("unknown variant `")?)
    };
    let (bad, rest) = rest.split_once('`')?;
    let options: Vec<&str> = rest.split('`').skip(1).step_by(2).collect();
    let (best, dist) = options
        .iter()
        .map(|o| (*o, edit_distance(&bad.to_ascii_lowercase(), o)))
        .min_by_key(|(_, d)| *d)?;
    let mut out = format!("unknown {what} `{bad}`");
    if dist <= (bad.len() / 3).max(2) {
        out.push_str(&format!(" (did you mean `{best}`?)"));
    } else if what == "value" {
        out.push_str(&format!(" (use one of: {})", options.join(", ")));
    } else {
        out.push_str(" (valid settings are listed in the default config; see the README)");
    }
    Some(out)
}

/// Levenshtein distance (small strings only).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Parse "20M", "12000k", "8000000" (also "20Mbps", case-insensitive) into bits/s.
pub fn parse_bitrate(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_lowercase();
    let t = t.strip_suffix("bps").unwrap_or(&t);
    let (num, mult) = match t.chars().last() {
        Some('k') => (&t[..t.len() - 1], 1_000.0),
        Some('m') => (&t[..t.len() - 1], 1_000_000.0),
        _ => (t, 1.0),
    };
    let n: f64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("expected something like \"20M\" or \"12000k\""))?;
    if !n.is_finite() || n <= 0.0 {
        bail!("bitrate must be positive");
    }
    Ok((n * mult).round() as u64)
}

pub fn parse_resolution(s: &str) -> Result<Resolution> {
    let t = s.trim().to_ascii_lowercase();
    if t == "auto" {
        return Ok(Resolution::Auto);
    }
    let (w, h) = t
        .split_once('x')
        .ok_or_else(|| anyhow::anyhow!("expected \"auto\" or WIDTHxHEIGHT like \"1920x1080\""))?;
    let width: u32 = w.trim().parse().context("width is not a number")?;
    let height: u32 = h.trim().parse().context("height is not a number")?;
    if !(16..=16384).contains(&width) || !(16..=16384).contains(&height) {
        bail!("{width}x{height} is out of range");
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("width and height must be even for H.264 ({width}x{height})");
    }
    Ok(Resolution::Fixed { width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_matches_defaults() {
        assert_eq!(Config::parse(DEFAULT_TOML).unwrap(), Config::default());
        // Every field is documented in the default file.
        for key in [
            "buffer_seconds",
            "fps",
            "bitrate",
            "encoder",
            "nvenc_lookahead",
            "nvenc_bframes",
            "resolution",
            "hotkey",
            "output_dir",
            "audio_desktop",
            "audio_mic",
            "mic_volume",
            "notify",
            "sound",
            "tray",
        ] {
            assert!(DEFAULT_TOML.contains(&format!("\n{key} = ")), "{key}");
        }
    }

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn full_file_parses() {
        let cfg = Config::parse(
            r#"
            buffer_seconds = 45
            fps = 30
            bitrate = "12M"
            encoder = "vaapi"
            resolution = "1280x720"
            hotkey = "Ctrl+Shift+F10"
            output_dir = "~/clips"
            audio_desktop = "foo.monitor"
            audio_mic = "none"
            mic_volume = 0.5
            notify = false
            sound = false
            tray = false
            "#,
        )
        .unwrap();
        assert_eq!(cfg.buffer_seconds, 45);
        assert_eq!(cfg.encoder, EncoderPref::Vaapi);
        assert_eq!(cfg.fixed_bitrate().unwrap(), Some(12_000_000));
        // A fixed bitrate is an override: it doesn't scale.
        assert_eq!(cfg.video_params(1920, 1080, 144).bitrate_bps, 12_000_000);
        assert_eq!(
            cfg.resolution(),
            Resolution::Fixed {
                width: 1280,
                height: 720
            }
        );
        assert_eq!(cfg.output_dir(), paths::home_dir().join("clips"));
        assert!(!cfg.tray);
    }

    #[test]
    fn typos_get_suggestions() {
        let err = Config::parse("bitrat = \"20M\"").unwrap_err().to_string();
        assert!(
            err.contains("unknown setting `bitrat` (did you mean `bitrate`?)"),
            "{err}"
        );
        let err = Config::parse("encoder = \"nvec\"").unwrap_err().to_string();
        assert!(err.contains("(did you mean `nvenc`?)"), "{err}");
        let err = Config::parse("encoder = \"quicksync\"")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("use one of: auto, nvenc, vaapi, x264"),
            "{err}"
        );
        let err = Config::parse("colour = \"red\"").unwrap_err().to_string();
        assert!(!err.contains("did you mean"), "{err}");
        assert!(!err.contains("expected one of"), "{err}");
    }

    #[test]
    fn all_problems_are_reported() {
        let err = Config::parse("fps = 0\nmic_volume = 9.0").unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("2 problems"), "{err}");
        assert!(
            err.contains("`fps`") && err.contains("`mic_volume`"),
            "{err}"
        );
    }

    #[test]
    fn changed_keys_and_groups() {
        let a = Config::default();
        let b = Config {
            fps: Fps::Fixed(30),
            hotkey: "Super+F9".into(),
            mic_volume: 0.5,
            ..Config::default()
        };
        assert_eq!(changed_keys(&a, &b), vec!["fps", "hotkey", "mic_volume"]);
        assert!(changed_keys(&a, &a).is_empty());
        assert!(VIDEO_KEYS.contains(&"fps") && LIVE_MIC_KEYS.contains(&"mic_volume"));
        // Every key is in exactly one place: video, audio, or applied without restart.
        let all = changed_keys(
            &a,
            &Config {
                buffer_seconds: 31,
                fps: Fps::Auto,
                bitrate: "1M".into(),
                encoder: EncoderPref::X264,
                nvenc_lookahead: 1,
                nvenc_bframes: 0,
                resolution: "2x2".into(),
                hotkey: "F1".into(),
                output_dir: "/x".into(),
                audio_desktop: "none".into(),
                audio_mic: "none".into(),
                mic_volume: 2.0,
                notify: false,
                sound: false,
                tray: false,
            },
        );
        assert_eq!(all.len(), 15);
    }

    #[test]
    fn fps_setting_forms() {
        let fps = |t: &str| Config::parse(t).map(|c| c.fps);
        assert_eq!(fps("").unwrap(), Fps::Fixed(60), "default unchanged");
        assert_eq!(fps("fps = 144").unwrap(), Fps::Fixed(144));
        assert_eq!(fps("fps = \"auto\"").unwrap(), Fps::Auto);
        assert_eq!(fps("fps = \"AUTO\"").unwrap(), Fps::Auto);
        assert_eq!(fps("fps = \"120\"").unwrap(), Fps::Fixed(120));
        for bad in [
            "fps = 0",
            "fps = 241",
            "fps = -5",
            "fps = 59.94",
            "fps = \"fast\"",
            "fps = true",
        ] {
            let err = format!("{:#}", fps(bad).unwrap_err());
            assert!(err.contains("fps"), "{bad}: {err}");
        }
    }

    #[test]
    fn fps_resolution() {
        let auto = Config {
            fps: Fps::Auto,
            ..Config::default()
        };
        assert_eq!(auto.resolve_fps(Some(143.98)), (144, None));
        assert_eq!(auto.resolve_fps(Some(59.94)), (60, None));
        assert_eq!(auto.resolve_fps(Some(500.0)).0, FPS_MAX);
        let (fps, note) = auto.resolve_fps(None);
        assert_eq!(fps, 60);
        assert!(note.unwrap().contains("using 60"));
        // A fixed fps ignores the monitor.
        assert_eq!(Config::default().resolve_fps(Some(144.0)), (60, None));
    }

    #[test]
    fn bitrate_scaling() {
        // The anchor: defaults give exactly the old 20M at 1080p60.
        assert_eq!(auto_bitrate(1920, 1080, 60), 20_000_000);
        assert_eq!(
            Config::default().video_params(1920, 1080, 60).bitrate_bps,
            20_000_000
        );
        // fps^0.75: 144 fps → 2.4^0.75 = 1.928 → 38.6M; 30 fps → 0.5^0.75 → 11.9M.
        assert_eq!(auto_bitrate(1920, 1080, 144), 38_600_000);
        assert_eq!(auto_bitrate(1920, 1080, 30), 11_900_000);
        // Linear in pixels: 1440p60 = 1.78x, 720p60 = 0.44x.
        assert_eq!(auto_bitrate(2560, 1440, 60), 35_600_000);
        assert_eq!(auto_bitrate(1280, 720, 60), 8_900_000);
        // Monotonic in fps, and clamped.
        assert!(auto_bitrate(1920, 1080, 120) < auto_bitrate(1920, 1080, 144));
        assert_eq!(auto_bitrate(16, 16, 1), 1_000_000);
        assert_eq!(auto_bitrate(7680, 4320, 240), 200_000_000);
        // "auto" spelled any way; a bad value is reported.
        assert!(Config::parse("bitrate = \"Auto\"").is_ok());
        assert!(Config::parse("bitrate = \"fast\"").is_err());
    }

    #[test]
    fn edit_distances() {
        assert_eq!(edit_distance("bitrat", "bitrate"), 1);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("fps", "fps"), 0);
    }

    #[test]
    fn unknown_key_is_named() {
        let err = Config::parse("fps = 60\nbufer_seconds = 30")
            .unwrap_err()
            .to_string();
        assert!(err.contains("bufer_seconds"), "{err}");
        assert!(err.starts_with("line 2 (`bufer_seconds = 30`):"), "{err}");
        assert!(!err.contains('\n'), "{err}");
    }

    #[test]
    fn wrong_type_is_named() {
        let err = format!("{:#}", Config::parse("fps = \"sixty\"").unwrap_err());
        assert!(err.contains("fps"), "{err}");
    }

    #[test]
    fn bad_encoder_is_named() {
        let err = format!("{:#}", Config::parse("encoder = \"amf\"").unwrap_err());
        assert!(err.contains("encoder") || err.contains("amf"), "{err}");
    }

    #[test]
    fn out_of_range_values_are_named() {
        for (text, key) in [
            ("fps = 0", "fps"),
            ("buffer_seconds = 1", "buffer_seconds"),
            ("bitrate = \"lots\"", "bitrate"),
            ("bitrate = \"10k\"", "bitrate"),
            ("resolution = \"big\"", "resolution"),
            ("resolution = \"1921x1080\"", "resolution"),
            ("mic_volume = 9.0", "mic_volume"),
            ("nvenc_lookahead = 64", "nvenc_lookahead"),
            ("nvenc_bframes = 5", "nvenc_bframes"),
            ("hotkey = \"\"", "hotkey"),
            ("hotkey = \"Hyper+F10\"", "hotkey"),
            ("hotkey = \"Super+Banana\"", "hotkey"),
        ] {
            let err = format!("{:#}", Config::parse(text).unwrap_err());
            assert!(err.contains(key), "{text}: {err}");
        }
    }

    #[test]
    fn bitrate_forms() {
        assert_eq!(parse_bitrate("20M").unwrap(), 20_000_000);
        assert_eq!(parse_bitrate("12000k").unwrap(), 12_000_000);
        assert_eq!(parse_bitrate("8000000").unwrap(), 8_000_000);
        assert_eq!(parse_bitrate("2.5M").unwrap(), 2_500_000);
        assert_eq!(parse_bitrate(" 20 Mbps ").unwrap(), 20_000_000);
        assert!(parse_bitrate("M").is_err());
        assert!(parse_bitrate("-5M").is_err());
    }

    #[test]
    fn missing_file_means_defaults() {
        let (cfg, src) = Config::load_from(Path::new("/nonexistent/clipper.toml")).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(matches!(src, Source::Defaults(_)));
    }
}
