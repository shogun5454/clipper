//! The audio relay: Clipper captures desktop audio and the mic itself (`parec`), mixes
//! them on a steady clock and feeds ffmpeg ONE stereo stream through a FIFO.
//!
//! Why not ffmpeg's `pulse` inputs + `amix` (as before)? Measured on ffmpeg 6.1:
//! - ffmpeg zeroes each input's clock at its first packet, and `amix` lines inputs up by
//!   sample count. A mic that takes 0.3 s to wake from suspend stays 0.3 s out of sync
//!   for the whole run.
//! - ffmpeg's single-threaded scheduler stops reading video while the lowest-timestamp
//!   output (audio) waits for data. Bursty or lagging pulse audio therefore stalled
//!   x11grab: 1080p60 with desktop + mic captured only 25-45 real fps (duplicates filled
//!   the gaps), 1080p144 only 15-55%.
//!
//! Here the relay opens the FIFO itself *before* ffmpeg starts (the pipe is enlarged to
//! hold ffmpeg's startup) and writes a 10.67 ms chunk every 10.67 ms from a known
//! wallclock time `t0`, with silence for a source that has no data yet. ffmpeg numbers
//! the samples and the recorder places sample 0 at `t0` on the shared clock, so audio
//! timestamps are exact and never lag the video: the video is never held back. (Stamping
//! on arrival instead was measured ~0.4 s off: data sits in the pipe before ffmpeg reads
//! it.) The audio content runs [`AUDIO_DELAY`] behind its timestamps (capture latency);
//! a save shifts it back, so clips are in sync.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::process::{die_with_parent, find_in_path};

pub const RATE: u32 = 48_000;
/// Frames per write. 512 stereo f32 frames = 4096 bytes = PIPE_BUF, so each write is
/// atomic (all or nothing) and is exactly one packet of ffmpeg's raw PCM demuxer.
pub const CHUNK: usize = 512;
const CHUNK_BYTES: usize = CHUNK * 2 * 4;
/// Backlog each source keeps after every chunk taken (absorbs delivery jitter): 20 ms.
const SLACK: usize = 960;
/// How far the audio content lags its timestamps in the buffer, in seconds: the feed
/// backlog (~20 ms), parec's delivery and AAC's 1024-sample priming (players play it).
/// Measured 2026-12-07 with clicks into null sinks, against the wallclock their samples
/// arrived at: 58-62 ms at 60 and 144 fps, desktop and mic within 2 ms of each other.
/// A save shifts the audio back by this much.
pub const AUDIO_DELAY: f64 = 0.060;
/// Allowed difference between the wallclock and the sample clock before restarting.
const MAX_CLOCK_SKEW: f64 = 0.5;
/// Chunks the mixer may be behind and still catch up (~1 s).
const MAX_CATCH_UP: u64 = 94;
/// Chunks kept while ffmpeg is not reading (~5 s; the pipe itself holds ~2.7 s more).
const MAX_PENDING: usize = 470;
/// Pipe size requested for the FIFO: ~2.7 s of audio, so ffmpeg's startup (it opens the
/// FIFO after the relay has started) loses nothing.
const PIPE_SIZE: libc::c_int = 1 << 20;
/// parec's requested latency.
const PAREC_LATENCY_MS: u32 = 10;
/// The backlog drifts by clock differences between sound card and system clock; it is
/// checked over this many chunks (~1 s) and corrected by one frame per chunk.
const WINDOW: u32 = 94;
/// Allowed excess over the target backlog before dropping frames: 20 ms.
const TOLERANCE: usize = 960;
/// More excess than this (e.g. after a stall) is dropped at once: 100 ms.
const RESYNC: usize = 4_800;

/// Mic settings the relay reads live (the daemon updates them on config changes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicSettings {
    pub volume: f32,
}

pub type SharedMic = Arc<Mutex<MicSettings>>;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One source's queue between its reader and the mixer: keeps a small, steady backlog.
/// Pure logic (no I/O) so it can be tested.
#[derive(Debug)]
pub struct Feed {
    channels: usize,
    buf: VecDeque<f32>,
    /// Backlog (frames) to keep after each take.
    target: usize,
    /// False until the backlog first reaches the target (and after an underrun).
    running: bool,
    window_min: usize,
    ticks: u32,
    /// Pending corrections, one frame per chunk.
    drop: usize,
    stretch: usize,
}

impl Feed {
    pub fn new(channels: usize, target: usize) -> Feed {
        Feed {
            channels,
            buf: VecDeque::new(),
            target,
            running: false,
            window_min: usize::MAX,
            ticks: 0,
            drop: 0,
            stretch: 0,
        }
    }

    pub fn frames(&self) -> usize {
        self.buf.len() / self.channels
    }

    pub fn push(&mut self, samples: &[f32]) {
        self.buf.extend(samples);
        // Never hold more than ~0.5 s (the mixer stopped taking, e.g. ffmpeg is gone).
        let max = (self.target + RATE as usize / 2) * self.channels;
        if self.buf.len() > max {
            let excess = self.buf.len() - (self.target + CHUNK) * self.channels;
            self.buf.drain(..excess);
        }
    }

    /// Fill `out` (CHUNK frames) with the next audio, or silence while (re)starting.
    pub fn take(&mut self, out: &mut [f32]) {
        let ch = self.channels;
        debug_assert_eq!(out.len(), CHUNK * ch);
        let avail = self.frames();
        if !self.running {
            if avail < self.target + CHUNK {
                out.fill(0.0);
                return;
            }
            self.running = true;
            self.window_min = usize::MAX;
            self.ticks = 0;
        }
        let need = if self.drop > 0 {
            CHUNK + 1
        } else if self.stretch > 0 {
            CHUNK - 1
        } else {
            CHUNK
        };
        if avail < need {
            // Underrun (device stalled or gone): play what is left, then start over.
            for (o, s) in out.iter_mut().zip(self.buf.drain(..)) {
                *o = s;
            }
            out[avail * ch..].fill(0.0);
            self.running = false;
            self.drop = 0;
            self.stretch = 0;
            return;
        }
        let copied = need.min(CHUNK);
        for (o, s) in out.iter_mut().zip(self.buf.drain(..copied * ch)) {
            *o = s;
        }
        if need > CHUNK {
            self.buf.drain(..ch); // drop one frame
            self.drop -= 1;
        } else if need < CHUNK {
            // Repeat the last frame once.
            let (head, last) = out.split_at_mut((CHUNK - 1) * ch);
            last.copy_from_slice(&head[(CHUNK - 2) * ch..]);
            self.stretch -= 1;
        }
        self.window_min = self.window_min.min(avail - need);
        self.ticks += 1;
        if self.ticks >= WINDOW {
            let low = self.window_min;
            if self.drop == 0 && self.stretch == 0 {
                if low > self.target + RESYNC {
                    let excess = (low - self.target) * ch;
                    self.buf.drain(..excess);
                } else if low > self.target + TOLERANCE {
                    self.drop = low - self.target;
                } else if low < self.target / 2 {
                    self.stretch = self.target - low;
                }
            }
            self.window_min = usize::MAX;
            self.ticks = 0;
        }
    }
}

/// A running relay: reader threads (one parec each) and the mixer thread.
pub struct Relay {
    stop: Arc<AtomicBool>,
    /// (stopped, pids of running parec processes)
    children: Arc<Mutex<(bool, Vec<u32>)>>,
    threads: Vec<JoinHandle<()>>,
    /// Unix time of the stream's first sample. ffmpeg numbers samples from 0, so the
    /// recorder passes this as the input's offset.
    pub t0: f64,
}

impl Relay {
    /// Start capturing `desktop` (a source name, stereo) and `mic` (mono) and writing the
    /// mix into `fifo` (which must exist) from now on; start ffmpeg after this. Never
    /// fails: anything missing is silence. `on_clock_jump` is called (from the mixer
    /// thread) if the stream can no longer follow the wallclock; recording must restart.
    pub fn start(
        fifo: &Path,
        desktop: Option<&str>,
        mic: Option<&str>,
        settings: SharedMic,
        on_clock_jump: Box<dyn Fn(&str) + Send>,
    ) -> Relay {
        let stop = Arc::new(AtomicBool::new(false));
        let children = Arc::new(Mutex::new((false, Vec::new())));
        let mut threads = Vec::new();
        let parec = find_in_path("parec");
        if parec.is_none() && (desktop.is_some() || mic.is_some()) {
            log::warn!(
                "parec not found: recording without audio (install pulseaudio-utils; \
                 see `clipper doctor`)"
            );
        }
        let mut spawn_reader = |name: &str, channels: usize, is_mic: bool| {
            let feed = Arc::new(Mutex::new(Feed::new(channels, SLACK)));
            if let Some(parec) = parec.clone() {
                let r = Reader {
                    parec,
                    device: name.to_string(),
                    channels,
                    feed: Arc::clone(&feed),
                    is_mic,
                    stop: Arc::clone(&stop),
                    children: Arc::clone(&children),
                };
                match thread::Builder::new()
                    .name(if is_mic { "relay-mic" } else { "relay-desktop" }.into())
                    .spawn(move || r.run())
                {
                    Ok(t) => threads.push(t),
                    Err(e) => log::warn!("could not start the audio reader for {name}: {e}"),
                }
            }
            feed
        };
        let desk_feed = desktop.map(|d| spawn_reader(d, 2, false));
        let mic_feed = mic.map(|m| spawn_reader(m, 1, true));
        let t0 = Instant::now();
        let t0_wall = SystemTime::now();
        match open_fifo(fifo) {
            Ok(file) => {
                let mixer = Mixer {
                    fifo: file,
                    desktop: desk_feed,
                    mic: mic_feed,
                    settings,
                    stop: Arc::clone(&stop),
                    t0,
                    t0_wall,
                    on_clock_jump,
                };
                match thread::Builder::new()
                    .name("relay-mixer".into())
                    .spawn(move || mixer.run())
                {
                    Ok(t) => threads.push(t),
                    Err(e) => log::warn!("could not start the audio mixer: {e}"),
                }
            }
            Err(e) => log::warn!("could not open {}: {e}", fifo.display()),
        }
        Relay {
            stop,
            children,
            threads,
            t0: t0_wall
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
        }
    }

    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let mut c = lock(&self.children);
            c.0 = true;
            for pid in &c.1 {
                crate::recorder::signal(*pid, libc::SIGTERM);
            }
        }
        for t in self.threads {
            let _ = t.join();
        }
    }
}

/// Record from `device` for `secs` with parec, the way the relay does; returns how many
/// seconds of audio arrived (for `clipper doctor`).
pub fn probe(device: &str, secs: f64) -> std::io::Result<f64> {
    let parec = find_in_path("parec")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "parec not found"))?;
    let mut child = Command::new(parec)
        .arg(format!("--device={device}"))
        .args(["--raw", "--format=float32le", "--channels=1"])
        .arg(format!("--rate={RATE}"))
        .arg(format!("--latency-msec={PAREC_LATENCY_MS}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let total = Arc::new(Mutex::new(0usize));
    let reader = child.stdout.take().map(|mut out| {
        let total = Arc::clone(&total);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                *lock(&total) += n;
            }
        })
    });
    thread::sleep(Duration::from_secs_f64(secs));
    let got = *lock(&total);
    let _ = child.kill();
    let _ = child.wait();
    if let Some(r) = reader {
        let _ = r.join();
    }
    Ok(got as f64 / 4.0 / f64::from(RATE))
}

/// Open our end of the FIFO read-write: on Linux that never blocks (we are a reader
/// too, so it doesn't wait for ffmpeg), and writes never fail with EPIPE. Non-blocking,
/// so a slow ffmpeg can't stall the mixer. The pipe is enlarged to hold ffmpeg's startup.
fn open_fifo(path: &Path) -> std::io::Result<File> {
    use std::os::fd::AsRawFd;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    // SAFETY: fcntl on a valid fd; failure only means a smaller pipe.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE_SIZE) } < 0 {
        log::debug!(
            "could not enlarge the audio pipe: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(file)
}

/// Create the FIFO ffmpeg reads the audio from (replacing any old file).
pub fn make_fifo(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let _ = std::fs::remove_file(path);
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c is a valid NUL-terminated path.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

struct Reader {
    parec: PathBuf,
    device: String,
    channels: usize,
    feed: Arc<Mutex<Feed>>,
    is_mic: bool,
    stop: Arc<AtomicBool>,
    children: Arc<Mutex<(bool, Vec<u32>)>>,
}

impl Reader {
    fn run(self) {
        let mut cmd = Command::new(&self.parec);
        cmd.arg(format!("--device={}", self.device))
            .arg("--raw")
            .arg("--format=float32le")
            .arg(format!("--rate={RATE}"))
            .arg(format!("--channels={}", self.channels))
            .arg(format!("--latency-msec={PAREC_LATENCY_MS}"))
            .arg("--client-name=Clipper")
            .arg(if self.is_mic {
                "--stream-name=microphone"
            } else {
                "--stream-name=desktop audio"
            })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // parec belongs to this thread, which lives until the relay stops.
        die_with_parent(&mut cmd);
        let mut child = {
            let mut c = lock(&self.children);
            if c.0 {
                return;
            }
            match cmd.spawn() {
                Ok(child) => {
                    c.1.push(child.id());
                    child
                }
                Err(e) => {
                    log::warn!("could not start parec for {}: {e}", self.device);
                    return;
                }
            }
        };
        if let Some(out) = child.stdout.take() {
            self.pump(out);
        }
        let _ = child.kill();
        let _ = child.wait();
        if !self.stop.load(Ordering::SeqCst) {
            log::warn!("audio capture from {} stopped", self.device);
        }
    }

    fn pump(&self, mut out: impl Read) {
        let mut bytes = vec![0u8; 16 * 1024];
        let mut have = 0usize; // bytes carried over (an incomplete sample)
        let mut samples: Vec<f32> = Vec::with_capacity(4096);
        loop {
            let n = match out.read(&mut bytes[have..]) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let total = have + n;
            let whole = total / 4 * 4;
            samples.clear();
            samples.extend(
                bytes[..whole]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b)),
            );
            bytes.copy_within(whole..total, 0);
            have = total - whole;
            lock(&self.feed).push(&samples);
        }
    }
}

struct Mixer {
    fifo: File,
    desktop: Option<Arc<Mutex<Feed>>>,
    mic: Option<Arc<Mutex<Feed>>>,
    settings: SharedMic,
    stop: Arc<AtomicBool>,
    /// When sample 0 was due, on both clocks.
    t0: Instant,
    t0_wall: SystemTime,
    on_clock_jump: Box<dyn Fn(&str) + Send>,
}

impl Mixer {
    fn run(mut self) {
        let tick = CHUNK as f64 / f64::from(RATE);
        let mut chunks: u64 = 0; // produced so far; chunk n holds samples from t0 + n*tick
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        let mut desk = vec![0.0f32; CHUNK * 2];
        let mut mic = vec![0.0f32; CHUNK];
        let mut overflowed = false;
        while !self.stop.load(Ordering::SeqCst) {
            let elapsed = self.t0.elapsed().as_secs_f64();
            // Sample positions are timestamps (ffmpeg counts samples), so the stream must
            // follow the wallclock exactly. Suspend/resume or a clock step breaks that:
            // ask for a restart (fresh buffer) instead of recording out of sync.
            let wall = SystemTime::now()
                .duration_since(self.t0_wall)
                .map(|d| d.as_secs_f64())
                .unwrap_or(-1.0);
            if (wall - elapsed).abs() > MAX_CLOCK_SKEW {
                (self.on_clock_jump)("the system clock jumped (suspend/resume?)");
                return;
            }
            let due = (elapsed / tick) as u64 + 1;
            if due.saturating_sub(chunks) > MAX_CATCH_UP {
                (self.on_clock_jump)("the audio mixer was not scheduled for over a second");
                return;
            }
            while chunks < due {
                match &self.desktop {
                    Some(f) => lock(f).take(&mut desk),
                    None => desk.fill(0.0),
                }
                match &self.mic {
                    Some(f) => lock(f).take(&mut mic),
                    None => mic.fill(0.0),
                }
                let volume = lock(&self.settings).volume;
                let mut bytes = vec![0u8; CHUNK_BYTES];
                mix(&desk, &mic, volume, &mut bytes);
                pending.push_back(bytes);
                chunks += 1;
            }
            // Writes of PIPE_BUF bytes are atomic: all or nothing.
            while let Some(front) = pending.front() {
                match self.fifo.write(front) {
                    Ok(_) => {
                        pending.pop_front();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        log::warn!("audio relay: writing to ffmpeg failed: {e}");
                        return;
                    }
                }
            }
            if pending.len() > MAX_PENDING {
                // ffmpeg has not read for seconds (the stall watchdog restarts it).
                if !overflowed {
                    log::warn!("audio relay: ffmpeg is not reading; dropping audio");
                    overflowed = true;
                }
                pending.drain(..pending.len() - MAX_PENDING);
            }
            let next = self.t0 + Duration::from_secs_f64(chunks as f64 * tick);
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            }
        }
    }
}

/// Desktop (interleaved stereo) + mic (mono, in the centre at full level) → f32le bytes.
fn mix(desk: &[f32], mic: &[f32], volume: f32, out: &mut [u8]) {
    for (i, m) in mic.iter().enumerate() {
        let m = m * volume;
        let l = desk[2 * i] + m;
        let r = desk[2 * i + 1] + m;
        out[8 * i..8 * i + 4].copy_from_slice(&l.to_le_bytes());
        out[8 * i + 4..8 * i + 8].copy_from_slice(&r.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(start: usize, frames: usize) -> Vec<f32> {
        (start..start + frames).map(|i| i as f32).collect()
    }

    #[test]
    fn silent_until_the_backlog_is_there_then_continuous() {
        let mut f = Feed::new(1, 1000);
        let mut out = vec![1.0; CHUNK];
        f.push(&ramp(0, 1000));
        f.take(&mut out);
        assert!(out.iter().all(|s| *s == 0.0), "still warming up");
        f.push(&ramp(1000, 600));
        f.take(&mut out);
        assert_eq!(out, ramp(0, CHUNK), "starts at the oldest sample");
        f.push(&ramp(1600, CHUNK));
        f.take(&mut out);
        assert_eq!(out, ramp(CHUNK, CHUNK), "no gap, no repeat");
        assert_eq!(f.frames(), 1600 + CHUNK - 2 * CHUNK);
    }

    #[test]
    fn underrun_plays_the_rest_then_warms_up_again() {
        let mut f = Feed::new(2, 0);
        let mut out = vec![0.0; CHUNK * 2];
        f.push(&ramp(0, (CHUNK + 10) * 2));
        f.take(&mut out); // running
        f.take(&mut out); // only 10 frames left
        assert_eq!(&out[..20], &ramp(CHUNK * 2, 20)[..]);
        assert!(out[20..].iter().all(|s| *s == 0.0));
        assert_eq!(f.frames(), 0);
        f.push(&ramp(0, 100));
        f.take(&mut out);
        assert!(
            out.iter().all(|s| *s == 0.0),
            "waits for a full chunk again"
        );
    }

    /// Feed in exactly real time, but with the sound card's clock 0.1% fast or slow: the
    /// backlog stays near the target and every output sample is a real input sample, at
    /// most one frame dropped or repeated per chunk.
    #[test]
    fn clock_drift_is_absorbed_smoothly() {
        for ppm in [-1000i64, 1000] {
            let target = 960;
            let mut f = Feed::new(1, target);
            let mut out = vec![0.0; CHUNK];
            let mut produced = 0usize;
            let mut last: Option<f32> = None;
            let chunks = 94 * 60; // a minute
            for n in 1..=chunks {
                let due = (n * CHUNK) as i64 * (1_000_000 + ppm) / 1_000_000 + 2000;
                let due = due as usize;
                if due > produced {
                    f.push(&ramp(produced, due - produced));
                    produced = due;
                }
                f.take(&mut out);
                if n > 10 {
                    for s in &out {
                        if let Some(p) = last {
                            let step = s - p;
                            assert!((0.0..=2.0).contains(&step), "{ppm}: jump {p} -> {s}");
                        }
                        last = Some(*s);
                    }
                }
            }
            let backlog = f.frames();
            assert!(
                backlog >= target / 2 && backlog <= target + TOLERANCE + CHUNK,
                "{ppm}: backlog {backlog}"
            );
        }
    }

    #[test]
    fn big_backlog_is_dropped_at_once() {
        let target = 960;
        let mut f = Feed::new(1, target);
        let mut out = vec![0.0; CHUNK];
        f.push(&ramp(0, target + CHUNK));
        f.take(&mut out);
        // A stall delivered 300 ms at once.
        f.push(&ramp(target + CHUNK, 14_400));
        // Corrected within two ~1 s windows (the first one still saw the old low point).
        for _ in 0..2 * WINDOW {
            f.push(&ramp(0, CHUNK));
            f.take(&mut out);
        }
        assert!(f.frames() < target + TOLERANCE + CHUNK, "{}", f.frames());
    }

    #[test]
    fn mixing_puts_the_mic_in_the_centre() {
        let desk = [0.1, -0.2, 0.3, 0.4];
        let mic = [0.5, -0.5];
        let mut out = [0u8; 16];
        mix(&desk, &mic, 2.0, &mut out);
        let v: Vec<f32> = out
            .chunks(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        for (got, want) in v.iter().zip([1.1, 0.8, -0.7, -0.6]) {
            assert!((got - want).abs() < 1e-6, "{v:?}");
        }
        assert_eq!(CHUNK_BYTES, 4096, "one atomic pipe write");
    }
}
