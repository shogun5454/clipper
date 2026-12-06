//! `~/.config/clipper/clipper.toml`: parsing, defaults and validation.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::encoder::EncoderPref;
use crate::paths;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub buffer_seconds: u32,
    pub fps: u32,
    pub bitrate: String,
    pub encoder: EncoderPref,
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

    pub fn validate(&self) -> Result<()> {
        if !(5..=600).contains(&self.buffer_seconds) {
            bail!(
                "`buffer_seconds` must be between 5 and 600 (got {})",
                self.buffer_seconds
            );
        }
        if !(1..=240).contains(&self.fps) {
            bail!("`fps` must be between 1 and 240 (got {})", self.fps);
        }
        let bps = parse_bitrate(&self.bitrate)
            .with_context(|| format!("`bitrate` = {:?} is not valid", self.bitrate))?;
        if !(500_000..=200_000_000).contains(&bps) {
            bail!(
                "`bitrate` must be between 500k and 200M (got {:?})",
                self.bitrate
            );
        }
        parse_resolution(&self.resolution)
            .with_context(|| format!("`resolution` = {:?} is not valid", self.resolution))?;
        if !(0.0..=4.0).contains(&self.mic_volume) {
            bail!(
                "`mic_volume` must be between 0.0 and 4.0 (got {})",
                self.mic_volume
            );
        }
        if self.hotkey.trim().is_empty() {
            bail!("`hotkey` must not be empty (example: \"Super+F10\")");
        }
        if self.output_dir.trim().is_empty() {
            bail!("`output_dir` must not be empty");
        }
        if self.audio_desktop.trim().is_empty() {
            bail!("`audio_desktop` must be \"auto\", \"none\" or a source name");
        }
        if self.audio_mic.trim().is_empty() {
            bail!("`audio_mic` must be \"auto\", \"none\" or a source name");
        }
        Ok(())
    }

    /// Video bitrate in bits per second (validated in `validate`).
    pub fn bitrate_bps(&self) -> u64 {
        parse_bitrate(&self.bitrate).unwrap_or(20_000_000)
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
    let msg = e.message().trim().replace('\n', " ");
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
            ("hotkey = \"\"", "hotkey"),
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
