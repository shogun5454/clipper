//! The ffmpeg recording process: command-line construction and a supervisor thread that
//! restarts ffmpeg with backoff if it dies (the watchdog).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use crate::encoder::{Encoder, VideoParams, KEYFRAME_SECONDS};
use crate::process::die_with_parent;
use crate::relay::{self, Relay, SharedMic};

pub const AUDIO_BITRATE: &str = "160k";
const AUDIO_RATE: &str = "48000";
/// How many stderr lines of a dead ffmpeg to keep for the error report.
const STDERR_TAIL: usize = 15;
const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A run at least this long resets the backoff.
const HEALTHY_RUN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoSource {
    /// x11grab of `input` (e.g. ":0.0+0,0") at the given size.
    X11 {
        input: String,
        width: u32,
        height: u32,
    },
    /// lavfi `testsrc2` (no display/GPU capture needed).
    Test { width: u32, height: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSource {
    /// A PulseAudio/PipeWire source name, captured by the audio relay.
    Pulse(String),
    /// lavfi `sine` at this frequency (test mode).
    Tone(u32),
}

/// Everything needed to build the ffmpeg command line.
#[derive(Debug, Clone)]
pub struct RecordSpec {
    pub ffmpeg: PathBuf,
    pub encoder: Encoder,
    pub video: VideoParams,
    pub source: VideoSource,
    /// Scale to this size if it differs from the capture size.
    pub output_size: Option<(u32, u32)>,
    pub desktop: Option<AudioSource>,
    pub mic: Option<AudioSource>,
    /// Mic volume / noise mode, read live by the relay (and by the test-mode graph).
    pub mic_settings: SharedMic,
    pub buffer: Buffer,
    /// How many completed segments ffmpeg keeps in its list file.
    pub list_size: u32,
    /// Wallclock (Unix seconds) that becomes t=0, for live capture. All inputs then share
    /// one clock (`-copyts`), so video and audio stay in sync however long each takes to
    /// start. Set by the supervisor right before each start.
    pub clock_base: Option<f64>,
    /// When the relay's first sample was recorded, relative to `clock_base`.
    pub audio_start: f64,
}

impl RecordSpec {
    pub fn capture_size(&self) -> (u32, u32) {
        match &self.source {
            VideoSource::X11 { width, height, .. } | VideoSource::Test { width, height } => {
                (*width, *height)
            }
        }
    }

    pub fn has_audio(&self) -> bool {
        self.desktop.is_some() || self.mic.is_some()
    }

    /// Live audio goes through the relay (one FIFO input); test tones are lavfi inputs.
    pub fn uses_relay(&self) -> bool {
        [&self.desktop, &self.mic]
            .into_iter()
            .any(|s| matches!(s, Some(AudioSource::Pulse(_))))
    }

    pub fn fifo_path(&self) -> PathBuf {
        self.buffer.dir.join("audio.fifo")
    }

    /// How far the recorded audio lags its timestamps; a save shifts it back.
    pub fn audio_delay(&self) -> f64 {
        if self.uses_relay() {
            relay::AUDIO_DELAY
        } else {
            0.0
        }
    }

    fn pulse_name(src: &Option<AudioSource>) -> Option<&str> {
        match src {
            Some(AudioSource::Pulse(n)) => Some(n),
            _ => None,
        }
    }
}

/// Build ffmpeg's arguments (without the program name).
pub fn ffmpeg_args(spec: &RecordSpec) -> Vec<String> {
    // stdin stays open (no -nostdin): we send `q` on it for a clean stop.
    let mut args = strs(&["-hide_banner", "-loglevel", "warning", "-nostats", "-y"]);
    // One shared wallclock for all inputs instead of ffmpeg zeroing each at its first
    // packet. `-itsoffset -base` keeps the numbers small (MPEG-TS timestamps wrap at 26 h,
    // and the keyframe expression counts seconds from 0).
    let offset = spec.clock_base.map(|b| format!("-{b:.3}"));
    if offset.is_some() {
        args.push("-copyts".into());
    }
    let clock = |args: &mut Vec<String>| {
        if let Some(o) = &offset {
            args.extend(strs(&["-itsoffset", o]));
        }
    };
    args.extend(spec.encoder.global_args());

    // Input 0: video.
    let fps = spec.video.fps.to_string();
    clock(&mut args);
    args.extend(video_input_args(&spec.source, &fps));

    // Input 1: the relay's mix, or 1..2: test tones.
    if spec.uses_relay() {
        // ffmpeg numbers the relay's samples from 0: place sample 0 on the shared clock.
        if spec.clock_base.is_some() {
            args.extend(strs(&["-itsoffset", &format!("{:.6}", spec.audio_start)]));
        }
        args.extend(relay_input_args(&spec.fifo_path()));
    } else {
        for src in [&spec.desktop, &spec.mic].into_iter().flatten() {
            args.extend(audio_input_args(src));
        }
    }

    // Video and audio get *separate* filter graphs: ffmpeg only starts a graph once every
    // input in it has produced a frame, so a shared graph would hold ~0.4 s of raw 1080p
    // video (~200 MB of x11grab shared memory) while PulseAudio connects.
    let mut video_chain = String::new();
    if let Some((w, h)) = spec.output_size {
        if (w, h) != spec.capture_size() {
            video_chain.push_str(&format!("scale={w}:{h}:flags=bicubic,"));
        }
    }
    video_chain.push_str(&spec.encoder.video_filter());
    // `-r` pins the output to the capture rate. Without it ffmpeg must guess x11grab's rate
    // from probed frames; a 1080p frame (8.3 MB) exceeds the 5 MB probe, the guess fails,
    // and it falls back to the 1 MHz time base as the frame rate: thousands of duplicated
    // frames, "Too many packets buffered", no segments (seen at 144 fps).
    args.extend(strs(&[
        "-map",
        "0:v",
        "-filter:v",
        &video_chain,
        "-r",
        &fps,
    ]));
    if spec.uses_relay() {
        args.extend(strs(&["-map", "1:a"]));
    } else if let Some(audio) = audio_graph(spec) {
        args.extend(strs(&["-filter_complex", &audio, "-map", "[a]"]));
    }

    // Encoders.
    args.extend(spec.encoder.codec_args(spec.video));
    if spec.has_audio() {
        args.extend(strs(&[
            "-c:a",
            "aac",
            "-b:a",
            AUDIO_BITRATE,
            "-ar",
            AUDIO_RATE,
            "-ac",
            "2",
        ]));
    }

    // Segment muxer: cut at every forced keyframe into MPEG-TS files, and keep a csv list
    // of finished segments that the daemon reads.
    let delta = format!("{:.4}", 0.5 / f64::from(spec.video.fps.max(1)));
    args.extend(strs(&[
        "-max_muxing_queue_size",
        "1024",
        "-f",
        "segment",
        "-segment_time",
        &KEYFRAME_SECONDS.to_string(),
        "-segment_time_delta",
        &delta,
        "-segment_format",
        "mpegts",
        "-segment_list",
        &spec.buffer.list_path().display().to_string(),
        "-segment_list_type",
        "csv",
        "-segment_list_size",
        &spec.list_size.to_string(),
        "-reset_timestamps",
        "0",
        &spec.buffer.segment_pattern().display().to_string(),
    ]));
    args
}

#[rustfmt::skip]
fn video_input_args(source: &VideoSource, fps: &str) -> Vec<String> {
    match source {
        VideoSource::X11 { input, width, height } => {
            let size = format!("{width}x{height}");
            // A small queue bounds x11grab's shared-memory frame pool (8 MB per 1080p
            // frame); a queue of 64 let it grow past 100 MB.
            strs(&[
                "-thread_queue_size", "4", "-f", "x11grab", "-framerate", fps,
                "-video_size", &size, "-draw_mouse", "1", "-i", input,
            ])
        }
        VideoSource::Test { width, height } => {
            let src = format!("testsrc2=size={width}x{height}:rate={fps}");
            strs(&["-re", "-f", "lavfi", "-i", &src])
        }
    }
}

/// The relay's FIFO: raw 48 kHz stereo float. Timestamps come from the sample count
/// (the relay writes exactly in real time and never drops), not from arrival times,
/// which would include however long data sat in the pipe.
#[rustfmt::skip]
fn relay_input_args(fifo: &std::path::Path) -> Vec<String> {
    strs(&[
        "-thread_queue_size", "64",
        "-f", "f32le", "-ar", AUDIO_RATE, "-ac", "2", "-i", &fifo.display().to_string(),
    ])
}

/// Test-mode audio (lavfi tones). Live sources go through the relay instead.
#[rustfmt::skip]
fn audio_input_args(src: &AudioSource) -> Vec<String> {
    match src {
        AudioSource::Pulse(_) => Vec::new(),
        AudioSource::Tone(freq) => {
            let s = format!("sine=frequency={freq}:sample_rate={AUDIO_RATE}");
            strs(&["-re", "-f", "lavfi", "-i", &s])
        }
    }
}

/// Audio part of the filter graph, producing `[a]`: everything is resampled to 48 kHz
/// stereo float; with two sources they are summed by `amix` *without* normalisation
/// (amix's default would halve each input).
fn audio_graph(spec: &RecordSpec) -> Option<String> {
    // `async=1` pads/trims to keep live audio locked to its timestamps (clock drift, xruns).
    let fmt = format!("aresample=async=1,aformat=sample_fmts=fltp:sample_rates={AUDIO_RATE}:channel_layouts=stereo");
    let vol = format!("volume={}", relay::lock(&spec.mic_settings).volume);
    match (&spec.desktop, &spec.mic) {
        (None, None) => None,
        (Some(_), None) => Some(format!("[1:a]{fmt}[a]")),
        (None, Some(_)) => Some(format!("[1:a]{fmt},{vol}[a]")),
        (Some(_), Some(_)) => Some(format!(
            "[1:a]{fmt}[desk];[2:a]{fmt},{vol}[mic];\
             [desk][mic]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[a]"
        )),
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ------------------------------------------------------------------------- supervisor

/// Notifications from the supervisor to the daemon.
#[derive(Debug, Clone)]
pub enum RecEvent {
    Started {
        pid: u32,
    },
    /// ffmpeg exited without being asked to.
    Died {
        reason: String,
        stderr_tail: Vec<String>,
        retry_in: Duration,
    },
    /// We restarted ffmpeg on purpose (e.g. the audio device changed).
    Reloading {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecState {
    Starting,
    Recording { since: Instant },
    Down { reason: String },
    Stopped,
}

/// Why the daemon is killing ffmpeg itself.
struct KillReason {
    reason: String,
    /// A deliberate restart (no backoff, not an error) rather than a failure like a stall.
    planned: bool,
}

struct Shared {
    state: RecState,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stopping: bool,
    kill: Option<KillReason>,
    /// The spec of the current (or most recent) ffmpeg run.
    current: Option<RecordSpec>,
}

pub struct Recorder {
    shared: Arc<Mutex<Shared>>,
    wake: Sender<()>,
    done: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

fn lock(m: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    // A panic while holding the lock can't leave Shared inconsistent in a harmful way.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Recorder {
    /// Spawn the supervisor thread, which starts ffmpeg and keeps it running.
    /// `make_spec` is called before every (re)start, so it can re-resolve audio devices.
    pub fn start(
        make_spec: impl FnMut() -> RecordSpec + Send + 'static,
        on_event: impl Fn(RecEvent) + Send + 'static,
    ) -> Recorder {
        let shared = Arc::new(Mutex::new(Shared {
            state: RecState::Starting,
            pid: None,
            stdin: None,
            stopping: false,
            kill: None,
            current: None,
        }));
        let (wake_tx, wake_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let sh = Arc::clone(&shared);
        // The supervisor thread is also the parent of every ffmpeg it spawns; it lives for
        // the daemon's lifetime, which matters for PR_SET_PDEATHSIG (tied to the thread).
        let thread = thread::Builder::new()
            .name("recorder".into())
            .spawn(move || {
                supervise(make_spec, &sh, &wake_rx, &on_event);
                lock(&sh).state = RecState::Stopped;
                let _ = done_tx.send(());
            })
            .ok();
        if thread.is_none() {
            lock(&shared).state = RecState::Down {
                reason: "could not start the recorder thread".into(),
            };
        }
        Recorder {
            shared,
            wake: wake_tx,
            done: done_rx,
            thread,
        }
    }

    pub fn state(&self) -> RecState {
        lock(&self.shared).state.clone()
    }

    /// The spec ffmpeg is currently running with.
    pub fn current_spec(&self) -> Option<RecordSpec> {
        lock(&self.shared).current.clone()
    }

    /// ffmpeg is stuck: kill it hard; the supervisor restarts it with backoff.
    pub fn restart(&self, reason: &str) {
        self.kill(reason, false, libc::SIGKILL);
    }

    /// Restart on purpose (new audio device...): immediately, without backoff.
    pub fn reload(&self, reason: &str) {
        self.kill(reason, true, libc::SIGTERM);
    }

    fn kill(&self, reason: &str, planned: bool, sig: libc::c_int) {
        kill_ffmpeg(&self.shared, reason, planned, sig);
    }

    /// Stop gracefully: `q` on stdin, then SIGTERM, then SIGKILL.
    pub fn stop(mut self) {
        {
            let mut sh = lock(&self.shared);
            sh.stopping = true;
            if let Some(mut stdin) = sh.stdin.take() {
                let _ = stdin.write_all(b"q\n");
            }
        }
        let _ = self.wake.send(()); // interrupt a backoff wait
        let finished = |d: Duration| self.done.recv_timeout(d).is_ok();
        if !finished(Duration::from_secs(4)) {
            log::warn!("ffmpeg did not stop after `q`; sending SIGTERM");
            if let Some(pid) = lock(&self.shared).pid {
                signal(pid, libc::SIGTERM);
            }
            if !finished(Duration::from_secs(2)) {
                log::warn!("ffmpeg did not stop after SIGTERM; killing it");
                if let Some(pid) = lock(&self.shared).pid {
                    signal(pid, libc::SIGKILL);
                }
                let _ = finished(Duration::from_secs(2));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn kill_ffmpeg(shared: &Mutex<Shared>, reason: &str, planned: bool, sig: libc::c_int) {
    let mut sh = lock(shared);
    if let Some(pid) = sh.pid {
        sh.kill = Some(KillReason {
            reason: reason.to_string(),
            planned,
        });
        signal(pid, sig);
    }
}

pub(crate) fn signal(pid: u32, sig: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        // SAFETY: kill(2) has no memory-safety preconditions.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn supervise(
    mut make_spec: impl FnMut() -> RecordSpec,
    shared: &Arc<Mutex<Shared>>,
    wake: &Receiver<()>,
    on_event: &dyn Fn(RecEvent),
) {
    let mut backoff = BACKOFF_START;
    loop {
        if lock(shared).stopping {
            return;
        }
        let mut spec = make_spec();
        if matches!(spec.source, VideoSource::X11 { .. }) {
            spec.clock_base = Some(unix_now());
        }
        // Each run starts with an empty buffer, so segments never mix runs.
        spec.buffer.clear();
        // The audio relay runs exactly as long as this ffmpeg; it starts first so its
        // start time can go on ffmpeg's command line.
        let relay = spec.uses_relay().then(|| {
            let fifo = spec.fifo_path();
            if let Err(e) = relay::make_fifo(&fifo) {
                log::warn!("could not create {}: {e}", fifo.display());
            }
            let sh = Arc::clone(shared);
            Relay::start(
                &fifo,
                RecordSpec::pulse_name(&spec.desktop),
                RecordSpec::pulse_name(&spec.mic),
                Arc::clone(&spec.mic_settings),
                Box::new(move |why: &str| {
                    log::warn!("restarting the recording: {why}");
                    kill_ffmpeg(&sh, why, true, libc::SIGTERM);
                }),
            )
        });
        if let (Some(r), Some(base)) = (&relay, spec.clock_base) {
            spec.audio_start = r.t0 - base;
        }
        let args = ffmpeg_args(&spec);
        log::debug!("ffmpeg {}", shell_words(&args));
        {
            let mut sh = lock(shared);
            sh.state = RecState::Starting;
            sh.current = Some(spec.clone());
        }
        let started = Instant::now();

        let outcome = match spawn_ffmpeg(&spec.ffmpeg, &args) {
            Err(e) => (format!("could not start ffmpeg: {e}"), Vec::new(), false),
            Ok(mut child) => {
                let pid = child.id();
                let tail = Arc::new(Mutex::new(VecDeque::new()));
                let reader = child.stderr.take().map(|err| {
                    let tail = Arc::clone(&tail);
                    thread::spawn(move || read_stderr(err, &tail))
                });
                {
                    let mut sh = lock(shared);
                    sh.pid = Some(pid);
                    sh.stdin = child.stdin.take();
                    sh.kill = None;
                    sh.state = RecState::Recording { since: started };
                    // Raced with stop(): ask this fresh ffmpeg to quit too.
                    if sh.stopping {
                        if let Some(mut stdin) = sh.stdin.take() {
                            let _ = stdin.write_all(b"q\n");
                        }
                    }
                }
                on_event(RecEvent::Started { pid });
                let status = child.wait();
                let kill = {
                    let mut sh = lock(shared);
                    sh.pid = None;
                    sh.stdin = None;
                    sh.kill.take()
                };
                if let Some(r) = reader {
                    let _ = r.join();
                }
                let tail: Vec<String> = lock_tail(&tail).iter().cloned().collect();
                match kill {
                    Some(k) => (k.reason, tail, k.planned),
                    None => {
                        let reason = match status {
                            Ok(s) => format!("ffmpeg exited unexpectedly ({s})"),
                            Err(e) => format!("lost track of ffmpeg: {e}"),
                        };
                        (reason, tail, false)
                    }
                }
            }
        };
        if let Some(r) = relay {
            r.stop();
        }
        let (reason, tail, planned) = outcome;

        if lock(shared).stopping {
            return;
        }
        if planned {
            on_event(RecEvent::Reloading { reason });
            continue;
        }
        if started.elapsed() >= HEALTHY_RUN {
            backoff = BACKOFF_START;
        }
        lock(shared).state = RecState::Down {
            reason: reason.clone(),
        };
        on_event(RecEvent::Died {
            reason,
            stderr_tail: tail,
            retry_in: backoff,
        });
        match wake.recv_timeout(backoff) {
            Err(RecvTimeoutError::Timeout) => {}
            // Woken by stop() (or the Recorder was dropped).
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn spawn_ffmpeg(ffmpeg: &PathBuf, args: &[String]) -> std::io::Result<Child> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // If the daemon dies (even SIGKILL), ffmpeg gets SIGTERM instead of filling the tmpfs
    // forever on its own.
    die_with_parent(&mut cmd);
    cmd.spawn()
}

fn lock_tail(t: &Mutex<VecDeque<String>>) -> MutexGuard<'_, VecDeque<String>> {
    t.lock().unwrap_or_else(|p| p.into_inner())
}

fn read_stderr(err: impl std::io::Read, tail: &Mutex<VecDeque<String>>) {
    for line in BufReader::new(err).lines() {
        let Ok(line) = line else { break };
        let line = line.trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        log::debug!("ffmpeg: {line}");
        let mut t = lock_tail(tail);
        if t.len() == STDERR_TAIL {
            t.pop_front();
        }
        t.push_back(line);
    }
}

/// Quote args for logging so the command can be copy-pasted into a shell.
pub fn shell_words(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=+,%".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(encoder: Encoder) -> RecordSpec {
        RecordSpec {
            ffmpeg: "ffmpeg".into(),
            encoder,
            video: VideoParams {
                fps: 60,
                bitrate_bps: 20_000_000,
                nvenc_lookahead: 0,
                nvenc_bframes: 2,
            },
            source: VideoSource::X11 {
                input: ":0.0+0,0".into(),
                width: 1920,
                height: 1080,
            },
            output_size: None,
            desktop: Some(AudioSource::Pulse("sink.monitor".into())),
            mic: Some(AudioSource::Pulse("mic".into())),
            mic_settings: Arc::new(Mutex::new(relay::MicSettings { volume: 1.5 })),
            buffer: Buffer::new("/run/user/1000/clipper".into()),
            list_size: 25,
            clock_base: Some(1_796_597_810.25),
            audio_start: 0.0125,
        }
    }

    fn inputs(a: &[String]) -> Vec<&String> {
        a.windows(2)
            .filter(|w| w[0] == "-i")
            .map(|w| &w[1])
            .collect()
    }

    fn pos(a: &[String], s: &str) -> usize {
        a.iter()
            .position(|x| x == s)
            .unwrap_or_else(|| panic!("{s} missing"))
    }

    fn after<'a>(a: &'a [String], key: &str) -> &'a str {
        &a[pos(a, key) + 1]
    }

    #[test]
    fn x11_nvenc_full_command() {
        let a = ffmpeg_args(&spec(Encoder::Nvenc));
        assert!(!a.contains(&"-nostdin".to_string()));
        // Inputs in order: x11grab, then the relay's mix of desktop + mic.
        assert_eq!(
            inputs(&a),
            [":0.0+0,0", "/run/user/1000/clipper/audio.fifo"]
        );
        // One shared clock: -copyts, and the same offset right before both inputs.
        assert!(pos(&a, "-copyts") < pos(&a, "-i"));
        let offsets: Vec<usize> = (0..a.len()).filter(|&i| a[i] == "-itsoffset").collect();
        assert_eq!(offsets.len(), 2);
        assert_eq!(a[offsets[0] + 1], "-1796597810.250");
        assert!(offsets[0] < pos(&a, "x11grab"));
        // The relay's samples are counted from 0: sample 0 is 12.5 ms after the base.
        assert_eq!(a[offsets[1] + 1], "0.012500");
        assert!(offsets[1] > pos(&a, ":0.0+0,0") && offsets[1] < pos(&a, "f32le"));
        assert!(!a.contains(&"-use_wallclock_as_timestamps".to_string()));
        assert_eq!(after(&a, "-ac"), "2");
        assert_eq!(after(&a, "-video_size"), "1920x1080");
        assert_eq!(after(&a, "-framerate"), "60");
        assert_eq!(after(&a, "-draw_mouse"), "1");
        assert_eq!(after(&a, "-filter:v"), "format=bgr0");
        assert_eq!(after(&a, "-map"), "0:v");
        assert_eq!(after(&a, "-thread_queue_size"), "4"); // x11grab's
                                                          // No ffmpeg-side mixing or pulse input any more.
        assert!(!a.contains(&"-filter_complex".to_string()));
        assert!(!a.contains(&"pulse".to_string()));
        assert!(a.windows(2).any(|w| w == ["-map", "1:a"]));
        assert_eq!(after(&a, "-c:v"), "h264_nvenc");
        assert_eq!(after(&a, "-c:a"), "aac");
        assert_eq!(after(&a, "-b:a"), "160k");
        assert_eq!(after(&a, "-f"), "x11grab");
        assert_eq!(after(&a, "-segment_time"), "1");
        // Output rate pinned to the capture rate (see ffmpeg_args).
        assert_eq!(after(&a, "-r"), "60");
        assert_eq!(after(&a, "-segment_format"), "mpegts");
        assert_eq!(after(&a, "-segment_list_type"), "csv");
        assert_eq!(after(&a, "-segment_list_size"), "25");
        assert_eq!(
            after(&a, "-segment_list"),
            "/run/user/1000/clipper/segments.csv"
        );
        assert_eq!(a.last().unwrap(), "/run/user/1000/clipper/seg_%08d.ts");
        // Codec options come after the inputs and before the muxer.
        assert!(pos(&a, "-c:v") > pos(&a, "1:a"));
        assert!(pos(&a, "-c:v") < pos(&a, "segment"));
    }

    #[test]
    fn vaapi_device_before_inputs() {
        let a = ffmpeg_args(&spec(Encoder::Vaapi {
            device: "/dev/dri/renderD128".into(),
            gpu_convert: true,
        }));
        assert!(pos(&a, "-vaapi_device") < pos(&a, "-i"));
        assert_eq!(
            after(&a, "-filter:v"),
            "format=bgr0,hwupload,scale_vaapi=format=nv12"
        );
    }

    #[test]
    fn x264_and_scaling() {
        let mut s = spec(Encoder::X264);
        s.output_size = Some((1280, 720));
        let a = ffmpeg_args(&s);
        assert_eq!(
            after(&a, "-filter:v"),
            "scale=1280:720:flags=bicubic,format=yuv420p"
        );
        assert_eq!(after(&a, "-c:v"), "libx264");

        // Same size as capture: no scaler.
        s.output_size = Some((1920, 1080));
        assert_eq!(after(&ffmpeg_args(&s), "-filter:v"), "format=yuv420p");
    }

    #[test]
    fn audio_variants() {
        let mut s = spec(Encoder::Nvenc);
        // Either source alone still goes through the relay (one input).
        s.mic = None;
        assert!(s.uses_relay());
        assert_eq!(inputs(&ffmpeg_args(&s)).len(), 2);
        assert!(s.audio_delay() > 0.0);
        s.desktop = None;
        s.mic = Some(AudioSource::Pulse("mic".into()));
        assert_eq!(RecordSpec::pulse_name(&s.mic), Some("mic"));
        assert_eq!(inputs(&ffmpeg_args(&s)).len(), 2);

        // No audio at all: no audio input, map or codec; the clock is still shared.
        s.mic = None;
        assert!(!s.uses_relay());
        assert_eq!(s.audio_delay(), 0.0);
        let a = ffmpeg_args(&s);
        assert_eq!(inputs(&a), [":0.0+0,0"]);
        assert!(!a.contains(&"-c:a".to_string()));
        assert!(!a.contains(&"-filter:a".to_string()));
        assert!(!a.contains(&"-filter_complex".to_string()));
        assert_eq!(after(&a, "-filter:v"), "format=bgr0");
        assert!(a.contains(&"-copyts".to_string()));
    }

    #[test]
    fn test_source_uses_lavfi_in_realtime() {
        let mut s = spec(Encoder::X264);
        s.source = VideoSource::Test {
            width: 1280,
            height: 720,
        };
        s.desktop = Some(AudioSource::Tone(440));
        s.mic = Some(AudioSource::Tone(660));
        s.clock_base = None; // the supervisor only sets it for x11grab
        let a = ffmpeg_args(&s);
        assert!(!a.contains(&"-copyts".to_string()));
        assert!(!a.contains(&"-itsoffset".to_string()));
        assert!(!s.uses_relay());
        assert_eq!(s.audio_delay(), 0.0);
        let g = after(&a, "-filter_complex");
        assert!(
            g.contains("amix=inputs=2") && g.contains("normalize=0"),
            "{g}"
        );
        assert!(g.contains("volume=1.5[mic]"), "{g}");
        let inputs: Vec<&String> = a
            .windows(2)
            .filter(|w| w[0] == "-i")
            .map(|w| &w[1])
            .collect();
        assert_eq!(
            inputs,
            [
                "testsrc2=size=1280x720:rate=60",
                "sine=frequency=440:sample_rate=48000",
                "sine=frequency=660:sample_rate=48000"
            ]
        );
        assert_eq!(a.iter().filter(|x| *x == "-re").count(), 3);
        assert!(!a.contains(&"x11grab".to_string()));
        assert!(!a.contains(&"pulse".to_string()));
    }

    #[test]
    fn shell_quoting() {
        let a = strs(&[
            "-i",
            ":0.0+0,0",
            "-filter_complex",
            "[0:v]format=bgr0[v]",
            "it's",
        ]);
        assert_eq!(
            shell_words(&a),
            r"-i :0.0+0,0 -filter_complex '[0:v]format=bgr0[v]' 'it'\''s'"
        );
    }
}
