//! Desktop notifications (D-Bus via notify-rust) and the "clip saved" sound.
//!
//! Notifications are sent from a worker thread: a D-Bus call can block for a long time
//! (e.g. while the bus tries to activate a missing notification daemon) and must never
//! stall the daemon's main loop. Without a notification daemon we log once and go on.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::process::find_in_path;

const APP_NAME: &str = "Clipper";
const ICON: &str = "media-record";
const SHUTTER_SOUND: &str = "/usr/share/sounds/freedesktop/stereo/camera-shutter.oga";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Routine success ("Clip saved"): short timeout.
    Info,
    /// Something degraded but Clipper keeps working.
    Warning,
    /// Something failed (save failed, recording down).
    Error,
}

struct Message {
    summary: String,
    body: String,
    level: Level,
}

/// Cheap to clone; all clones share one worker thread.
#[derive(Clone)]
pub struct Notifier {
    inner: Arc<Inner>,
}

struct Inner {
    tx: Mutex<Option<Sender<Message>>>,
    /// Signalled by the worker when it has drained its queue and exited.
    done: Mutex<Option<Receiver<()>>>,
    sound: Mutex<Option<Sound>>,
    /// Keys of `send_once` messages already shown.
    once: Mutex<HashSet<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Notifier {
    /// `notify` is the config switch. `sound_dir` is `Some(tmpfs dir)` to enable the save
    /// sound (the generated chime is written there).
    pub fn new(notify: bool, sound_dir: Option<&Path>) -> Notifier {
        let (tx, done) = if notify {
            spawn_worker().unzip()
        } else {
            (None, None)
        };
        Notifier {
            inner: Arc::new(Inner {
                tx: Mutex::new(tx),
                done: Mutex::new(done),
                sound: Mutex::new(sound_dir.and_then(Sound::prepare)),
                once: Mutex::new(HashSet::new()),
            }),
        }
    }

    pub fn send(&self, level: Level, summary: impl Into<String>, body: impl Into<String>) {
        if let Some(tx) = lock(&self.inner.tx).as_ref() {
            let _ = tx.send(Message {
                summary: summary.into(),
                body: body.into(),
                level,
            });
        }
    }

    /// Like `send`, but only the first time for a given `key` (per daemon run).
    pub fn send_once(
        &self,
        key: &str,
        level: Level,
        summary: impl Into<String>,
        body: impl Into<String>,
    ) {
        if lock(&self.inner.once).insert(key.to_string()) {
            self.send(level, summary, body);
        }
    }

    pub fn play_save_sound(&self) {
        if let Some(s) = lock(&self.inner.sound).as_ref() {
            s.play();
        }
    }

    /// Apply changed `notify` / `sound` settings while running.
    pub fn configure(&self, notify: bool, sound_dir: Option<&Path>) {
        {
            let mut tx = lock(&self.inner.tx);
            if !notify {
                drop(tx.take()); // the worker finishes its queue and exits
            } else if tx.is_none() {
                if let Some((t, done)) = spawn_worker() {
                    *tx = Some(t);
                    *lock(&self.inner.done) = Some(done);
                }
            }
        }
        *lock(&self.inner.sound) = sound_dir.and_then(Sound::prepare);
    }

    /// Deliver what's queued (waiting at most `timeout`) and stop. Later sends are dropped.
    /// Needed before the process exits, or the last notification may never be sent.
    pub fn close(&self, timeout: Duration) {
        drop(lock(&self.inner.tx).take());
        if let Some(done) = lock(&self.inner.done).take() {
            let _ = done.recv_timeout(timeout);
        }
    }
}

fn spawn_worker() -> Option<(Sender<Message>, Receiver<()>)> {
    let (tx, rx) = mpsc::channel::<Message>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("notify".into())
        .spawn(move || {
            let mut warned = false;
            for msg in rx {
                if let Err(e) = show(&msg) {
                    if !warned {
                        log::warn!(
                            "cannot show desktop notifications ({e}); is a notification daemon \
                             (e.g. xfce4-notifyd or dunst) running? Continuing without them."
                        );
                        warned = true;
                    }
                }
            }
            let _ = done_tx.send(());
        });
    match spawned {
        Ok(_) => Some((tx, done_rx)),
        Err(e) => {
            log::warn!("could not start the notification thread: {e}");
            None
        }
    }
}

fn show(msg: &Message) -> Result<(), notify_rust::error::Error> {
    use notify_rust::{Notification, Timeout, Urgency};
    let (urgency, timeout_ms) = match msg.level {
        Level::Info => (Urgency::Low, 4_000),
        Level::Warning => (Urgency::Normal, 10_000),
        // Not Critical: critical notifications never time out on most daemons.
        Level::Error => (Urgency::Normal, 15_000),
    };
    Notification::new()
        .appname(APP_NAME)
        .icon(ICON)
        .summary(&msg.summary)
        .body(&escape_markup(&msg.body))
        .urgency(urgency)
        .timeout(Timeout::Milliseconds(timeout_ms))
        .show()
        .map(|_| ())
}

/// Notification bodies may be interpreted as (a subset of) HTML.
pub fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ------------------------------------------------------------------------- sound

struct Sound {
    player: PathBuf,
    file: PathBuf,
}

impl Sound {
    /// Pick a player and a sound file (the freedesktop shutter if installed, else our chime).
    fn prepare(scratch_dir: &Path) -> Option<Sound> {
        let Some(player) = find_in_path("pw-play").or_else(|| find_in_path("paplay")) else {
            log::warn!(
                "no pw-play or paplay found: clips will be saved silently (install pipewire)"
            );
            return None;
        };
        let file = if Path::new(SHUTTER_SOUND).exists() {
            PathBuf::from(SHUTTER_SOUND)
        } else {
            let path = scratch_dir.join("chime.wav");
            if let Err(e) = std::fs::write(&path, chime_wav()) {
                log::warn!("could not write {}: {e}; no save sound", path.display());
                return None;
            }
            path
        };
        Some(Sound { player, file })
    }

    fn play(&self) {
        let mut cmd = Command::new(&self.player);
        cmd.arg(&self.file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.spawn() {
            // Reap it off the main thread; it lasts a fraction of a second.
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(e) => log::debug!("could not play the save sound: {e}"),
        }
    }
}

const SAMPLE_RATE: u32 = 48_000;

/// A soft rising two-note chime (E5 → A5), ~0.3 s, 16-bit mono WAV. Bell-like: a sine
/// plus a quiet octave, fast attack, exponential decay; quiet (peak ~0.3).
pub fn chime_wav() -> Vec<u8> {
    let notes = [(659.25_f64, 0.0_f64), (880.0, 0.11)]; // (Hz, start s)
    let total = 0.42;
    let n = (total * f64::from(SAMPLE_RATE)) as usize;
    let mut samples = vec![0.0_f64; n];
    for (freq, start) in notes {
        let first = (start * f64::from(SAMPLE_RATE)) as usize;
        for (i, s) in samples.iter_mut().enumerate().skip(first) {
            let t = (i - first) as f64 / f64::from(SAMPLE_RATE);
            let attack = (t / 0.005).min(1.0);
            let env = attack * (-t * 14.0).exp();
            let w = std::f64::consts::TAU * freq * t;
            *s += 0.22 * env * (w.sin() + 0.25 * (2.0 * w).sin());
        }
    }
    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * f64::from(i16::MAX)) as i16)
        .collect();
    wav_mono16(&pcm, SAMPLE_RATE)
}

fn wav_mono16(pcm: &[i16], rate: u32) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    v.extend_from_slice(&1u16.to_le_bytes()); // PCM
    v.extend_from_slice(&1u16.to_le_bytes()); // mono
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    v.extend_from_slice(&2u16.to_le_bytes()); // block align
    v.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chime_is_a_valid_quiet_wav() {
        let w = chime_wav();
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(
            u32::from_le_bytes(w[4..8].try_into().unwrap()) as usize,
            w.len() - 8
        );
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 48_000);
        let data_len = u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize;
        assert_eq!(data_len, w.len() - 44);
        let secs = data_len as f64 / 2.0 / 48_000.0;
        assert!((0.3..0.5).contains(&secs), "{secs}");
        let peak = w[44..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 3_000 && peak < 16_000, "peak {peak}");
        // Fades out: the last 10 ms are near silent.
        let tail_peak = w[w.len() - 960..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(tail_peak < 300, "tail {tail_peak}");
    }

    #[test]
    fn disabled_notifier_is_inert() {
        let n = Notifier::new(false, None);
        n.send(Level::Info, "x", "y");
        n.send_once("k", Level::Warning, "x", "y");
        n.play_save_sound();
        n.close(Duration::from_millis(10)); // returns at once
        assert!(lock(&n.inner.once).contains("k"));
        n.configure(false, None);
        assert!(lock(&n.inner.tx).is_none());
    }

    #[test]
    fn markup_escaping() {
        assert_eq!(escape_markup("a<b>&c"), "a&lt;b&gt;&amp;c");
    }
}
