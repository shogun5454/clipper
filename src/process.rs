//! Small helpers for running external programs (ffmpeg, pactl, ...) safely.

use anyhow::{Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Captured result of a finished command.
#[derive(Debug)]
pub struct CmdOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn success(&self) -> bool {
        self.status.success()
    }
}

/// Look up `program` in `$PATH`, like `which`.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let p = Path::new(program);
        return is_executable(p).then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Run a command to completion with stdin closed and output captured, killing it if it
/// takes longer than `timeout`. Intended for short one-shot probes, not the recorder.
pub fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<CmdOutput> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not start `{program}`"))?;

    // Drain both pipes on their own threads so a chatty child can't block on a full pipe.
    let stdout = child.stdout.take().map(spawn_reader);
    let stderr = child.stderr.take().map(spawn_reader);

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            // Best effort: the child may have exited between try_wait and kill.
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("`{program}` timed out after {} s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(20));
    };

    Ok(CmdOutput {
        status,
        stdout: join_reader(stdout),
        stderr: join_reader(stderr),
    })
}

fn spawn_reader<R: Read + Send + 'static>(mut r: R) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn join_reader(h: Option<thread::JoinHandle<String>>) -> String {
    h.and_then(|h| h.join().ok()).unwrap_or_default()
}

/// Make a long-running child die when the daemon dies (even by SIGKILL), via
/// PR_SET_PDEATHSIG. Note: the signal fires when the *thread* that spawned the child
/// exits, so only use this from threads that live as long as the daemon.
pub fn die_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl is async-signal-safe; nothing else runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

/// The most useful line of ffmpeg's (or any tool's) stderr: the last non-empty line,
/// skipping ffmpeg's generic trailer lines that carry no information.
pub fn last_meaningful_line(stderr: &str) -> String {
    const NOISE: &[&str] = &[
        "Conversion failed!",
        "Error while opening encoder",
        "Error initializing output stream",
        "Nothing was written into output file",
        "Exiting normally",
        "Error while filtering",
    ];
    stderr
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| !l.is_empty() && !NOISE.iter().any(|n| l.contains(n)))
        .unwrap_or("(no error output)")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_ffmpeg_trailer_lines() {
        // Real ffmpeg 6.1 output when CUDA is broken after a suspend/resume.
        let err = "[h264_nvenc @ 0x5] dl_fn->cuda_dl->cuInit(0) failed -> CUDA_ERROR_UNKNOWN: unknown error\n\
                   [vost#0:0/h264_nvenc @ 0x5] Error while opening encoder - maybe incorrect parameters\n\
                   Error while filtering: Unknown error occurred\n\
                   [out#0/null @ 0x5] Nothing was written into output file, because ...\n";
        assert!(last_meaningful_line(err).contains("cuInit(0) failed -> CUDA_ERROR_UNKNOWN"));
    }

    #[test]
    fn finds_sh_in_path() {
        assert!(find_in_path("sh").is_some());
        assert!(find_in_path("definitely-not-a-real-program-xyz").is_none());
    }

    #[test]
    fn captures_output_and_status() {
        let out = run_with_timeout(
            Command::new("sh").args(["-c", "echo hi; echo err >&2; exit 3"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.stdout.trim(), "hi");
        assert_eq!(out.stderr.trim(), "err");
        assert_eq!(out.status.code(), Some(3));
    }

    #[test]
    fn times_out() {
        let err = run_with_timeout(
            Command::new("sh").args(["-c", "sleep 5"]),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn meaningful_line_skips_trailer() {
        let s = "foo\n[h264_nvenc @ 0x1] No capable devices found\nError while opening encoder for output stream #0:0\nConversion failed!\n";
        assert_eq!(
            last_meaningful_line(s),
            "[h264_nvenc @ 0x1] No capable devices found"
        );
        assert_eq!(last_meaningful_line(""), "(no error output)");
    }
}
