//! Saving a clip: newest segments → stream-copied MP4, written to a hidden temp file and
//! renamed into place so a half-written clip never shows up in the clips folder.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::buffer::Segment;
use crate::process::{last_meaningful_line, run_with_timeout};

/// A save that is ready to run (segments already pinned with hard links).
#[derive(Debug)]
pub struct SaveJob {
    pub ffmpeg: PathBuf,
    /// Private directory holding hard links to the selected segments. Removed afterwards.
    pub link_dir: PathBuf,
    /// The hard links, oldest first.
    pub segments: Vec<PathBuf>,
    pub duration: f64,
    pub has_audio: bool,
    /// Seconds the recorded audio lags its timestamps (see `relay::AUDIO_DELAY`); the
    /// clip shifts it back.
    pub audio_delay: f64,
    /// Final clip path (unique).
    pub output: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Saved {
    pub path: PathBuf,
    pub duration: f64,
    pub bytes: u64,
    pub took: Duration,
}

/// Pin the selected segments by hard-linking them into `link_dir` (same tmpfs, so this is
/// instant and costs no RAM). Pruning can then delete the originals at any time.
pub fn pin_segments(
    buffer_dir: &Path,
    segments: &[Segment],
    link_dir: &Path,
) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(link_dir)
        .with_context(|| format!("could not create {}", link_dir.display()))?;
    let mut links = Vec::with_capacity(segments.len());
    for seg in segments {
        let link = link_dir.join(&seg.name);
        if let Err(e) = std::fs::hard_link(buffer_dir.join(&seg.name), &link) {
            let _ = std::fs::remove_dir_all(link_dir);
            bail!(
                "segment {} disappeared while saving ({e}); try again",
                seg.name
            );
        }
        links.push(link);
    }
    Ok(links)
}

/// Run the save: concat (stream copy) → temp file → rename. Always removes the links.
pub fn run(job: SaveJob) -> Result<Saved> {
    let started = Instant::now();
    let result = write_clip(&job);
    let _ = std::fs::remove_dir_all(&job.link_dir);
    let bytes = result?;
    Ok(Saved {
        path: job.output,
        duration: job.duration,
        bytes,
        took: started.elapsed(),
    })
}

fn write_clip(job: &SaveJob) -> Result<u64> {
    let dir = job
        .output
        .parent()
        .context("clip path has no parent directory")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("could not create clips folder {}", dir.display()))?;
    let tmp = temp_path(&job.output);
    let mut cmd = concat_command(
        &job.ffmpeg,
        &job.segments,
        job.has_audio.then_some(job.audio_delay),
        &tmp,
    );
    let out = match run_with_timeout(&mut cmd, Duration::from_secs(120)) {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).context("ffmpeg failed while writing the clip");
        }
    };
    if !out.success() {
        let _ = std::fs::remove_file(&tmp);
        bail!(
            "ffmpeg could not write the clip: {}",
            last_meaningful_line(&out.stderr)
        );
    }
    std::fs::rename(&tmp, &job.output).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not move the clip into {}", dir.display())
    })?;
    Ok(std::fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0))
}

/// `.clip_….mp4.part` next to the final file (hidden, same filesystem for the rename).
pub fn temp_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip.mp4".into());
    output.with_file_name(format!(".{name}.part"))
}

/// The ffmpeg command for a save. The MPEG-TS segments of one recorder run have
/// continuous timestamps, so byte-level `concat:` + stream copy is exact and fast.
/// `audio` is None without audio, else how many seconds to shift the audio earlier: the
/// segments are then read twice (video from one, shifted audio from the other; still a
/// stream copy). That needs `-copyts`: by default ffmpeg zeroes each input at its own
/// start, which loses the audio's lead over the first video frame (measured: 88 ms off).
/// `make_zero` then shifts all streams together so the clip starts at 0.
pub fn concat_command(
    ffmpeg: &Path,
    segments: &[PathBuf],
    audio: Option<f64>,
    out: &Path,
) -> Command {
    let input = format!(
        "concat:{}",
        segments
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("|")
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    match audio {
        Some(delay) if delay > 0.0 => {
            cmd.args(["-copyts", "-i"])
                .arg(&input)
                .args(["-itsoffset", &format!("-{delay:.3}"), "-i"])
                .arg(&input)
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-avoid_negative_ts",
                    "make_zero",
                ]);
        }
        _ => {
            cmd.arg("-i").arg(&input).args(["-map", "0"]);
        }
    }
    cmd.args(["-c", "copy"]);
    if audio.is_some() {
        // ADTS AAC (as in MPEG-TS) → MP4's AudioSpecificConfig.
        cmd.args(["-bsf:a", "aac_adtstoasc"]);
    }
    cmd.args(["-movflags", "+faststart", "-f", "mp4"]).arg(out);
    cmd
}

/// Local wall-clock time, broken down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

extern "C" {
    /// POSIX; present in glibc and musl but not bound by the libc crate. Makes
    /// localtime_r honour $TZ / /etc/localtime.
    fn tzset();
}

pub fn now_local() -> LocalTime {
    // SAFETY: time/tzset/localtime_r are given valid pointers; `tm` is plain data.
    unsafe {
        tzset();
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        LocalTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
        }
    }
}

/// `clip_YYYY-MM-DD_HH-MM-SS`
pub fn clip_stem(t: &LocalTime) -> String {
    format!(
        "clip_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

/// `dir/stem.mp4`, or `dir/stem_2.mp4`, `_3`... if taken.
pub fn unique_clip_path(dir: &Path, stem: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dir.join(format!("{stem}.mp4"));
    if !taken(&first) {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{stem}_{n}.mp4")))
        .find(|p| !taken(p))
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stem_format() {
        let t = LocalTime {
            year: 2026,
            month: 3,
            day: 7,
            hour: 9,
            minute: 5,
            second: 1,
        };
        assert_eq!(clip_stem(&t), "clip_2026-03-07_09-05-01");
    }

    #[test]
    fn local_time_is_sane() {
        let t = now_local();
        assert!(t.year >= 2024 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day));
        assert!(t.hour < 24 && t.minute < 60 && t.second <= 60);
    }

    #[test]
    fn unique_paths() {
        let dir = Path::new("/clips");
        let taken = ["/clips/c.mp4", "/clips/c_2.mp4"];
        let is_taken = |p: &Path| taken.iter().any(|t| Path::new(t) == p);
        assert_eq!(
            unique_clip_path(dir, "x", is_taken),
            Path::new("/clips/x.mp4")
        );
        assert_eq!(
            unique_clip_path(dir, "c", is_taken),
            Path::new("/clips/c_3.mp4")
        );
    }

    #[test]
    fn temp_is_hidden_sibling() {
        assert_eq!(
            temp_path(Path::new("/clips/clip_1.mp4")),
            Path::new("/clips/.clip_1.mp4.part")
        );
    }

    #[test]
    fn concat_args() {
        let segs = vec![
            PathBuf::from("/b/s/seg_1.ts"),
            PathBuf::from("/b/s/seg_2.ts"),
        ];
        let cmd = concat_command(
            Path::new("ffmpeg"),
            &segs,
            Some(0.0),
            Path::new("/c/.x.part"),
        );
        let a: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(a.contains(&"concat:/b/s/seg_1.ts|/b/s/seg_2.ts".to_string()));
        assert!(a.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(a.windows(2).any(|w| w == ["-bsf:a", "aac_adtstoasc"]));
        assert!(a.windows(2).any(|w| w == ["-movflags", "+faststart"]));
        assert!(a.windows(2).any(|w| w == ["-f", "mp4"]));
        assert_eq!(a.last().unwrap(), "/c/.x.part");

        let cmd = concat_command(Path::new("ffmpeg"), &segs, None, Path::new("/c/.x.part"));
        assert!(!cmd.get_args().any(|s| s == "-bsf:a"));

        // Relay audio: read twice, the audio input shifted 90 ms earlier.
        let cmd = concat_command(Path::new("ffmpeg"), &segs, Some(0.09), Path::new("/c/x"));
        let a: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let inputs: Vec<usize> = (0..a.len()).filter(|&i| a[i] == "-i").collect();
        assert_eq!(inputs.len(), 2);
        assert_eq!(a[inputs[1] - 2..inputs[1]], ["-itsoffset", "-0.090"]);
        assert!(a.windows(4).any(|w| w == ["-map", "0:v", "-map", "1:a"]));
        assert!(a.iter().position(|s| s == "-copyts") < Some(inputs[0]));
        assert!(a
            .windows(2)
            .any(|w| w == ["-avoid_negative_ts", "make_zero"]));
        assert!(a.windows(2).any(|w| w == ["-bsf:a", "aac_adtstoasc"]));
    }

    #[test]
    fn pinning_survives_deletion_of_originals() {
        let base = std::env::temp_dir().join(format!("clipper-pin-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("seg_00000001.ts"), b"data").unwrap();
        let segs = vec![Segment {
            name: "seg_00000001.ts".into(),
            start: 0.0,
            end: 2.0,
        }];
        let links = pin_segments(&base, &segs, &base.join("saves/1")).unwrap();
        std::fs::remove_file(base.join("seg_00000001.ts")).unwrap(); // pruned
        assert_eq!(std::fs::read(&links[0]).unwrap(), b"data");

        let missing = vec![Segment {
            name: "seg_00000009.ts".into(),
            start: 0.0,
            end: 2.0,
        }];
        assert!(pin_segments(&base, &missing, &base.join("saves/2")).is_err());
        assert!(!base.join("saves/2").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
