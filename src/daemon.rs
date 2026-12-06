//! `clipper run`: the background daemon.

use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use crate::audio::{self, Resolved};
use crate::buffer::Buffer;
use crate::config::{self, Config, Resolution};
use crate::display;
use crate::encoder::{self, EncoderKind, KEYFRAME_SECONDS};
use crate::paths;
use crate::process::find_in_path;
use crate::recorder::{AudioSource, RecEvent, RecState, RecordSpec, Recorder, VideoSource};

/// If ffmpeg finishes no segment for this long, it is considered stuck and restarted.
const STALL_TIMEOUT: Duration = Duration::from_secs(12);
/// Default size for `--test-source` when `resolution = "auto"`.
const TEST_SIZE: (u32, u32) = (1920, 1080);

enum Event {
    Signal(i32),
    Recorder(RecEvent),
}

/// Holds an exclusive flock on the lock file for the daemon's lifetime. The kernel drops
/// the lock when the process dies, so a crash never leaves a stale lock.
struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    fn acquire() -> Result<InstanceLock> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = paths::lock_file();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("could not open lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut pid = String::new();
                let _ = file.read_to_string(&mut pid);
                let pid = pid.trim();
                let who = if pid.is_empty() {
                    String::new()
                } else {
                    format!(" (pid {pid})")
                };
                bail!("Clipper is already running{who}. Stop it with `clipper quit` first.");
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("could not lock {}", path.display()))
            }
        }
        // Record our pid for the "already running" message (best effort).
        let _ = file.set_len(0);
        let _ = file.rewind();
        let _ = write!(file, "{}", std::process::id());
        Ok(InstanceLock { _file: file })
    }
}

pub fn run(test_source: bool) -> Result<()> {
    match config::ensure_exists() {
        Ok(Some(path)) => log::info!("created default config {}", path.display()),
        Ok(None) => {}
        Err(e) => log::warn!("{e:#}; using built-in defaults"),
    }
    let (cfg, _) = Config::load()?;
    let _lock = InstanceLock::acquire()?;

    let ffmpeg = find_in_path("ffmpeg")
        .context("ffmpeg is not installed (sudo xbps-install -S ffmpeg6); run `clipper doctor`")?;
    let buffer = Buffer::new(paths::buffer_dir());
    buffer.create()?;

    // --- video source
    let (source, capture) = if test_source {
        let (w, h) = match cfg.resolution() {
            Resolution::Fixed { width, height } => (width, height),
            Resolution::Auto => TEST_SIZE,
        };
        log::info!("test mode: recording a generated test pattern and tones, not your screen");
        (
            VideoSource::Test {
                width: w,
                height: h,
            },
            (w, h),
        )
    } else {
        let info = display::query()?;
        let area = info.capture_area();
        if info.monitors.len() > 1 {
            log::info!(
                "{} monitors found; recording the primary one ({})",
                info.monitors.len(),
                area.name
            );
        }
        let src = VideoSource::X11 {
            input: info.x11grab_input(&area),
            width: area.width,
            height: area.height,
        };
        (src, (area.width, area.height))
    };
    let output_size = match cfg.resolution() {
        Resolution::Fixed { width, height } if (width, height) != capture => Some((width, height)),
        _ => None,
    };
    let (enc_w, enc_h) = output_size.unwrap_or(capture);

    // --- encoder
    let params = cfg.video_params();
    let det = encoder::detect(
        &ffmpeg,
        cfg.encoder,
        &encoder::render_nodes(),
        enc_w,
        enc_h,
        params,
    );
    for probe in &det.probes {
        for (attempt, why) in &probe.failures {
            log::debug!("encoder test failed: {attempt}: {why}");
        }
    }
    let Some(enc) = det.encoder else {
        bail!("no working H.264 encoder found; run `clipper doctor` to see why");
    };
    if det.fell_back {
        log::warn!(
            "encoder = {:?} in the config doesn't work on this PC; using {enc} instead",
            cfg.encoder
        );
    }
    if enc.kind() == EncoderKind::X264 {
        log::warn!(
            "using CPU encoding (libx264): this costs game performance; run `clipper doctor`"
        );
    }

    // --- audio
    let (desktop, mic) = if test_source {
        let tone =
            |setting: &str, freq| (setting.trim() != "none").then_some(AudioSource::Tone(freq));
        (tone(&cfg.audio_desktop, 440), tone(&cfg.audio_mic, 660))
    } else {
        resolve_audio(&cfg)
    };

    // Keep one extra segment beyond what a save needs, so pruning never races a save.
    let keep_seconds = f64::from(cfg.buffer_seconds + 2 * KEYFRAME_SECONDS);
    let list_size = cfg.buffer_seconds / KEYFRAME_SECONDS + 6;
    let spec = RecordSpec {
        ffmpeg,
        encoder: enc.clone(),
        video: params,
        source,
        output_size,
        desktop,
        mic,
        mic_volume: cfg.mic_volume,
        buffer: buffer.clone(),
        list_size,
    };
    log::info!(
        "recording {enc_w}x{enc_h} @ {} fps, {} with {enc}; audio: {}; last {} s kept in {}",
        params.fps,
        cfg.bitrate,
        describe_audio(&spec),
        cfg.buffer_seconds,
        buffer.dir.display()
    );

    // --- event loop
    let (tx, rx) = mpsc::channel::<Event>();
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ])
    .context("could not install signal handlers")?;
    let sig_tx = tx.clone();
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if let Some(sig) = signals.forever().next() {
                let _ = sig_tx.send(Event::Signal(sig));
            }
        })
        .context("could not start the signal thread")?;

    let rec_tx = tx;
    let recorder = Recorder::start(spec, move |e| {
        let _ = rec_tx.send(Event::Recorder(e));
    });

    let tick = Duration::from_secs(u64::from(KEYFRAME_SECONDS));
    let mut last_housekeeping = Instant::now();
    let mut announced_full = false;
    loop {
        match rx.recv_timeout(tick) {
            Ok(Event::Signal(sig)) => {
                log::info!("received {}, shutting down", signal_name(sig));
                break;
            }
            Ok(Event::Recorder(RecEvent::Started { pid })) => {
                log::info!("recording started (ffmpeg pid {pid})");
                announced_full = false;
            }
            Ok(Event::Recorder(RecEvent::Died {
                reason,
                stderr_tail,
                retry_in,
            })) => {
                log::error!("{reason}; restarting in {} s", retry_in.as_secs());
                for line in stderr_tail {
                    log::error!("  ffmpeg: {line}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_housekeeping.elapsed() >= tick {
            last_housekeeping = Instant::now();
            housekeeping(&recorder, &buffer, &cfg, keep_seconds, &mut announced_full);
        }
    }

    recorder.stop();
    buffer.remove();
    log::info!("stopped");
    Ok(())
}

/// Runs once per segment period: prune old segments and detect a stuck ffmpeg.
fn housekeeping(
    recorder: &Recorder,
    buffer: &Buffer,
    cfg: &Config,
    keep_seconds: f64,
    announced_full: &mut bool,
) {
    let RecState::Recording { since } = recorder.state() else {
        return;
    };
    let removed = buffer.prune(keep_seconds);
    let completed = buffer.completed();
    let buffered = crate::buffer::total_duration(&completed);
    log::debug!(
        "buffer: {buffered:.1} s in {} segments, {} MB, pruned {removed}",
        completed.len(),
        buffer.disk_usage() / 1_000_000
    );
    if !*announced_full && buffered >= f64::from(cfg.buffer_seconds) {
        *announced_full = true;
        log::info!(
            "replay buffer full: {buffered:.0} s ready to save ({} MB in RAM)",
            buffer.disk_usage() / 1_000_000
        );
    }

    if since.elapsed() >= STALL_TIMEOUT {
        let stale = buffer
            .last_update()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_none_or(|age| age >= STALL_TIMEOUT);
        if stale {
            let msg = format!(
                "ffmpeg stalled (no new video for {} s)",
                STALL_TIMEOUT.as_secs()
            );
            recorder.restart(&msg); // logged when the supervisor reports the exit
        }
    }
}

/// Resolve desktop + mic sources. Never fails: missing audio just means a quieter clip.
fn resolve_audio(cfg: &Config) -> (Option<AudioSource>, Option<AudioSource>) {
    let explicit = |s: &str| !matches!(s.trim(), "auto" | "none");
    match audio::query() {
        Ok(pi) => {
            let pick = |label: &str, r: Resolved| match r {
                Resolved::Found(name) => Some(AudioSource::Pulse(name)),
                Resolved::Disabled => None,
                Resolved::Missing(why) => {
                    log::warn!("{label}: {why}; recording without it");
                    None
                }
            };
            (
                pick(
                    "desktop audio",
                    audio::resolve_desktop(&cfg.audio_desktop, &pi),
                ),
                pick("microphone", audio::resolve_mic(&cfg.audio_mic, &pi)),
            )
        }
        Err(e) => {
            log::warn!("{e:#}");
            // Without pactl we can't look anything up, but explicit names may still work.
            let named = |s: &str| explicit(s).then(|| AudioSource::Pulse(s.trim().to_string()));
            let (d, m) = (named(&cfg.audio_desktop), named(&cfg.audio_mic));
            if d.is_none() && m.is_none() {
                log::warn!("recording without audio");
            }
            (d, m)
        }
    }
}

fn describe_audio(spec: &RecordSpec) -> String {
    let name = |s: &AudioSource| match s {
        AudioSource::Pulse(n) => n.clone(),
        AudioSource::Tone(f) => format!("{f} Hz tone"),
    };
    match (&spec.desktop, &spec.mic) {
        (None, None) => "none".into(),
        (Some(d), None) => format!("desktop {}", name(d)),
        (None, Some(m)) => format!("mic {}", name(m)),
        (Some(d), Some(m)) => format!("desktop {} + mic {}", name(d), name(m)),
    }
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        signal_hook::consts::SIGINT => "SIGINT",
        signal_hook::consts::SIGTERM => "SIGTERM",
        signal_hook::consts::SIGHUP => "SIGHUP",
        _ => "a signal",
    }
}
