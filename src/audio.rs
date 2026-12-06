//! Audio source discovery through `pactl` (works with PipeWire's pipewire-pulse).

use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::process::{die_with_parent, run_with_timeout};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    /// e.g. "s16le 1ch 48000Hz"
    pub spec: String,
}

impl Source {
    pub fn channels(&self) -> Option<u32> {
        self.spec
            .split_whitespace()
            .find_map(|w| w.strip_suffix("ch"))
            .and_then(|n| n.parse().ok())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PulseInfo {
    /// e.g. "PulseAudio (on PipeWire 1.6.12)"
    pub server_name: String,
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
    pub sources: Vec<Source>,
}

impl PulseInfo {
    pub fn source(&self, name: &str) -> Option<&Source> {
        self.sources.iter().find(|s| s.name == name)
    }
}

/// Outcome of resolving `audio_desktop` / `audio_mic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Found(String),
    /// Explicitly turned off with "none".
    Disabled,
    /// Wanted but unavailable; the reason is human-readable.
    Missing(String),
}

fn pactl(args: &[&str]) -> Result<String> {
    // Force English output: we parse field names like "Default Sink".
    let out = run_with_timeout(
        Command::new("pactl").args(args).env("LC_ALL", "C"),
        Duration::from_secs(5),
    )?;
    if !out.success() {
        bail!(
            "`pactl {}` failed: {}",
            args.join(" "),
            out.stderr.trim().lines().last().unwrap_or("unknown error")
        );
    }
    Ok(out.stdout)
}

/// Ask the pulse server (pipewire-pulse) about the defaults and available sources.
pub fn query() -> Result<PulseInfo> {
    let info = pactl(&["info"]).context("cannot talk to the PulseAudio/PipeWire server")?;
    let mut pi = parse_info(&info);
    let sources = pactl(&["list", "short", "sources"])?;
    pi.sources = parse_short_sources(&sources);
    Ok(pi)
}

pub fn parse_info(text: &str) -> PulseInfo {
    let mut pi = PulseInfo::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let value_opt = (!value.is_empty() && value != "@DEFAULT_SINK@").then(|| value.to_string());
        match key.trim() {
            "Server Name" => pi.server_name = value.to_string(),
            "Default Sink" => pi.default_sink = value_opt,
            "Default Source" => pi.default_source = value_opt,
            _ => {}
        }
    }
    pi
}

/// `pactl list short sources`: "index\tname\tdriver\tspec\tstate" per line.
pub fn parse_short_sources(text: &str) -> Vec<Source> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let _index = cols.next()?;
            let name = cols.next()?.trim();
            let _driver = cols.next();
            let spec = cols.next().unwrap_or("").trim();
            (!name.is_empty()).then(|| Source {
                name: name.to_string(),
                spec: spec.to_string(),
            })
        })
        .collect()
}

/// Resolve the desktop-audio source: "auto" means the default sink's monitor.
pub fn resolve_desktop(setting: &str, pi: &PulseInfo) -> Resolved {
    match setting.trim() {
        "none" => Resolved::Disabled,
        "auto" => match &pi.default_sink {
            None => Resolved::Missing("there is no default output device (sink)".into()),
            Some(sink) => {
                let monitor = format!("{sink}.monitor");
                if pi.source(&monitor).is_some() {
                    Resolved::Found(monitor)
                } else {
                    Resolved::Missing(format!(
                        "the default output has no monitor source `{monitor}`"
                    ))
                }
            }
        },
        name => named(name, pi),
    }
}

/// Resolve the microphone: "auto" means the default source, unless that is just a monitor
/// (which is what pulse falls back to when there is no microphone at all).
pub fn resolve_mic(setting: &str, pi: &PulseInfo) -> Resolved {
    match setting.trim() {
        "none" => Resolved::Disabled,
        "auto" => match &pi.default_source {
            None => Resolved::Missing("there is no default input device (microphone)".into()),
            Some(src) if src.ends_with(".monitor") => Resolved::Missing(format!(
                "the default input `{src}` is a monitor of an output, not a microphone"
            )),
            Some(src) if pi.source(src).is_none() => {
                Resolved::Missing(format!("the default input `{src}` does not exist"))
            }
            Some(src) => Resolved::Found(src.clone()),
        },
        name => named(name, pi),
    }
}

fn named(name: &str, pi: &PulseInfo) -> Resolved {
    if pi.source(name).is_some() {
        Resolved::Found(name.to_string())
    } else {
        Resolved::Missing(format!(
            "source `{name}` from the config does not exist (see `pactl list short sources`)"
        ))
    }
}

/// Does a `pactl subscribe` line mean the audio devices may have changed? Default-device
/// changes show up as "Event 'change' on server", hotplug as new/remove on sink/source.
pub fn is_device_event(line: &str) -> bool {
    let added_or_removed = line.contains("'new'") || line.contains("'remove'");
    line.contains(" on server")
        || (added_or_removed && (line.contains(" on source ") || line.contains(" on sink ")))
}

/// Watch for audio device changes with one long-running `pactl subscribe` (event driven,
/// no polling). `on_change` may be called in bursts; the caller debounces. If pactl exits
/// (e.g. PipeWire restarted), it is restarted with backoff.
pub fn watch(on_change: impl Fn() + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name("audio-watch".into())
        .spawn(move || {
            let mut backoff = Duration::from_secs(2);
            loop {
                let started = Instant::now();
                let mut cmd = Command::new("pactl");
                cmd.arg("subscribe")
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                die_with_parent(&mut cmd);
                match cmd.spawn() {
                    Ok(mut child) => {
                        if let Some(out) = child.stdout.take() {
                            for line in BufReader::new(out).lines().map_while(|l| l.ok()) {
                                if is_device_event(&line) {
                                    log::debug!("audio event: {line}");
                                    on_change();
                                }
                            }
                        }
                        let _ = child.wait();
                        log::debug!("`pactl subscribe` exited; restarting it");
                    }
                    Err(e) => log::debug!("cannot run `pactl subscribe`: {e}"),
                }
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(2);
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
                // Devices may have changed while we weren't listening.
                on_change();
            }
        })
        .context("could not start the audio watcher thread")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "Server String: /run/user/1000/pulse/native
Library Protocol Version: 35
Server Name: PulseAudio (on PipeWire 1.6.12)
Default Sink: alsa_output.pci-0000_00_1b.0.analog-stereo
Default Source: alsa_input.usb-C-Media_Electronics_Inc._USB_Microphone-00.mono-fallback
Cookie: 1234:abcd
";

    const SOURCES: &str = "55\talsa_output.pci-0000_00_1b.0.analog-stereo.monitor\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED
56\talsa_input.usb-C-Media_Electronics_Inc._USB_Microphone-00.mono-fallback\tPipeWire\ts16le 1ch 48000Hz\tSUSPENDED
";

    fn info() -> PulseInfo {
        let mut pi = parse_info(INFO);
        pi.sources = parse_short_sources(SOURCES);
        pi
    }

    #[test]
    fn parses_info() {
        let pi = info();
        assert_eq!(pi.server_name, "PulseAudio (on PipeWire 1.6.12)");
        assert_eq!(
            pi.default_sink.as_deref(),
            Some("alsa_output.pci-0000_00_1b.0.analog-stereo")
        );
        assert_eq!(pi.sources.len(), 2);
        assert_eq!(pi.sources[1].channels(), Some(1));
        assert_eq!(pi.sources[0].channels(), Some(2));
    }

    #[test]
    fn auto_resolution() {
        let pi = info();
        assert_eq!(
            resolve_desktop("auto", &pi),
            Resolved::Found("alsa_output.pci-0000_00_1b.0.analog-stereo.monitor".into())
        );
        assert_eq!(
            resolve_mic("auto", &pi),
            Resolved::Found(
                "alsa_input.usb-C-Media_Electronics_Inc._USB_Microphone-00.mono-fallback".into()
            )
        );
    }

    #[test]
    fn none_and_named() {
        let pi = info();
        assert_eq!(resolve_mic("none", &pi), Resolved::Disabled);
        assert_eq!(resolve_desktop("none", &pi), Resolved::Disabled);
        assert!(matches!(resolve_mic("bogus", &pi), Resolved::Missing(_)));
        assert_eq!(
            resolve_desktop("alsa_output.pci-0000_00_1b.0.analog-stereo.monitor", &pi),
            Resolved::Found("alsa_output.pci-0000_00_1b.0.analog-stereo.monitor".into())
        );
    }

    #[test]
    fn monitor_as_default_source_is_not_a_mic() {
        let mut pi = info();
        pi.default_source = Some("alsa_output.pci-0000_00_1b.0.analog-stereo.monitor".into());
        assert!(matches!(resolve_mic("auto", &pi), Resolved::Missing(_)));
    }

    #[test]
    fn device_events() {
        assert!(is_device_event("Event 'change' on server #4294967295"));
        assert!(is_device_event("Event 'new' on source #793"));
        assert!(is_device_event("Event 'remove' on sink #777"));
        assert!(!is_device_event("Event 'change' on source #793")); // volume etc.
        assert!(!is_device_event("Event 'new' on client #775"));
        assert!(!is_device_event("Event 'new' on source-output #12")); // someone recording
        assert!(!is_device_event("Event 'change' on sink-input #5"));
    }

    #[test]
    fn no_devices() {
        let pi = PulseInfo::default();
        assert!(matches!(resolve_desktop("auto", &pi), Resolved::Missing(_)));
        assert!(matches!(resolve_mic("auto", &pi), Resolved::Missing(_)));
    }
}
