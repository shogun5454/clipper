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
    pub fps: u32,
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
            fps: 60,
            bitrate: "20M".into(),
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

# How many seconds a saved clip covers. Clips are cut on 2-second keyframes, so a
# 30-second buffer gives 30-32 second clips. RAM use is about bitrate x seconds.
buffer_seconds = 30

# Frames per second to record.
fps = 60

# Video bitrate (constant). "20M" = 20 Mbit/s, about 75 MB per 30 s clip and
# ~90 MB of RAM for the buffer. Lower it (e.g. "12M") for smaller clips.
bitrate = "20M"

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
        if !(1..=240).contains(&self.fps) {
            p.push(format!(
                "`fps` must be between 1 and 240 (got {})",
                self.fps
            ));
        }
        match parse_bitrate(&self.bitrate) {
            Err(e) => p.push(format!("`bitrate` = {:?} is not valid: {e}", self.bitrate)),
            Ok(bps) if !(500_000..=200_000_000).contains(&bps) => p.push(format!(
                "`bitrate` must be between 500k and 200M (got {:?})",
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

    /// Video bitrate in bits per second (validated in `validate`).
    pub fn bitrate_bps(&self) -> u64 {
        parse_bitrate(&self.bitrate).unwrap_or(20_000_000)
    }

    pub fn video_params(&self) -> VideoParams {
        VideoParams {
            fps: self.fps,
            bitrate_bps: self.bitrate_bps(),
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
pub const AUDIO_KEYS: &[&str] = &["audio_desktop", "audio_mic", "mic_volume"];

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
        assert_eq!(cfg.bitrate_bps(), 12_000_000);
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
            fps: 30,
            hotkey: "Super+F9".into(),
            mic_volume: 0.5,
            ..Config::default()
        };
        assert_eq!(changed_keys(&a, &b), vec!["fps", "hotkey", "mic_volume"]);
        assert!(changed_keys(&a, &a).is_empty());
        assert!(VIDEO_KEYS.contains(&"fps") && AUDIO_KEYS.contains(&"mic_volume"));
        // Every key is in exactly one place: video, audio, or applied without restart.
        let all = changed_keys(
            &a,
            &Config {
                buffer_seconds: 31,
                fps: 1,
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
