//! `clipper run`: the background daemon.
//!
//! One main thread owns all state and reacts to [`Event`]s sent by small helper threads
//! (signals, IPC accept loop, recorder supervisor, audio watcher, save workers). It wakes
//! every 2 s for housekeeping; otherwise it sleeps.

use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::audio::{self, Resolved};
use crate::buffer::{self, Buffer};
use crate::config::{self, Config, Resolution};
use crate::display::{self, ActiveWindow};
use crate::encoder::{self, EncoderKind, KEYFRAME_SECONDS};
use crate::hotkey;
use crate::ipc::{self, Reply, Request};
use crate::notify::{Level, Notifier};
use crate::paths;
use crate::process::find_in_path;
use crate::recorder::{AudioSource, RecEvent, RecState, RecordSpec, Recorder, VideoSource};
use crate::relay::{self, MicSettings, SharedMic};
use crate::save::{self, SaveJob, Saved};
use crate::tray::{self, TrayHandle};

/// How often the main loop prunes the buffer, checks for stalls and for config edits.
const HOUSEKEEPING_TICK: Duration = Duration::from_secs(2);
/// If ffmpeg finishes no segment for this long, it is considered stuck and restarted.
const STALL_TIMEOUT: Duration = Duration::from_secs(12);
/// Default size for `--test-source` when `resolution = "auto"`.
const TEST_SIZE: (u32, u32) = (1920, 1080);
/// Audio events come in bursts; act once things have been quiet this long.
const AUDIO_DEBOUNCE: Duration = Duration::from_millis(500);
/// After a hotkey save, further hotkey presses are ignored this long (user decision:
/// covers key repeat and accidental double taps). CLI/tray saves are not limited.
const HOTKEY_COOLDOWN: Duration = Duration::from_secs(5);
/// Max length of the window-title part of a clip name.
const TITLE_MAX: usize = 40;
/// How long to wait for queued notifications when exiting.
const NOTIFY_FLUSH: Duration = Duration::from_secs(3);
/// How long shutdown waits for saves that are still being written.
const SAVE_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

enum Event {
    Signal(i32),
    Recorder(RecEvent),
    Client(Request, UnixStream),
    SaveDone {
        output: PathBuf,
        result: Result<Saved>,
        short_note: Option<String>,
        client: Option<UnixStream>,
    },
    AudioChanged,
    Hotkey,
    HotkeyStopped(hotkey::Stopped),
    Tray(tray::Action),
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

/// Everything about the recording that doesn't change between ffmpeg restarts.
struct Setup {
    template: RecordSpec,
    test_source: bool,
    description: String,
}

pub fn run(test_source: bool) -> Result<()> {
    match config::ensure_exists() {
        Ok(Some(path)) => log::info!("created default config {}", path.display()),
        Ok(None) => {}
        Err(e) => log::warn!("{e:#}; using built-in defaults"),
    }
    let config_stamp = config::stamp(&paths::config_file());
    let (cfg, _) = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            // Started from autostart nobody sees stderr, so say it on screen too.
            notify_startup_failure(&Notifier::new(true, None), &e);
            return Err(e);
        }
    };
    let _lock = InstanceLock::acquire()?;
    let buffer = Buffer::new(paths::buffer_dir());
    buffer.create()?;
    let notifier = Notifier::new(cfg.notify, cfg.sound.then_some(buffer.dir.as_path()));

    // Open the control socket first, so `clipper save/status` during the ~1 s of encoder
    // detection get "starting" instead of "not running".
    let (tx, rx) = mpsc::channel::<Event>();
    spawn_signal_thread(tx.clone())?;
    let socket = paths::socket_path();
    {
        let tx = tx.clone();
        ipc::listen(&socket, move |req, stream| {
            let _ = tx.send(Event::Client(req, stream));
        })?;
    }
    let setup = match prepare(&cfg, &buffer, test_source, &notifier) {
        Ok(s) => s,
        Err(e) => {
            notify_startup_failure(&notifier, &e);
            // Tell anyone who asked in the meantime, then clean up.
            while let Ok(ev) = rx.try_recv() {
                if let Event::Client(_, stream) = ev {
                    ipc::respond(
                        stream,
                        &Reply::err(format!("Clipper failed to start: {e:#}")),
                    );
                }
            }
            let _ = std::fs::remove_file(&socket);
            buffer.remove();
            return Err(e);
        }
    };
    log::info!("{}", setup.description);

    // Hotkey and window titles need X; in test mode they're optional.
    let has_display = std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty());
    let active_window = if has_display && !test_source {
        ActiveWindow::connect()
            .map_err(|e| log::debug!("window titles unavailable: {e:#}"))
            .ok()
    } else {
        None
    };
    if !test_source && find_in_path("pactl").is_some() {
        let tx = tx.clone();
        if let Err(e) = audio::watch(move || {
            let _ = tx.send(Event::AudioChanged);
        }) {
            log::warn!("{e:#}; audio device changes won't be followed");
        }
    }

    // The recorder asks for a fresh spec before every ffmpeg start; a config reload
    // swaps what it reads here.
    let mic_settings: SharedMic = Arc::new(Mutex::new(mic_settings_of(&cfg)));
    let spec_source = Arc::new(Mutex::new(SpecSource {
        template: setup.template.clone(),
        cfg: cfg.clone(),
        mic: Arc::clone(&mic_settings),
    }));
    let recorder = {
        let src = Arc::clone(&spec_source);
        let tx = tx.clone();
        let notifier = notifier.clone();
        Recorder::start(
            move || {
                let s = src.lock().unwrap_or_else(|p| p.into_inner());
                let mut spec = with_audio(&s.template, &s.cfg, test_source, &notifier);
                spec.mic_settings = Arc::clone(&s.mic);
                spec
            },
            move |e| {
                let _ = tx.send(Event::Recorder(e));
            },
        )
    };

    let mut daemon = Daemon {
        cfg,
        setup,
        buffer,
        recorder,
        tx,
        started: Instant::now(),
        announced_full: false,
        audio_check_at: None,
        saving: HashSet::new(),
        save_counter: 0,
        last_clip: None,
        hotkey_status: String::new(),
        last_hotkey: None,
        active_window,
        notifier: notifier.clone(),
        announced_start: false,
        down_notified: false,
        tray: None,
        hotkey: None,
        has_display,
        spec_source,
        config_stamp,
        config_pending: None,
    };
    daemon.start_hotkey();
    daemon.apply_tray();
    let quit_client = daemon.event_loop(&rx);
    daemon.shutdown(&rx);
    if let Err(e) = std::fs::remove_file(&socket) {
        log::debug!("could not remove {}: {e}", socket.display());
    }
    log::info!("stopped");
    notifier.close(NOTIFY_FLUSH);
    if let Some(stream) = quit_client {
        ipc::respond(stream, &Reply::ok("Clipper stopped."));
    }
    Ok(())
}

fn notify_startup_failure(notifier: &Notifier, e: &anyhow::Error) {
    notifier.send(
        Level::Error,
        "Clipper could not start",
        format!("{e:#}\nRun `clipper doctor` in a terminal for details."),
    );
    notifier.close(NOTIFY_FLUSH);
}

/// Detect the video source and encoder (once, at startup).
fn prepare(cfg: &Config, buffer: &Buffer, test_source: bool, notifier: &Notifier) -> Result<Setup> {
    let ffmpeg = find_in_path("ffmpeg")
        .context("ffmpeg is not installed (sudo xbps-install -S ffmpeg6); run `clipper doctor`")?;

    let (source, capture, refresh_hz) = if test_source {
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
            None,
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
        (src, (area.width, area.height), area.refresh_hz)
    };
    let output_size = match cfg.resolution() {
        Resolution::Fixed { width, height } if (width, height) != capture => Some((width, height)),
        _ => None,
    };
    let (enc_w, enc_h) = output_size.unwrap_or(capture);

    let (fps, fps_note) = cfg.resolve_fps(refresh_hz);
    if let Some(note) = fps_note {
        log::warn!("{note}");
    } else if cfg.fps == config::Fps::Auto {
        log::info!(
            "fps = \"auto\": monitor refreshes at {:.2} Hz, recording at {fps} fps",
            refresh_hz.unwrap_or_default()
        );
    }
    let params = cfg.video_params(enc_w, enc_h, fps);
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
        let msg = format!(
            "encoder = {:?} in the config doesn't work on this PC; using {enc} instead",
            cfg.encoder
        );
        log::warn!("{msg}");
        if enc.kind() != EncoderKind::X264 {
            notifier.send(Level::Warning, "Clipper: encoder fallback", msg);
        }
    }
    if enc.kind() == EncoderKind::X264 {
        log::warn!(
            "using CPU encoding (libx264): this costs game performance; run `clipper doctor`"
        );
        notifier.send(
            Level::Warning,
            "Clipper is using CPU encoding",
            "No GPU video encoder works on this PC, so recording uses the CPU (libx264) and \
             costs game performance. Run `clipper doctor` to see why.",
        );
    }

    let description = format!(
        "video: {enc_w}x{enc_h} @ {} fps, {}{}, {enc}; last {} s kept in {}",
        params.fps,
        format_bitrate(params.bitrate_bps),
        if cfg.fixed_bitrate().ok().flatten().is_none() {
            " (auto)"
        } else {
            ""
        },
        cfg.buffer_seconds,
        buffer.dir.display()
    );
    let template = RecordSpec {
        ffmpeg,
        encoder: enc,
        video: params,
        source,
        output_size,
        desktop: None,
        mic: None,
        // Replaced by the daemon's shared settings in every spec it hands out.
        mic_settings: Arc::new(Mutex::new(mic_settings_of(cfg))),
        buffer: buffer.clone(),
        list_size: cfg.buffer_seconds / KEYFRAME_SECONDS + 6,
        clock_base: None,
        audio_start: 0.0,
    };
    Ok(Setup {
        template,
        test_source,
        description,
    })
}

/// The relay's live mic settings for a config.
fn mic_settings_of(cfg: &Config) -> MicSettings {
    MicSettings {
        volume: cfg.mic_volume as f32,
    }
}

/// The template plus freshly resolved audio sources (called before every ffmpeg start).
fn with_audio(
    template: &RecordSpec,
    cfg: &Config,
    test_source: bool,
    notifier: &Notifier,
) -> RecordSpec {
    let (desktop, mic) = if test_source {
        let tone =
            |setting: &str, freq| (setting.trim() != "none").then_some(AudioSource::Tone(freq));
        (tone(&cfg.audio_desktop, 440), tone(&cfg.audio_mic, 660))
    } else {
        resolve_audio(cfg, notifier)
    };
    RecordSpec {
        desktop,
        mic,
        ..template.clone()
    }
}

fn spawn_signal_thread(tx: Sender<Event>) -> Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ])
    .context("could not install signal handlers")?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for sig in signals.forever() {
                if tx.send(Event::Signal(sig)).is_err() {
                    break;
                }
            }
        })
        .context("could not start the signal thread")?;
    Ok(())
}

struct Daemon {
    cfg: Config,
    setup: Setup,
    buffer: Buffer,
    recorder: Recorder,
    tx: Sender<Event>,
    started: Instant,
    announced_full: bool,
    /// When to re-check audio devices (debounced after `pactl subscribe` events).
    audio_check_at: Option<Instant>,
    /// Clips being written right now (their final paths), so names never collide.
    saving: HashSet<PathBuf>,
    save_counter: u64,
    last_clip: Option<PathBuf>,
    hotkey_status: String,
    last_hotkey: Option<Instant>,
    active_window: Option<ActiveWindow>,
    notifier: Notifier,
    /// The "Clipper is recording" notification was shown.
    announced_start: bool,
    /// A "recording stopped" notification is up; the next start sends "resumed".
    down_notified: bool,
    tray: Option<TrayHandle>,
    hotkey: Option<hotkey::Listener>,
    has_display: bool,
    spec_source: Arc<Mutex<SpecSource>>,
    /// The config file version that is applied.
    config_stamp: config::Stamp,
    /// A newer version seen on the last tick; applied once it stops changing.
    config_pending: Option<config::Stamp>,
}

/// What the recorder builds each ffmpeg command from.
struct SpecSource {
    template: RecordSpec,
    cfg: Config,
    /// Shared with the running audio relay; updated in place on config changes.
    mic: SharedMic,
}

impl Daemon {
    fn keep_seconds(&self) -> f64 {
        // One extra segment beyond what a save needs.
        f64::from(self.cfg.buffer_seconds + 2 * KEYFRAME_SECONDS)
    }

    /// Runs until a signal or `quit`. Returns the client that asked to quit, if any.
    fn event_loop(&mut self, rx: &Receiver<Event>) -> Option<UnixStream> {
        let tick = HOUSEKEEPING_TICK;
        let mut next_housekeeping = Instant::now() + tick;
        loop {
            let now = Instant::now();
            let mut wake_at = next_housekeeping;
            if let Some(t) = self.audio_check_at {
                wake_at = wake_at.min(t);
            }
            match rx.recv_timeout(wake_at.saturating_duration_since(now)) {
                Ok(Event::Signal(sig)) => {
                    log::info!("received {}, shutting down", signal_name(sig));
                    return None;
                }
                Ok(Event::Client(Request::Quit, stream)) => {
                    log::info!("quit requested, shutting down");
                    return Some(stream);
                }
                Ok(Event::Client(Request::Save, stream)) => self.start_save(Some(stream)),
                Ok(Event::Client(Request::Reload, stream)) => {
                    self.config_stamp = config::stamp(&paths::config_file());
                    self.config_pending = None;
                    let reply = match self.reload_config() {
                        Ok(msg) => Reply::ok(msg),
                        Err(msg) => Reply::err(msg),
                    };
                    ipc::respond(stream, &reply);
                }
                Ok(Event::Client(Request::Status, stream)) => {
                    ipc::respond(stream, &Reply::ok(self.status()))
                }
                Ok(Event::SaveDone {
                    output,
                    result,
                    short_note,
                    client,
                }) => self.finish_save(&output, result, short_note, client),
                Ok(Event::Recorder(e)) => self.on_recorder_event(e),
                Ok(Event::AudioChanged) => {
                    self.audio_check_at = Some(Instant::now() + AUDIO_DEBOUNCE);
                }
                Ok(Event::Hotkey) => self.on_hotkey(),
                Ok(Event::Tray(action)) => {
                    if self.on_tray(action) {
                        log::info!("quit from the tray, shutting down");
                        return None;
                    }
                }
                Ok(Event::HotkeyStopped(hotkey::Stopped::DisplayLost(why)))
                    if !self.setup.test_source =>
                {
                    log::info!("X session ended ({why}), shutting down");
                    return None;
                }
                Ok(Event::HotkeyStopped(
                    hotkey::Stopped::DisplayLost(why) | hotkey::Stopped::Failed(why),
                )) => {
                    log::warn!("{why}");
                    self.notifier.send(
                        Level::Warning,
                        "Clipper hotkey stopped working",
                        format!("{why}. Restart Clipper, or bind `clipper save` to a key in your desktop's keyboard settings."),
                    );
                    self.hotkey_status = format!("not active ({why})");
                    self.hotkey = None;
                    self.refresh_tray();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
            let now = Instant::now();
            if self.audio_check_at.is_some_and(|t| now >= t) {
                self.audio_check_at = None;
                self.check_audio_devices();
            }
            if now >= next_housekeeping {
                next_housekeeping = now + tick;
                self.housekeeping();
                self.watch_config_file();
                self.refresh_tray();
            }
        }
    }

    fn on_hotkey(&mut self) {
        if let Some(t) = self.last_hotkey {
            if t.elapsed() < HOTKEY_COOLDOWN {
                log::debug!(
                    "hotkey ignored (within {} s of the last save)",
                    HOTKEY_COOLDOWN.as_secs()
                );
                return;
            }
        }
        self.last_hotkey = Some(Instant::now());
        log::info!("hotkey pressed");
        self.start_save(None);
    }

    /// Handle a tray menu click. Returns true for Quit.
    fn on_tray(&mut self, action: tray::Action) -> bool {
        match action {
            tray::Action::Save => {
                log::info!("save requested from the tray");
                self.start_save(None);
            }
            tray::Action::OpenFolder => {
                let dir = self.cfg.output_dir();
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    self.notifier.send(
                        Level::Error,
                        "Can't open the clips folder",
                        format!("could not create {}: {e}", dir.display()),
                    );
                } else {
                    self.open_with_desktop(&dir);
                }
            }
            tray::Action::EditConfig => {
                let path = paths::config_file();
                if let Err(e) = config::ensure_exists() {
                    log::warn!("{e:#}");
                }
                self.open_with_desktop(&path);
                self.notifier.send_once(
                    "config-restart",
                    Level::Info,
                    "Editing the Clipper config",
                    "Changes are applied as soon as you save the file.",
                );
            }
            tray::Action::Quit => return true,
        }
        false
    }

    /// `xdg-open <path>` in the background; problems become notifications.
    fn open_with_desktop(&self, path: &std::path::Path) {
        let Some(xdg_open) = find_in_path("xdg-open") else {
            self.notifier.send(
                Level::Warning,
                "Can't open files: xdg-open is missing",
                format!(
                    "Install it with: sudo xbps-install -S xdg-utils\nThe file is {}",
                    path.display()
                ),
            );
            return;
        };
        let spawned = std::process::Command::new(xdg_open)
            .arg(path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                let notifier = self.notifier.clone();
                let path = path.to_path_buf();
                // xdg-open returns once the app is launched; reap it and report failures.
                std::thread::spawn(move || match child.wait() {
                    Ok(st) if !st.success() => notifier.send(
                        Level::Warning,
                        "Couldn't open a file",
                        format!(
                            "xdg-open {} failed ({st}). Is there a default application for it?",
                            path.display()
                        ),
                    ),
                    _ => {}
                });
            }
            Err(e) => self.notifier.send(
                Level::Warning,
                "Couldn't open a file",
                format!("could not run xdg-open: {e}"),
            ),
        }
    }

    /// (Re)grab the configured hotkey, releasing the previous one.
    fn start_hotkey(&mut self) {
        if let Some(old) = self.hotkey.take() {
            old.stop();
        }
        if !self.has_display {
            log::info!("no DISPLAY: hotkey disabled (use `clipper save`)");
            self.hotkey_status = "not active (no X display)".into();
            return;
        }
        let (tx_press, tx_stop) = (self.tx.clone(), self.tx.clone());
        match hotkey::start(
            &self.cfg.hotkey,
            move || {
                let _ = tx_press.send(Event::Hotkey);
            },
            move |why| {
                let _ = tx_stop.send(Event::HotkeyStopped(why));
            },
        ) {
            Ok(listener) => {
                log::info!("hotkey: press {} to save a clip", listener.hotkey);
                self.hotkey_status = listener.hotkey.to_string();
                self.hotkey = Some(listener);
            }
            Err(e) => {
                log::warn!("{e:#}");
                self.notifier.send(
                    Level::Warning,
                    "Clipper hotkey not available",
                    format!("{e:#}"),
                );
                let short = e.to_string();
                let short = short.split(". Fix:").next().unwrap_or(&short).to_string();
                self.hotkey_status = format!("not active: {short}");
            }
        }
    }

    /// Show or remove the tray icon according to `cfg.tray`.
    fn apply_tray(&mut self) {
        if self.cfg.tray && self.tray.is_none() {
            let tx = self.tx.clone();
            let view = tray::View {
                recording: false,
                status: "Starting…".into(),
                hotkey: None,
            };
            match tray::start(view, move |a| {
                let _ = tx.send(Event::Tray(a));
            }) {
                Ok(t) => self.tray = Some(t),
                Err(e) => log::warn!("{e:#}; continuing without a tray icon"),
            }
        } else if !self.cfg.tray {
            if let Some(t) = self.tray.take() {
                t.shutdown();
            }
        }
        self.refresh_tray();
    }

    /// Called every tick: apply the config file once an edit has settled (unchanged for one
    /// tick, so a half-written file from an editor is never applied).
    fn watch_config_file(&mut self) {
        let now = config::stamp(&paths::config_file());
        if now == self.config_stamp {
            self.config_pending = None;
        } else if self.config_pending.as_ref() == Some(&now) {
            self.config_pending = None;
            self.config_stamp = now;
            log::info!("config file changed, applying it");
            let _ = self.reload_config();
        } else {
            self.config_pending = Some(now);
        }
    }

    /// Re-read the config and apply what changed. Ok/Err are user-facing summaries.
    fn reload_config(&mut self) -> Result<String, String> {
        let new = match Config::load() {
            Ok((c, _)) => c,
            Err(e) => {
                let msg = format!("{e:#}");
                log::warn!("config not applied: {msg}");
                self.notifier.send(
                    Level::Error,
                    "Clipper config not applied",
                    format!("{msg}\nThe previous settings stay in use until this is fixed."),
                );
                return Err(format!("Config not applied: {msg}"));
            }
        };
        let changed = config::changed_keys(&self.cfg, &new);
        if changed.is_empty() {
            return Ok("Config unchanged.".into());
        }
        log::info!("config changed: {}", changed.join(", "));
        let video = changed.iter().any(|k| config::VIDEO_KEYS.contains(k));
        let live_mic = changed.iter().any(|k| config::LIVE_MIC_KEYS.contains(k));
        // Test tones have the mic volume in ffmpeg's graph: that needs a restart.
        let audio = changed.iter().any(|k| config::AUDIO_KEYS.contains(k))
            || (self.setup.test_source && changed.contains(&"mic_volume"));
        if video {
            // Re-detect the encoder etc. for the new settings (~1 s of test encoding).
            match prepare(&new, &self.buffer, self.setup.test_source, &self.notifier) {
                Ok(setup) => {
                    log::info!("{}", setup.description);
                    self.setup = setup;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    log::warn!("config not applied: {msg}");
                    self.notifier.send(
                        Level::Error,
                        "Clipper config not applied",
                        format!("{msg}\nThe previous settings stay in use."),
                    );
                    return Err(format!("Config not applied: {msg}"));
                }
            }
        }
        let old = std::mem::replace(&mut self.cfg, new);
        {
            let mut src = self.spec_source.lock().unwrap_or_else(|p| p.into_inner());
            src.template = self.setup.template.clone();
            src.cfg = self.cfg.clone();
            if live_mic {
                // The relay picks this up within 10 ms; no restart.
                *relay::lock(&src.mic) = mic_settings_of(&self.cfg);
            }
        }
        if video || audio {
            self.recorder
                .reload(&format!("config changed ({})", changed.join(", ")));
        }
        if old.notify != self.cfg.notify || old.sound != self.cfg.sound {
            self.notifier.configure(
                self.cfg.notify,
                self.cfg.sound.then_some(self.buffer.dir.as_path()),
            );
        }
        if old.hotkey != self.cfg.hotkey {
            self.start_hotkey();
        }
        if old.tray != self.cfg.tray {
            self.apply_tray();
        }
        self.refresh_tray();
        let mut summary = format!("Config applied: {} changed.", changed.join(", "));
        if video || audio {
            summary.push_str(" Recording restarted, so the replay buffer starts fresh.");
        }
        self.notifier
            .send(Level::Info, "Clipper config applied", summary.clone());
        Ok(summary)
    }

    /// Push the current state to the tray icon (cheap if nothing changed).
    fn refresh_tray(&mut self) {
        if self.tray.is_none() {
            return;
        }
        let want = f64::from(self.cfg.buffer_seconds);
        let (recording, status) = match self.recorder.state() {
            RecState::Recording { .. } => {
                let ready =
                    buffer::total_duration(buffer::select_newest(&self.buffer.completed(), want));
                let status = if ready < 1.0 {
                    "Recording · first seconds coming in".to_string()
                } else if ready + 0.5 >= want {
                    format!(
                        "Recording · last {} s ready to save",
                        self.cfg.buffer_seconds
                    )
                } else {
                    format!("Recording · {ready:.0} s ready so far")
                };
                (ready > 0.0, status)
            }
            RecState::Starting => (false, "Starting…".to_string()),
            RecState::Down { reason } => (
                false,
                format!("Recording is down ({}); retrying", shorten(&reason, 60)),
            ),
            RecState::Stopped => (false, "Stopping…".to_string()),
        };
        let hotkey =
            (!self.hotkey_status.starts_with("not active")).then(|| self.hotkey_status.clone());
        if let Some(t) = &mut self.tray {
            t.set(tray::View {
                recording,
                status,
                hotkey,
            });
        }
    }

    /// "Press Super+F10 to save the last 30 s." (or how to save without a hotkey).
    fn how_to_save(&self) -> String {
        let secs = self.cfg.buffer_seconds;
        if self.hotkey_status.starts_with("not active") {
            format!("Run `clipper save` to save the last {secs} s (the hotkey isn't active).")
        } else {
            format!("Press {} to save the last {secs} s.", self.hotkey_status)
        }
    }

    fn on_recorder_event(&mut self, e: RecEvent) {
        self.handle_recorder_event(e);
        self.refresh_tray();
    }

    fn handle_recorder_event(&mut self, e: RecEvent) {
        match e {
            RecEvent::Started { pid } => {
                let audio = self
                    .recorder
                    .current_spec()
                    .map(|s| describe_audio(&s))
                    .unwrap_or_default();
                log::info!("recording (ffmpeg pid {pid}); audio: {audio}");
                self.announced_full = false;
                if !self.announced_start {
                    self.announced_start = true;
                    self.down_notified = false;
                    self.notifier
                        .send(Level::Info, "Clipper is recording", self.how_to_save());
                } else if std::mem::take(&mut self.down_notified) {
                    self.notifier.send(
                        Level::Info,
                        "Clipper: recording resumed",
                        "The replay buffer starts fresh, so the next clip may be shorter.",
                    );
                }
            }
            RecEvent::Reloading { reason } => log::info!("{reason}; restarting recording"),
            RecEvent::Died {
                reason,
                stderr_tail,
                retry_in,
            } => {
                log::error!("{reason}; restarting in {} s", retry_in.as_secs());
                for line in &stderr_tail {
                    log::error!("  ffmpeg: {line}");
                }
                if !self.down_notified {
                    self.down_notified = true;
                    let mut body = format!("{reason}. Clipper keeps retrying.");
                    if let Some(line) = stderr_tail.last() {
                        body.push_str(&format!("\nffmpeg: {line}"));
                    }
                    self.notifier
                        .send(Level::Error, "Clipper: recording stopped", body);
                }
            }
        }
    }

    /// Once per segment period: prune old segments and detect a stuck ffmpeg.
    fn housekeeping(&mut self) {
        let RecState::Recording { since } = self.recorder.state() else {
            return;
        };
        let removed = self.buffer.prune(self.keep_seconds());
        let completed = self.buffer.completed();
        let buffered = buffer::total_duration(&completed);
        log::debug!(
            "buffer: {buffered:.1} s in {} segments, {} MB, pruned {removed}",
            completed.len(),
            self.buffer.disk_usage() / 1_000_000
        );
        if !self.announced_full && buffered >= f64::from(self.cfg.buffer_seconds) {
            self.announced_full = true;
            log::info!(
                "replay buffer full: {buffered:.0} s ready to save ({} MB in RAM)",
                self.buffer.disk_usage() / 1_000_000
            );
        }
        if since.elapsed() >= STALL_TIMEOUT {
            let stale = self
                .buffer
                .last_update()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_none_or(|age| age >= STALL_TIMEOUT);
            if stale {
                // Logged when the supervisor reports the exit.
                self.recorder.restart(&format!(
                    "ffmpeg stalled (no new video for {} s)",
                    STALL_TIMEOUT.as_secs()
                ));
            }
        }
    }

    /// The default audio devices may have changed: restart recording if our sources differ.
    fn check_audio_devices(&self) {
        if self.setup.test_source || !matches!(self.recorder.state(), RecState::Recording { .. }) {
            return; // a (re)start is pending anyway and will re-resolve
        }
        let Some(current) = self.recorder.current_spec() else {
            return;
        };
        let (desktop, mic) = resolve_audio(&self.cfg, &self.notifier);
        if desktop != current.desktop || mic != current.mic {
            let new = RecordSpec {
                desktop,
                mic,
                ..current.clone()
            };
            self.recorder.reload(&describe_audio_change(&current, &new));
        }
    }

    // ------------------------------------------------------------------ save

    fn start_save(&mut self, client: Option<UnixStream>) {
        match self.prepare_save() {
            Ok((job, short_note)) => {
                let output = job.output.clone();
                self.saving.insert(output.clone());
                let tx = self.tx.clone();
                let spawned = std::thread::Builder::new()
                    .name("save".into())
                    .spawn(move || {
                        let result = save::run(job);
                        let _ = tx.send(Event::SaveDone {
                            output,
                            result,
                            short_note,
                            client,
                        });
                    });
                if let Err(e) = spawned {
                    // The job (and the client) were dropped with the closure.
                    log::error!("could not start a save thread: {e}");
                    self.notifier.send(
                        Level::Error,
                        "Saving the clip failed",
                        format!("could not start a save thread: {e}"),
                    );
                    self.saving.clear();
                }
            }
            Err(msg) => {
                log::warn!("cannot save: {msg}");
                self.notifier
                    .send(Level::Error, "Couldn't save a clip", &msg);
                if let Some(c) = client {
                    ipc::respond(c, &Reply::err(msg));
                }
            }
        }
    }

    /// Pick and pin the segments, choose the file name. Errors are user-facing messages.
    fn prepare_save(&mut self) -> Result<(SaveJob, Option<String>), String> {
        match self.recorder.state() {
            RecState::Recording { .. } => {}
            RecState::Starting => return Err("Recording is just starting; nothing to save yet.".into()),
            RecState::Down { reason } => {
                return Err(format!(
                    "Recording is not running ({reason}). Clipper keeps retrying; if it keeps failing, run `clipper doctor`."
                ))
            }
            RecState::Stopped => return Err("Clipper is shutting down.".into()),
        }
        let spec = self
            .recorder
            .current_spec()
            .ok_or("Recording is just starting; nothing to save yet.")?;
        let completed = self.buffer.completed();
        let want = f64::from(self.cfg.buffer_seconds);
        let selected = buffer::select_newest(&completed, want);
        if selected.is_empty() {
            return Err("Nothing recorded yet (the first second is still being written). Try again in a moment.".into());
        }
        let duration = buffer::total_duration(selected);
        let short_note = (duration + 0.5 < want).then(|| {
            format!("Only {duration:.0} s were available: recording (re)started recently.")
        });

        self.save_counter += 1;
        let link_dir = self
            .buffer
            .dir
            .join("saves")
            .join(self.save_counter.to_string());
        let segments = save::pin_segments(&self.buffer.dir, selected, &link_dir)
            .map_err(|e| format!("{e:#}"))?;
        let out_dir = self.cfg.output_dir();
        let mut stem = save::clip_stem(&save::now_local());
        if let Some(title) = self
            .active_window
            .as_ref()
            .and_then(ActiveWindow::title)
            .and_then(|t| display::sanitize_title(&t, TITLE_MAX))
        {
            stem.push('_');
            stem.push_str(&title);
        }
        let output =
            save::unique_clip_path(&out_dir, &stem, |p| p.exists() || self.saving.contains(p));
        Ok((
            SaveJob {
                ffmpeg: spec.ffmpeg.clone(),
                link_dir,
                segments,
                duration,
                has_audio: spec.has_audio(),
                audio_delay: spec.audio_delay(),
                output,
            },
            short_note,
        ))
    }

    fn finish_save(
        &mut self,
        output: &PathBuf,
        result: Result<Saved>,
        short_note: Option<String>,
        client: Option<UnixStream>,
    ) {
        self.saving.remove(output);
        let reply = match result {
            Ok(saved) => {
                let name = saved
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut msg = format!(
                    "Clip saved: {name} ({:.0} s, {} MB, took {:.1} s)\n{}",
                    saved.duration,
                    saved.bytes / 1_000_000,
                    saved.took.as_secs_f64(),
                    saved.path.display()
                );
                if let Some(note) = &short_note {
                    msg.push('\n');
                    msg.push_str(note);
                }
                log::info!("{}", msg.replace('\n', " | "));
                self.notifier.play_save_sound();
                self.notifier.send(
                    Level::Info,
                    "Clip saved",
                    saved_body(&saved, short_note.as_deref()),
                );
                self.last_clip = Some(saved.path);
                Reply::ok(msg)
            }
            Err(e) => {
                let msg = format!("Saving the clip failed: {e:#}");
                log::error!("{msg}");
                self.notifier
                    .send(Level::Error, "Saving the clip failed", format!("{e:#}"));
                Reply::err(msg)
            }
        };
        if let Some(c) = client {
            ipc::respond(c, &reply);
        }
    }

    // ------------------------------------------------------------------ status

    fn status(&self) -> String {
        let state = match self.recorder.state() {
            RecState::Recording { since } => {
                format!(
                    "Clipper is recording (for {}).",
                    human_duration(since.elapsed())
                )
            }
            RecState::Starting => "Clipper is starting the recording.".into(),
            RecState::Down { reason } => format!("Recording is DOWN: {reason}. Retrying."),
            RecState::Stopped => "Clipper is stopping.".into(),
        };
        let audio = self
            .recorder
            .current_spec()
            .map(|s| describe_audio(&s))
            .unwrap_or_else(|| "?".into());
        let completed = self.buffer.completed();
        let ready = buffer::total_duration(buffer::select_newest(
            &completed,
            f64::from(self.cfg.buffer_seconds),
        ));
        let last = self
            .last_clip
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none yet".into());
        format!(
            "{state}\n  {}\n  audio: {audio}\n  hotkey: {}\n  ready to save: {ready:.0} s ({} MB in RAM)\n  clips folder: {}\n  last clip: {last}\n  daemon running for {}, pid {}",
            self.setup.description,
            self.hotkey_status,
            self.buffer.disk_usage() / 1_000_000,
            self.cfg.output_dir().display(),
            human_duration(self.started.elapsed()),
            std::process::id()
        )
    }

    // ------------------------------------------------------------------ shutdown

    fn shutdown(self, rx: &Receiver<Event>) {
        let Daemon {
            recorder,
            buffer,
            mut saving,
            notifier,
            tray,
            hotkey,
            ..
        } = self;
        if let Some(h) = hotkey {
            h.stop();
        }
        recorder.stop();
        // Let saves in progress finish before the pinned segments are deleted.
        let deadline = Instant::now() + SAVE_DRAIN_TIMEOUT;
        while !saving.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Event::SaveDone {
                    output,
                    result,
                    client,
                    ..
                }) => {
                    saving.remove(&output);
                    let reply = match result {
                        Ok(s) => {
                            log::info!("clip saved: {}", s.path.display());
                            notifier.send(Level::Info, "Clip saved", saved_body(&s, None));
                            Reply::ok(format!("Clip saved: {}", s.path.display()))
                        }
                        Err(e) => {
                            notifier.send(Level::Error, "Saving the clip failed", format!("{e:#}"));
                            Reply::err(format!("Saving the clip failed: {e:#}"))
                        }
                    };
                    if let Some(c) = client {
                        ipc::respond(c, &reply);
                    }
                }
                Ok(Event::Client(_, stream)) => {
                    ipc::respond(stream, &Reply::err("Clipper is shutting down."))
                }
                Ok(_) => {}
                Err(_) => {
                    log::warn!("gave up waiting for {} clip save(s)", saving.len());
                    break;
                }
            }
        }
        buffer.remove();
        // Last, so the reply to a tray "Quit" click has long been sent.
        if let Some(t) = tray {
            t.shutdown();
        }
    }
}

/// Resolve desktop + mic sources. Never fails: missing audio just means a quieter clip.
fn resolve_audio(cfg: &Config, notifier: &Notifier) -> (Option<AudioSource>, Option<AudioSource>) {
    let explicit = |s: &str| !matches!(s.trim(), "auto" | "none");
    match audio::query() {
        Ok(pi) => {
            let pick = |label: &str, r: Resolved| match r {
                Resolved::Found(name) => Some(AudioSource::Pulse(name)),
                Resolved::Disabled => None,
                Resolved::Missing(why) => {
                    log::warn!("{label}: {why}; recording without it");
                    notifier.send_once(
                        label,
                        Level::Warning,
                        format!("Clipper: no {label}"),
                        format!(
                            "{why}. Clips are recorded without it; run `clipper doctor` for help."
                        ),
                    );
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
                notifier.send_once(
                    "audio",
                    Level::Warning,
                    "Clipper: no audio",
                    format!(
                        "{e:#}. Clips are recorded without sound; run `clipper doctor` for help."
                    ),
                );
            }
            (d, m)
        }
    }
}

/// Notification body for a saved clip: the name, then length and size.
fn saved_body(s: &Saved, note: Option<&str>) -> String {
    let name = s
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut body = format!(
        "{name}\n{:.0} s · {:.0} MB",
        s.duration,
        s.bytes as f64 / 1e6
    );
    if let Some(n) = note {
        body.push('\n');
        body.push_str(n);
    }
    body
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

/// e.g. "microphone changed: usb-mic → headset-mic".
fn describe_audio_change(old: &RecordSpec, new: &RecordSpec) -> String {
    let name = |s: &Option<AudioSource>| match s {
        Some(AudioSource::Pulse(n)) => n.clone(),
        Some(AudioSource::Tone(f)) => format!("{f} Hz tone"),
        None => "none".into(),
    };
    let mut parts = Vec::new();
    if old.desktop != new.desktop {
        parts.push(format!(
            "desktop audio changed: {} → {}",
            name(&old.desktop),
            name(&new.desktop)
        ));
    }
    if old.mic != new.mic {
        parts.push(format!(
            "microphone changed: {} → {}",
            name(&old.mic),
            name(&new.mic)
        ));
    }
    parts.join("; ")
}

/// Cut `s` to at most `max` characters, adding "…" if cut.
fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// 20000000 → "20M", 38600000 → "38.6M", 800000 → "800k".
pub fn format_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        let m = bps as f64 / 1e6;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round() as u64)
        } else {
            format!("{m:.1}M")
        }
    } else {
        format!("{}k", bps / 1000)
    }
}

fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_change_text() {
        let spec = |d: Option<&str>, m: Option<&str>| RecordSpec {
            ffmpeg: "ffmpeg".into(),
            encoder: crate::encoder::Encoder::X264,
            video: Config::default().video_params(1920, 1080, 60),
            source: VideoSource::Test {
                width: 64,
                height: 64,
            },
            output_size: None,
            desktop: d.map(|n| AudioSource::Pulse(n.into())),
            mic: m.map(|n| AudioSource::Pulse(n.into())),
            mic_settings: Arc::new(Mutex::new(mic_settings_of(&Config::default()))),
            buffer: Buffer::new("/tmp/x".into()),
            list_size: 20,
            clock_base: None,
            audio_start: 0.0,
        };
        assert_eq!(
            describe_audio_change(
                &spec(Some("spk"), Some("usb")),
                &spec(Some("spk"), Some("headset"))
            ),
            "microphone changed: usb → headset"
        );
        assert_eq!(
            describe_audio_change(&spec(Some("spk"), None), &spec(Some("hdmi"), Some("usb"))),
            "desktop audio changed: spk → hdmi; microphone changed: none → usb"
        );
    }

    #[test]
    fn durations() {
        assert_eq!(human_duration(Duration::from_secs(5)), "5 s");
        assert_eq!(human_duration(Duration::from_secs(125)), "2 min 5 s");
        assert_eq!(human_duration(Duration::from_secs(7322)), "2 h 2 min");
    }
}
