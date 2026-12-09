//! `clipper doctor`: plain-language diagnostics with exact fixes.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::audio::{self, Resolved};
use crate::config::{Config, Resolution, Source as ConfigSource};
use crate::display;
use crate::encoder::{self, EncoderKind, EncoderPref, RenderNode, KEYFRAME_SECONDS};
use crate::paths;
use crate::process::{find_in_path, last_meaningful_line, run_with_timeout};

const INSTALL: &str = "sudo xbps-install -S";
const SHUTTER_SOUND: &str = "/usr/share/sounds/freedesktop/stereo/camera-shutter.oga";
/// Audio bitrate used for RAM estimates (AAC ~160 kbps).
const AUDIO_BPS: u64 = 160_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

struct Report {
    color: bool,
    /// (level, message, fix) for every WARN/FAIL, repeated in the summary.
    problems: Vec<(Level, String, Option<String>)>,
}

impl Report {
    fn new() -> Self {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        Report {
            color,
            problems: Vec::new(),
        }
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    fn section(&self, title: &str) {
        println!("\n{}", self.paint("1", title));
    }

    fn item(&mut self, level: Level, msg: impl Into<String>, fix: Option<String>) {
        let msg = msg.into();
        let tag = match level {
            Level::Ok => self.paint("32", "[ OK ]"),
            Level::Info => self.paint("36", "[INFO]"),
            Level::Warn => self.paint("33", "[WARN]"),
            Level::Fail => self.paint("31;1", "[FAIL]"),
        };
        println!("  {tag} {msg}");
        if let Some(f) = &fix {
            println!("         fix: {}", self.paint("1", f));
        }
        if matches!(level, Level::Warn | Level::Fail) {
            self.problems.push((level, msg, fix));
        }
        let _ = std::io::stdout().flush();
    }

    fn ok(&mut self, msg: impl Into<String>) {
        self.item(Level::Ok, msg, None);
    }
    fn info(&mut self, msg: impl Into<String>) {
        self.item(Level::Info, msg, None);
    }
    fn warn(&mut self, msg: impl Into<String>, fix: Option<String>) {
        self.item(Level::Warn, msg, fix);
    }
    fn fail(&mut self, msg: impl Into<String>, fix: Option<String>) {
        self.item(Level::Fail, msg, fix);
    }
    /// Extra indented detail under the previous item.
    fn detail(&self, msg: impl AsRef<str>) {
        println!("         {}", self.paint("2", msg.as_ref()));
    }
}

fn install(pkgs: &str) -> Option<String> {
    Some(format!("{INSTALL} {pkgs}"))
}

/// Run the diagnostics; returns the process exit code (0 = nothing failed).
pub fn run() -> i32 {
    let mut r = Report::new();
    println!("Clipper doctor: checking what Clipper needs on this machine.");

    let cfg = check_config(&mut r);
    let ffmpeg = check_ffmpeg(&mut r);
    let (w, h, fps) = check_display(&mut r, &cfg, ffmpeg.as_deref());
    let params = cfg.video_params(w, h, fps);
    let nodes = check_gpu(&mut r);
    check_encoders(&mut r, &cfg, ffmpeg.as_deref(), &nodes, (w, h), params);
    check_audio(&mut r, &cfg);
    check_hotkey(&mut r, &cfg);
    check_desktop(&mut r);
    check_storage(&mut r, &cfg, params.bitrate_bps);

    summary(&r)
}

fn summary(r: &Report) -> i32 {
    let fails = r.problems.iter().filter(|p| p.0 == Level::Fail).count();
    let warns = r.problems.len() - fails;
    println!();
    if r.problems.is_empty() {
        println!(
            "{}",
            r.paint("32;1", "Everything looks good. Clipper is ready.")
        );
        return 0;
    }
    let headline = match (fails, warns) {
        (0, w) => r.paint(
            "33;1",
            &format!("Clipper can run, but {w} thing(s) could be better:"),
        ),
        (f, 0) => r.paint(
            "31;1",
            &format!("{f} problem(s) must be fixed before Clipper can work:"),
        ),
        (f, w) => r.paint(
            "31;1",
            &format!("{f} problem(s) must be fixed before Clipper can work (plus {w} warning(s)):"),
        ),
    };
    println!("{headline}");
    for (i, (level, msg, fix)) in r.problems.iter().enumerate() {
        let tag = if *level == Level::Fail {
            "FAIL"
        } else {
            "warn"
        };
        println!("  {}. [{tag}] {msg}", i + 1);
        if let Some(f) = fix {
            println!("        {f}");
        }
    }
    i32::from(fails > 0)
}

// ---------------------------------------------------------------------------- config

fn check_config(r: &mut Report) -> Config {
    r.section("Config");
    match Config::load() {
        Ok((cfg, ConfigSource::File(p))) => {
            r.ok(format!("loaded {}", p.display()));
            cfg
        }
        Ok((cfg, ConfigSource::Defaults(p))) => {
            r.info(format!(
                "{} doesn't exist yet; using defaults (it is created on first `clipper run`)",
                p.display()
            ));
            cfg
        }
        Err(e) => {
            r.fail(
                format!("{e:#}"),
                Some(format!("edit {}", paths::config_file().display())),
            );
            r.detail("continuing the checks with default settings");
            Config::default()
        }
    }
}

// ---------------------------------------------------------------------------- ffmpeg

fn check_ffmpeg(r: &mut Report) -> Option<PathBuf> {
    r.section("ffmpeg");
    let Some(path) = find_in_path("ffmpeg") else {
        r.fail("ffmpeg is not installed", install("ffmpeg6"));
        return None;
    };
    let out = run_with_timeout(
        Command::new(&path).args(["-hide_banner", "-version"]),
        Duration::from_secs(10),
    );
    let first = match out {
        Ok(o) if o.success() => o.stdout.lines().next().unwrap_or("").to_string(),
        Ok(o) => {
            r.fail(
                format!(
                    "{} doesn't run: {}",
                    path.display(),
                    last_meaningful_line(&o.stderr)
                ),
                install("ffmpeg6"),
            );
            return None;
        }
        Err(e) => {
            r.fail(format!("{e:#}"), install("ffmpeg6"));
            return None;
        }
    };
    let version = first
        .strip_prefix("ffmpeg version ")
        .and_then(|v| v.split_whitespace().next())
        .unwrap_or("unknown")
        .to_string();
    match ffmpeg_major(&version) {
        Some(major) if major < 5 => r.warn(
            format!(
                "ffmpeg {version} at {} is old; Clipper is tested with ffmpeg 6",
                path.display()
            ),
            install("ffmpeg6"),
        ),
        _ => r.ok(format!("ffmpeg {version} at {}", path.display())),
    }
    Some(path)
}

/// "6.1.6" -> 6, "n6.1" -> 6, git builds ("N-1234-g...") -> None.
fn ffmpeg_major(version: &str) -> Option<u32> {
    version
        .trim_start_matches('n')
        .split('.')
        .next()?
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------- display

/// Returns the recording size (width, height) to test encoders with.
/// Returns the recording (width, height, fps) as the daemon would choose them.
fn check_display(r: &mut Report, cfg: &Config, ffmpeg: Option<&Path>) -> (u32, u32, u32) {
    r.section("Display (X11)");
    let fallback = (1920, 1080, cfg.resolve_fps(None).0);
    let info = match display::query() {
        Ok(i) => i,
        Err(e) => {
            let fix = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                "Clipper v0.1 supports X11 only; log into an X11 session".to_string()
            } else {
                "run Clipper from inside your X session (where DISPLAY is set)".to_string()
            };
            r.fail(format!("{e:#}"), Some(fix));
            return fallback;
        }
    };
    let area = info.capture_area();
    let hz = area.refresh_hz.map_or_else(
        || "unknown refresh rate".to_string(),
        |hz| format!("{hz:.2} Hz"),
    );
    r.ok(format!(
        "DISPLAY={}, recording monitor {} at {}x{} {hz} (+{},{})",
        info.display, area.name, area.width, area.height, area.x, area.y
    ));
    let (fps, fps_note) = cfg.resolve_fps(area.refresh_hz);
    match (cfg.fps, fps_note) {
        (_, Some(note)) => r.warn(note, None),
        (crate::config::Fps::Auto, None) => r.ok(format!("fps = \"auto\": recording at {fps} fps")),
        (crate::config::Fps::Fixed(n), None) => {
            if let Some(hz) = area.refresh_hz {
                if f64::from(n) > hz + 1.0 {
                    r.info(format!(
                        "fps = {n} is higher than the monitor's {hz:.0} Hz: every frame \
                         beyond that is a duplicate (bigger files, no smoother video); \
                         fps = \"auto\" matches the monitor"
                    ));
                }
            }
        }
    }
    if info.monitors.len() > 1 {
        r.info(format!(
            "{} monitors found; v0.1 records only the primary one ({})",
            info.monitors.len(),
            area.name
        ));
    }
    let (out_w, out_h) = match cfg.resolution() {
        Resolution::Auto => (area.width, area.height),
        Resolution::Fixed { width, height } => {
            r.info(format!(
                "config `resolution` = {width}x{height}: the {}x{} screen will be scaled",
                area.width, area.height
            ));
            (width, height)
        }
    };

    // Real 1-frame x11grab capture.
    if let Some(ff) = ffmpeg {
        let input = info.x11grab_input(&area);
        let size = format!("{}x{}", area.width, area.height);
        let res = run_with_timeout(
            Command::new(ff).args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "x11grab",
                "-video_size",
                &size,
                "-draw_mouse",
                "1",
                "-i",
                &input,
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ]),
            Duration::from_secs(10),
        );
        match res {
            Ok(o) if o.success() => r.ok("screen capture (x11grab) works"),
            Ok(o) => {
                let why = last_meaningful_line(&o.stderr);
                let fix = if why.contains("Unknown input format") {
                    "your ffmpeg was built without x11grab; ".to_string() + INSTALL + " ffmpeg6"
                } else {
                    "check that DISPLAY points at your running X server".to_string()
                };
                r.fail(format!("screen capture (x11grab) failed: {why}"), Some(fix));
            }
            Err(e) => r.fail(format!("screen capture (x11grab) failed: {e:#}"), None),
        }
    }
    (out_w, out_h, fps)
}

// ---------------------------------------------------------------------------- GPU

struct PciGpu {
    vendor: u16,
    device: u16,
    driver: Option<String>,
}

fn pci_gpus() -> Vec<PciGpu> {
    let read_hex = |p: PathBuf| -> Option<u32> {
        let s = std::fs::read_to_string(p).ok()?;
        u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
    };
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let d = e.path();
            let class = read_hex(d.join("class"))?;
            // 0x03xxxx = display controller (VGA, 3D, other).
            if class >> 16 != 0x03 {
                return None;
            }
            Some(PciGpu {
                vendor: read_hex(d.join("vendor"))? as u16,
                device: read_hex(d.join("device"))? as u16,
                driver: std::fs::read_link(d.join("driver"))
                    .ok()
                    .and_then(|l| l.file_name().map(|f| f.to_string_lossy().into_owned())),
            })
        })
        .collect()
}

fn vendor_name(v: u16) -> &'static str {
    match v {
        0x10de => "NVIDIA",
        0x1002 => "AMD",
        0x8086 => "Intel",
        _ => "unknown vendor",
    }
}

/// Void package for the proprietary NVIDIA driver. Newer drivers dropped older GPUs:
/// Kepler (< 0x1300) needs the 470 series, Maxwell/Pascal/Volta (< 0x1E00, i.e. before
/// Turing) the 580 series; everything newer uses the current `nvidia` package.
fn nvidia_package(device_id: u16) -> &'static str {
    if device_id < 0x1300 {
        "nvidia470"
    } else if device_id < 0x1e00 {
        "nvidia580"
    } else {
        "nvidia"
    }
}

fn nvidia_driver_version() -> Option<String> {
    let text = std::fs::read_to_string("/proc/driver/nvidia/version").ok()?;
    // "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.196.07  Wed Oct ..."
    text.lines()
        .next()?
        .split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()) && w.contains('.'))
        .map(String::from)
}

fn va_driver_present(name: &str) -> bool {
    [
        "/usr/lib/dri",
        "/usr/lib64/dri",
        "/usr/lib/x86_64-linux-gnu/dri",
    ]
    .iter()
    .any(|d| Path::new(d).join(format!("{name}_drv_video.so")).exists())
}

/// Will CUDA, and so NVENC, survive suspend? The nvidia packages install sleep hooks
/// (elogind and zzz) that call nvidia-sleep.sh, but the driver only keeps its state across
/// sleep with NVreg_PreserveVideoMemoryAllocations=1, which is off by default. Without it
/// CUDA fails with CUDA_ERROR_UNKNOWN after the PC wakes up (seen 2026-12-09).
fn check_nvidia_sleep(r: &mut Report) {
    let preserve = std::fs::read_to_string("/proc/driver/nvidia/params")
        .ok()
        .and_then(|t| nvidia_param(&t, "PreserveVideoMemoryAllocations"));
    if preserve != Some(0) {
        return; // on, or an older driver without the parameter
    }
    let configured = ["/etc/modprobe.d", "/usr/lib/modprobe.d"]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .any(|e| {
            std::fs::read_to_string(e.path()).is_ok_and(|t| {
                t.lines().any(|l| {
                    !l.trim_start().starts_with('#')
                        && l.contains("NVreg_PreserveVideoMemoryAllocations=1")
                })
            })
        });
    if configured {
        r.info("NVIDIA sleep support is configured and becomes active after the next reboot");
    } else {
        r.warn(
            "GPU encoding (NVENC) stops working after the PC sleeps, so Clipper falls back \
             to CPU encoding (the driver option PreserveVideoMemoryAllocations is off)",
            Some(
                "in Clipper's source folder: `sudo sh contrib/fix-nvidia-sleep.sh`, then \
                 reboot (README → Troubleshooting)"
                    .into(),
            ),
        );
    }
}

/// A numeric value from /proc/driver/nvidia/params ("Name: value" lines).
fn nvidia_param(params: &str, name: &str) -> Option<u64> {
    params.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == name).then(|| v.trim().parse().ok())?
    })
}

fn check_gpu(r: &mut Report) -> Vec<RenderNode> {
    r.section("GPU");
    let gpus = pci_gpus();
    if gpus.is_empty() {
        r.info("no GPU found in /sys/bus/pci (a VM?); CPU encoding will be used");
    }
    for g in &gpus {
        let driver = g.driver.as_deref().unwrap_or("no driver");
        r.info(format!(
            "{} GPU [{:04x}:{:04x}], kernel driver: {driver}",
            vendor_name(g.vendor),
            g.vendor,
            g.device
        ));
        match g.vendor {
            0x10de => match (g.driver.as_deref(), nvidia_driver_version()) {
                (Some("nvidia"), v) => {
                    match v {
                        Some(v) => r.ok(format!("NVIDIA proprietary driver {v} loaded")),
                        None => r.ok("NVIDIA proprietary driver loaded"),
                    }
                    check_nvidia_sleep(r);
                }
                _ => {
                    let pkg = nvidia_package(g.device);
                    r.fail(
                        format!(
                            "NVIDIA proprietary driver is not in use (found: {driver}); NVENC needs it"
                        ),
                        Some(format!(
                            "{INSTALL} void-repo-nonfree && {INSTALL} {pkg}   (then reboot)"
                        )),
                    );
                    if pkg != "nvidia" {
                        r.detail(format!(
                            "your GPU is an older generation: use `{pkg}`, NOT the plain `nvidia` package"
                        ));
                    }
                }
            },
            0x1002 => {
                if va_driver_present("radeonsi") {
                    r.ok("Mesa VA-API driver (radeonsi) installed");
                } else {
                    r.fail(
                        "Mesa VA-API driver for AMD is missing; GPU encoding won't work",
                        install("mesa-vaapi"),
                    );
                }
            }
            0x8086 => {
                if va_driver_present("iHD") || va_driver_present("i965") {
                    r.ok("Intel VA-API driver installed");
                } else {
                    r.warn(
                        "Intel VA-API driver is missing",
                        install("intel-media-driver   (or libva-intel-driver for pre-2015 CPUs)"),
                    );
                }
            }
            _ => {}
        }
    }

    let nodes = encoder::render_nodes();
    if nodes.is_empty() {
        r.info("no /dev/dri/renderD* devices (VAAPI unavailable)");
    }
    for n in &nodes {
        let drv = n.driver.as_deref().unwrap_or("unknown driver");
        r.ok(format!("{} ({drv})", n.path.display()));
    }

    // vainfo is informational only; the real test encodes below decide.
    let wants_vaapi = nodes.iter().any(|n| n.driver.as_deref() != Some("nvidia"));
    match find_in_path("vainfo") {
        None if wants_vaapi => r.info(format!(
            "vainfo not installed (optional, for troubleshooting VAAPI): {INSTALL} libva-utils"
        )),
        None => {}
        Some(vainfo) => {
            for n in nodes
                .iter()
                .filter(|n| n.driver.as_deref() != Some("nvidia"))
            {
                vainfo_summary(r, &vainfo, n);
            }
        }
    }
    nodes
}

fn vainfo_summary(r: &mut Report, vainfo: &Path, node: &RenderNode) {
    let dev = node.path.display().to_string();
    let out = run_with_timeout(
        Command::new(vainfo).args(["--display", "drm", "--device", &dev]),
        Duration::from_secs(10),
    );
    match out {
        Ok(o) if o.success() => {
            let driver = o
                .stdout
                .lines()
                .chain(o.stderr.lines())
                .find_map(|l| {
                    l.split_once("Driver version:")
                        .map(|(_, v)| v.trim().to_string())
                })
                .unwrap_or_else(|| "unknown".into());
            let h264_encode = o
                .stdout
                .lines()
                .any(|l| l.contains("VAProfileH264") && l.contains("VAEntrypointEncSlice"));
            r.info(format!(
                "vainfo {dev}: {driver}; H.264 encode {}",
                if h264_encode {
                    "supported"
                } else {
                    "NOT listed"
                }
            ));
        }
        Ok(o) => r.info(format!(
            "vainfo {dev} failed: {}",
            last_meaningful_line(&o.stderr)
        )),
        Err(e) => r.info(format!("vainfo {dev} failed: {e:#}")),
    }
}

// ---------------------------------------------------------------------------- encoders

fn check_encoders(
    r: &mut Report,
    cfg: &Config,
    ffmpeg: Option<&Path>,
    nodes: &[RenderNode],
    (w, h): (u32, u32),
    p: encoder::VideoParams,
) {
    r.section(&format!(
        "Video encoders (real 1-second test encodes at {w}x{h}, {} fps, {}{})",
        p.fps,
        crate::daemon::format_bitrate(p.bitrate_bps),
        if cfg.fixed_bitrate().ok().flatten().is_none() {
            " auto bitrate"
        } else {
            ""
        }
    ));
    let Some(ff) = ffmpeg else {
        r.info("skipped: ffmpeg is missing");
        return;
    };
    let has_nvidia = nodes.iter().any(|n| n.driver.as_deref() == Some("nvidia"))
        || Path::new("/proc/driver/nvidia/version").exists();

    let mut probes = Vec::new();
    for kind in EncoderKind::ALL {
        let probe = encoder::probe(ff, kind, nodes, w, h, p);
        match &probe.working {
            Some(enc) => {
                // Only VAAPI has interesting details (device, conversion mode).
                let detail = match enc {
                    encoder::Encoder::Vaapi { .. } => format!(": {enc}"),
                    _ => String::new(),
                };
                r.ok(format!(
                    "{} works ({}){detail}",
                    kind.ffmpeg_name(),
                    kind.description()
                ))
            }
            None => {
                let why = probe
                    .failures
                    .last()
                    .map(|(_, why)| why.clone())
                    .unwrap_or_default();
                let (is_problem, hint) = encoder_hint(kind, &why, has_nvidia);
                let msg = format!("{} does not work: {why}", kind.ffmpeg_name());
                // A GPU encoder that doesn't match this machine's GPU is expected to fail.
                if is_problem {
                    r.warn(msg, hint);
                } else {
                    r.item(Level::Info, msg, None);
                    if let Some(h) = hint {
                        r.detail(h);
                    }
                }
                for (attempt, why) in probe.failures.iter().rev().skip(1) {
                    r.detail(format!("also tried {attempt}: {why}"));
                }
            }
        }
        probes.push(probe);
    }

    match (encoder::select(cfg.encoder, &probes), cfg.encoder) {
        (Some(enc), pref) => {
            let forced = if pref == EncoderPref::Auto {
                ""
            } else {
                " (forced by config)"
            };
            if enc.kind() == EncoderKind::X264 {
                r.warn(
                    format!(
                        "Clipper will use libx264{forced}: CPU encoding costs game performance"
                    ),
                    Some("see the GPU messages above to enable hardware encoding".into()),
                );
            } else {
                r.ok(format!("=> Clipper will use: {enc}{forced}"));
            }
        }
        (None, EncoderPref::Auto) => r.fail(
            "no working H.264 encoder at all",
            install("ffmpeg6   (Void's ffmpeg includes libx264)"),
        ),
        (None, pref) => r.fail(
            format!("config forces encoder = {pref:?} but it does not work here").to_lowercase(),
            Some(format!(
                "set encoder = \"auto\" in {}",
                paths::config_file().display()
            )),
        ),
    }
}

/// (is this a real problem on this machine?, hint)
fn encoder_hint(kind: EncoderKind, why: &str, has_nvidia: bool) -> (bool, Option<String>) {
    let unknown = why.contains("Unknown encoder") || why.contains("Unrecognized option");
    match kind {
        EncoderKind::Nvenc if !has_nvidia => (false, Some("expected: no NVIDIA GPU/driver here".into())),
        EncoderKind::Nvenc if unknown => (
            true,
            Some(format!("your ffmpeg lacks NVENC: {INSTALL} ffmpeg6")),
        ),
        EncoderKind::Nvenc if why.contains("libcuda") || why.contains("Cannot load") => (
            true,
            Some(format!(
                "the NVIDIA userspace libraries are missing: {INSTALL} nvidia-libs (or nvidia580-libs / nvidia470-libs to match your driver)"
            )),
        ),
        // CUDA fails to start: typically after a suspend/resume that didn't go through
        // NVIDIA's sleep hooks (elogind doesn't run the /etc/zzz.d ones).
        EncoderKind::Nvenc if why.contains("cuInit") || why.contains("CUDA_ERROR_UNKNOWN") => (
            true,
            Some(
                "CUDA stopped working, usually after the PC woke from sleep. Fix it now with \
                 `sudo modprobe -r nvidia_uvm && sudo modprobe nvidia_uvm` (or reboot), then \
                 restart Clipper; README → Troubleshooting shows how to stop it happening"
                    .into(),
            ),
        ),
        EncoderKind::Nvenc => (true, Some("check `nvidia-smi`; a reboot after a driver update often fixes this".into())),
        EncoderKind::Vaapi if has_nvidia => (
            false,
            Some("expected on NVIDIA's proprietary driver (it has no VAAPI encoder); NVENC is used instead".into()),
        ),
        EncoderKind::Vaapi if unknown => (true, Some(format!("your ffmpeg lacks VAAPI: {INSTALL} ffmpeg6"))),
        EncoderKind::Vaapi => (
            true,
            Some(format!("AMD: {INSTALL} mesa-vaapi   Intel: {INSTALL} intel-media-driver")),
        ),
        EncoderKind::X264 if unknown => (true, Some(format!("{INSTALL} ffmpeg6"))),
        EncoderKind::X264 => (true, None),
    }
}

// ---------------------------------------------------------------------------- audio

fn check_audio(r: &mut Report, cfg: &Config) {
    r.section("Audio (PipeWire / PulseAudio)");
    if find_in_path("pactl").is_none() || find_in_path("parec").is_none() {
        r.warn(
            "pactl/parec are missing, so Clipper can't record audio (video still works)",
            install("pulseaudio-utils"),
        );
        return;
    }
    let pi = match audio::query() {
        Ok(pi) => pi,
        Err(e) => {
            r.warn(
                format!("{e:#}; clips will have no audio"),
                Some(format!(
                    "{INSTALL} pipewire, and start pipewire + pipewire-pulse in your session"
                )),
            );
            return;
        }
    };
    r.ok(format!("audio server: {}", pi.server_name));
    if !pi.server_name.contains("PipeWire") {
        r.info("not PipeWire; PulseAudio works too");
    }

    let desktop = audio::resolve_desktop(&cfg.audio_desktop, &pi);
    audio_source(r, "Desktop audio", &desktop, &pi);
    let mic = audio::resolve_mic(&cfg.audio_mic, &pi);
    audio_source(r, "Microphone", &mic, &pi);
    if let Resolved::Found(name) = &mic {
        if pi.source(name).and_then(|s| s.channels()) == Some(1) {
            r.info("the microphone is mono; Clipper puts it in the centre of the stereo mix");
        }
    }
}

fn audio_source(r: &mut Report, label: &str, res: &Resolved, pi: &audio::PulseInfo) {
    match res {
        Resolved::Disabled => r.info(format!("{label}: turned off in config (\"none\")")),
        Resolved::Missing(why) => {
            r.warn(
                format!("{label}: {why}; clips will be recorded without it"),
                Some("pick a device in pavucontrol, or set the source name in the config".into()),
            );
            if !pi.sources.is_empty() {
                r.detail("available sources:");
                for s in &pi.sources {
                    r.detail(format!("  {}  ({})", s.name, s.spec));
                }
            }
        }
        // Record half a second the way Clipper does (parec).
        Resolved::Found(name) => match crate::relay::probe(name, 0.5) {
            Ok(got) if got >= 0.25 => r.ok(format!("{label}: {name} (capture test OK)")),
            Ok(_) => r.warn(
                format!(
                    "{label}: {name}: connected, but no sound arrived in 0.5 s; clips get \
                     silence from it while it stays like this"
                ),
                Some(
                    "check that the device works (e.g. in pavucontrol's Input Devices tab), \
                     or pick another one"
                        .into(),
                ),
            ),
            Err(e) => r.warn(format!("{label}: {name}: capture test failed: {e}"), None),
        },
    }
}

// ---------------------------------------------------------------------------- hotkey

fn check_hotkey(r: &mut Report, cfg: &Config) {
    r.section("Hotkey");
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        r.info("skipped: no X display");
        return;
    }
    // If Clipper is running it holds the grab itself, so ask it instead of grabbing.
    if let Ok(reply) = crate::ipc::send(&paths::socket_path(), crate::ipc::Request::Status) {
        let line = reply
            .message
            .lines()
            .find_map(|l| l.trim().strip_prefix("hotkey: "))
            .unwrap_or("?")
            .to_string();
        if line.starts_with("not active") {
            r.warn(
                format!("the running Clipper's hotkey is {line}"),
                Some("see `clipper doctor` after `clipper quit` for details".into()),
            );
        } else {
            r.ok(format!("the running Clipper listens for {line}"));
        }
        return;
    }
    match crate::hotkey::probe(&cfg.hotkey) {
        Ok(hk) => r.ok(format!(
            "{hk} is free; Clipper can use it (also with NumLock/CapsLock on)"
        )),
        Err((problem, fix)) => r.warn(problem, Some(fix)),
    }
}

// ---------------------------------------------------------------------------- desktop

/// Call a D-Bus method on the session bus via `dbus-send`; Ok(stdout) on success.
fn dbus_call(dest: &str, path: &str, method: &str, args: &[&str]) -> Result<String, String> {
    let out = run_with_timeout(
        Command::new("dbus-send")
            .args(["--session", "--print-reply", "--reply-timeout=3000"])
            .arg(format!("--dest={dest}"))
            .arg(path)
            .arg(method)
            .args(args),
        Duration::from_secs(5),
    )
    .map_err(|e| format!("{e:#}"))?;
    if out.success() {
        Ok(out.stdout)
    } else {
        Err(last_meaningful_line(&out.stderr))
    }
}

fn dbus_strings(reply: &str) -> Vec<String> {
    reply
        .lines()
        .filter_map(|l| l.trim().strip_prefix("string \""))
        .map(|s| s.trim_end_matches('"').to_string())
        .collect()
}

fn check_desktop(r: &mut Report) {
    r.section("Desktop integration");
    if find_in_path("dbus-send").is_none() {
        r.warn(
            "dbus-send is missing, so notifications and the tray can't be checked",
            install("dbus"),
        );
    } else {
        match dbus_call(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications.GetServerInformation",
            &[],
        ) {
            Ok(reply) => {
                let name = dbus_strings(&reply).into_iter().next().unwrap_or_default();
                r.ok(format!("notification daemon: {name}"));
            }
            Err(why) => r.warn(
                format!("no notification daemon on D-Bus ({why}); you won't see \"Clip saved\" popups"),
                install("dunst   (and start `dunst` in your X session; XFCE/KDE/GNOME have one built in)"),
            ),
        }

        match dbus_call(
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.freedesktop.DBus.Properties.Get",
            &[
                "string:org.kde.StatusNotifierWatcher",
                "string:IsStatusNotifierHostRegistered",
            ],
        ) {
            Ok(reply) if reply.contains("boolean true") => {
                r.ok("system tray (StatusNotifierItem host) available")
            }
            _ => r.warn(
                "no StatusNotifierItem tray host: the tray icon won't show (hotkey and CLI still work). Common with i3bar/polybar/stalonetray, which only speak the old XEmbed tray",
                Some(format!(
                    "{INSTALL} snixembed   and run `snixembed --fork` in your X session autostart (or set tray = false)"
                )),
            ),
        }
    }

    match find_in_path("xdg-open") {
        Some(_) => r.ok("xdg-open present (tray: open clips folder / edit config)"),
        None => r.warn(
            "xdg-open is missing: the tray's \"Open clips folder\" and \"Edit config\" won't work",
            install("xdg-utils"),
        ),
    }

    match (find_in_path("pw-play"), find_in_path("paplay")) {
        (Some(_), _) => r.ok("sound player: pw-play"),
        (None, Some(_)) => r.ok("sound player: paplay"),
        (None, None) => r.warn(
            "neither pw-play nor paplay found: no sound when a clip is saved",
            install("pipewire"),
        ),
    }
    if Path::new(SHUTTER_SOUND).exists() {
        r.ok("save sound: freedesktop camera-shutter");
    } else {
        r.info(format!(
            "save sound: Clipper's built-in sound (optional: {INSTALL} sound-theme-freedesktop for a camera shutter)"
        ));
    }
}

// ---------------------------------------------------------------------------- storage

fn check_storage(r: &mut Report, cfg: &Config, bitrate_bps: u64) {
    r.section("Storage");
    let out_dir = cfg.output_dir();
    match probe_writable(&out_dir) {
        Ok(created) => r.ok(format!(
            "clips folder {} is writable{}",
            out_dir.display(),
            if created { " (just created it)" } else { "" }
        )),
        Err(e) => r.fail(
            format!("clips folder {} is not writable: {e}", out_dir.display()),
            Some(format!(
                "fix the folder's permissions or change `output_dir` in {}",
                paths::config_file().display()
            )),
        ),
    }

    let buf = paths::buffer_dir();
    // Keep buffer + ~2 extra segments + the one being written.
    let seconds = u64::from(cfg.buffer_seconds + 3 * KEYFRAME_SECONDS);
    let need = (bitrate_bps + AUDIO_BPS) / 8 * seconds;
    let need_mb = need / 1_000_000;
    let existing = existing_ancestor(&buf);
    let fstype = fs_type(&existing).unwrap_or_else(|| "unknown".into());
    let avail = df_available(&existing);
    let avail_txt = avail.map_or_else(|| "?".into(), |a| format!("{} MB free", a / 1_000_000));
    if fstype == "tmpfs" {
        r.ok(format!(
            "replay buffer in {} (tmpfs/RAM, {avail_txt}); expected use ~{need_mb} MB",
            buf.display()
        ));
    } else {
        r.warn(
            format!(
                "replay buffer {} is on {fstype}, not RAM: Clipper would write to disk constantly",
                buf.display()
            ),
            Some(
                "make sure XDG_RUNTIME_DIR is set to a tmpfs (e.g. via elogind or pam_rundir)"
                    .into(),
            ),
        );
    }
    if let Some(a) = avail {
        if a < need * 2 {
            r.warn(
                format!(
                    "only {} MB free for the ~{need_mb} MB buffer",
                    a / 1_000_000
                ),
                Some("lower `bitrate` or `buffer_seconds`, or free RAM in the tmpfs".into()),
            );
        }
    }
}

/// Create the dir if needed and write/delete a test file. Ok(true) if the dir was created.
fn probe_writable(dir: &Path) -> std::io::Result<bool> {
    let created = !dir.exists();
    std::fs::create_dir_all(dir)?;
    let test = dir.join(format!(".clipper-doctor-{}", std::process::id()));
    std::fs::write(&test, b"ok")?;
    std::fs::remove_file(&test)?;
    Ok(created)
}

fn existing_ancestor(p: &Path) -> PathBuf {
    p.ancestors()
        .find(|a| a.exists())
        .unwrap_or(Path::new("/"))
        .to_path_buf()
}

/// Filesystem type of the mount containing `p` (longest matching mount point).
fn fs_type(p: &Path) -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let p = p.canonicalize().ok()?;
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let _dev = f.next()?;
            let mnt = f.next()?.replace("\\040", " ");
            let ty = f.next()?;
            p.starts_with(&mnt).then(|| (mnt.len(), ty.to_string()))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, ty)| ty)
}

/// Bytes available on the filesystem containing `p`, via POSIX `df -Pk`.
fn df_available(p: &Path) -> Option<u64> {
    let out =
        run_with_timeout(Command::new("df").arg("-Pk").arg(p), Duration::from_secs(5)).ok()?;
    let line = out.stdout.lines().nth(1)?;
    let kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_params() {
        let p = "EnableMSI: 1\nPreserveVideoMemoryAllocations: 0\nTemporaryFilePath: \"\"\n";
        assert_eq!(nvidia_param(p, "PreserveVideoMemoryAllocations"), Some(0));
        assert_eq!(nvidia_param(p, "EnableMSI"), Some(1));
        assert_eq!(nvidia_param(p, "TemporaryFilePath"), None);
        assert_eq!(nvidia_param(p, "Missing"), None);
    }

    #[test]
    fn cuda_failure_hint_mentions_nvidia_uvm() {
        let why = "[h264_nvenc @ 0x5] dl_fn->cuda_dl->cuInit(0) failed -> CUDA_ERROR_UNKNOWN: unknown error";
        let (problem, hint) = encoder_hint(EncoderKind::Nvenc, why, true);
        assert!(problem);
        assert!(hint.unwrap().contains("modprobe -r nvidia_uvm"));
    }

    #[test]
    fn ffmpeg_versions() {
        assert_eq!(ffmpeg_major("6.1.6"), Some(6));
        assert_eq!(ffmpeg_major("n7.0"), Some(7));
        assert_eq!(ffmpeg_major("4.4.8"), Some(4));
        assert_eq!(ffmpeg_major("N-112233-gabc"), None);
    }

    #[test]
    fn nvidia_packages_by_generation() {
        assert_eq!(nvidia_package(0x1c82), "nvidia580"); // GTX 1050 Ti (Pascal)
        assert_eq!(nvidia_package(0x13c2), "nvidia580"); // GTX 970 (Maxwell)
        assert_eq!(nvidia_package(0x1189), "nvidia470"); // GTX 670 (Kepler)
        assert_eq!(nvidia_package(0x2484), "nvidia"); // RTX 3070 (Ampere)
    }

    #[test]
    fn dbus_string_parsing() {
        let reply = "method return time=1 sender=:1.5 -> destination=:1.9 serial=4 reply_serial=2\n   string \"xfce4-notifyd\"\n   string \"Xfce\"\n   string \"0.9.7\"\n   string \"1.2\"\n";
        assert_eq!(dbus_strings(reply)[0], "xfce4-notifyd");
    }

    #[test]
    fn tmpfs_detection() {
        // /proc is always procfs.
        assert_eq!(fs_type(Path::new("/proc/self")).as_deref(), Some("proc"));
    }
}
