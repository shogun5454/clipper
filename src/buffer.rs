//! The replay buffer: 1 s MPEG-TS segments (one per keyframe) in a tmpfs directory,
//! written by ffmpeg's segment muxer, plus the CSV list of *completed* segments that
//! ffmpeg maintains.
//!
//! The selection and pruning logic here is pure so it can be unit-tested.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// ffmpeg `segment_list` (csv: `name,start,end` per completed segment). ffmpeg rewrites it
/// atomically (temp file + rename) each time a segment is finished.
pub const LIST_FILE: &str = "segments.csv";
/// ffmpeg output pattern for segment files.
pub const SEGMENT_PATTERN: &str = "seg_%08d.ts";
const SEGMENT_PREFIX: &str = "seg_";
const SEGMENT_SUFFIX: &str = ".ts";

/// Float slack when comparing summed segment durations (timestamps are rounded).
const EPSILON: f64 = 0.05;

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub name: String,
    pub start: f64,
    pub end: f64,
}

impl Segment {
    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// `seg_00000042.ts` -> 42.
pub fn segment_index(name: &str) -> Option<u64> {
    name.strip_prefix(SEGMENT_PREFIX)?
        .strip_suffix(SEGMENT_SUFFIX)?
        .parse()
        .ok()
}

/// Parse ffmpeg's csv segment list. Malformed lines are skipped.
pub fn parse_list(text: &str) -> Vec<Segment> {
    let mut segs: Vec<Segment> = text
        .lines()
        .filter_map(|line| {
            // Names never contain commas (we choose them), so a plain split is fine.
            let mut f = line.trim().split(',');
            let name = f.next()?.trim().trim_matches('"').to_string();
            let start: f64 = f.next()?.trim().parse().ok()?;
            let end: f64 = f.next()?.trim().parse().ok()?;
            segment_index(&name)?;
            Some(Segment { name, start, end })
        })
        .collect();
    segs.sort_by_key(|s| segment_index(&s.name));
    segs
}

/// The newest completed segments covering at least `seconds`, oldest first. If there isn't
/// that much yet, all of them.
pub fn select_newest(segments: &[Segment], seconds: f64) -> &[Segment] {
    let mut total = 0.0;
    for i in (0..segments.len()).rev() {
        total += segments[i].duration();
        if total + EPSILON >= seconds {
            return &segments[i..];
        }
    }
    segments
}

pub fn total_duration(segments: &[Segment]) -> f64 {
    segments.iter().map(Segment::duration).sum()
}

/// Which segment files to delete. Keeps the newest completed segments covering
/// `keep_seconds`, plus anything newer than the last completed one (being written now).
pub fn prune_plan(completed: &[Segment], files: &[String], keep_seconds: f64) -> Vec<String> {
    let keep = select_newest(completed, keep_seconds);
    let newest_done = completed
        .iter()
        .filter_map(|s| segment_index(&s.name))
        .max();
    files
        .iter()
        .filter(|f| {
            let Some(idx) = segment_index(f) else {
                return false; // not ours (the list file, temp files...)
            };
            let in_progress = newest_done.is_none_or(|n| idx > n);
            !in_progress && !keep.iter().any(|k| &k.name == *f)
        })
        .cloned()
        .collect()
}

/// A view of the buffer directory on disk.
#[derive(Debug, Clone)]
pub struct Buffer {
    pub dir: PathBuf,
}

impl Buffer {
    pub fn new(dir: PathBuf) -> Self {
        Buffer { dir }
    }

    pub fn list_path(&self) -> PathBuf {
        self.dir.join(LIST_FILE)
    }

    pub fn segment_pattern(&self) -> PathBuf {
        self.dir.join(SEGMENT_PATTERN)
    }

    /// Create the directory (private to this user).
    pub fn create(&self) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| format!("could not create buffer dir {}", self.dir.display()))
    }

    /// Completed segments according to ffmpeg's list (empty if there is none yet).
    pub fn completed(&self) -> Vec<Segment> {
        std::fs::read_to_string(self.list_path())
            .map(|t| parse_list(&t))
            .unwrap_or_default()
    }

    /// When ffmpeg last finished a segment.
    pub fn last_update(&self) -> Option<SystemTime> {
        std::fs::metadata(self.list_path())
            .and_then(|m| m.modified())
            .ok()
    }

    fn segment_files(&self) -> Vec<String> {
        std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| segment_index(n).is_some())
            .collect()
    }

    /// Delete old segments. Returns how many were removed.
    pub fn prune(&self, keep_seconds: f64) -> usize {
        let doomed = prune_plan(&self.completed(), &self.segment_files(), keep_seconds);
        doomed
            .iter()
            .filter(|name| remove_quietly(&self.dir.join(name)))
            .count()
    }

    /// Remove all segments and the list (before a recorder (re)start).
    pub fn clear(&self) {
        for name in self.segment_files() {
            remove_quietly(&self.dir.join(name));
        }
        remove_quietly(&self.list_path());
    }

    /// Remove everything, including the directory itself (on shutdown).
    pub fn remove(&self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("could not remove {}: {e}", self.dir.display());
            }
        }
    }

    /// Bytes currently used by segment files.
    pub fn disk_usage(&self) -> u64 {
        self.segment_files()
            .iter()
            .filter_map(|n| std::fs::metadata(self.dir.join(n)).ok())
            .map(|m| m.len())
            .sum()
    }
}

fn remove_quietly(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            log::warn!("could not delete {}: {e}", path.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(i: u64, start: f64, end: f64) -> Segment {
        Segment {
            name: format!("seg_{i:08}.ts"),
            start,
            end,
        }
    }

    /// `n` consecutive 2-second segments starting at index `first`.
    fn run(first: u64, n: u64) -> Vec<Segment> {
        (0..n)
            .map(|k| {
                let t = (first + k) as f64 * 2.0;
                seg(first + k, t, t + 2.0)
            })
            .collect()
    }

    #[test]
    fn index_parsing() {
        assert_eq!(segment_index("seg_00000042.ts"), Some(42));
        assert_eq!(segment_index("seg_123456789.ts"), Some(123_456_789));
        assert_eq!(segment_index("segments.csv"), None);
        assert_eq!(segment_index("seg_abc.ts"), None);
        assert_eq!(segment_index("seg_00000001.ts.tmp"), None);
    }

    #[test]
    fn list_parsing() {
        let text = "seg_00000002.ts,4.000000,6.000000\nseg_00000001.ts,2.000000,4.000000\ngarbage\nseg_00000003.ts,6.0\n";
        let segs = parse_list(text);
        assert_eq!(segs, vec![seg(1, 2.0, 4.0), seg(2, 4.0, 6.0)]);
    }

    #[test]
    fn selects_enough_newest_segments() {
        let segs = run(0, 20); // 40 s
        let sel = select_newest(&segs, 30.0);
        assert_eq!(sel.len(), 15);
        assert_eq!(sel.first().unwrap().name, "seg_00000005.ts");
        assert_eq!(sel.last().unwrap().name, "seg_00000019.ts");
        assert!((total_duration(sel) - 30.0).abs() < 1e-9);
    }

    #[test]
    fn rounding_slack() {
        // Timestamps like 1.999 should still count as 2-second segments.
        let segs: Vec<Segment> = (0..20)
            .map(|k| seg(k, k as f64 * 2.0, k as f64 * 2.0 + 1.999))
            .collect();
        assert_eq!(select_newest(&segs, 30.0).len(), 15);
    }

    #[test]
    fn uneven_segments_cover_at_least_the_request() {
        // A short first segment and a long one: never return less than asked if possible.
        let segs = vec![seg(0, 0.0, 1.2), seg(1, 1.2, 4.0), seg(2, 4.0, 6.0)];
        let sel = select_newest(&segs, 3.0);
        assert_eq!(sel.len(), 2);
        assert!(total_duration(sel) >= 3.0);
    }

    #[test]
    fn short_buffer_returns_everything() {
        let segs = run(0, 3);
        assert_eq!(select_newest(&segs, 30.0).len(), 3);
        assert!(select_newest(&[], 30.0).is_empty());
    }

    #[test]
    fn prune_keeps_window_and_in_progress() {
        let completed = run(10, 20); // seg 10..=29 complete
        let mut files: Vec<String> = (5..=30).map(|i| format!("seg_{i:08}.ts")).collect();
        files.push("segments.csv".into());
        let doomed = prune_plan(&completed, &files, 34.0); // keep 17 segments: 13..=29
        let expect: Vec<String> = (5..=12).map(|i| format!("seg_{i:08}.ts")).collect();
        assert_eq!(doomed, expect);
        // seg 30 (in progress) and the csv are kept.
        assert!(!doomed.contains(&"seg_00000030.ts".to_string()));
    }

    #[test]
    fn prune_with_no_list_yet_keeps_everything() {
        let files = vec!["seg_00000000.ts".to_string()];
        assert!(prune_plan(&[], &files, 34.0).is_empty());
    }

    #[test]
    fn buffer_on_disk() {
        let dir = std::env::temp_dir().join(format!("clipper-buffer-test-{}", std::process::id()));
        let b = Buffer::new(dir.clone());
        b.create().unwrap();
        for i in 0..6 {
            std::fs::write(dir.join(format!("seg_{i:08}.ts")), b"x").unwrap();
        }
        let list: String = run(0, 5)
            .iter()
            .map(|s| format!("{},{},{}\n", s.name, s.start, s.end))
            .collect();
        std::fs::write(b.list_path(), list).unwrap();
        assert_eq!(b.completed().len(), 5);
        assert_eq!(b.prune(4.0), 3); // keeps 3, 4 and in-progress 5
        assert_eq!(b.segment_files().len(), 3);
        assert_eq!(b.disk_usage(), 3);
        b.remove();
        assert!(!dir.exists());
    }
}
