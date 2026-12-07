//! H.264 encoder choice and the ffmpeg arguments for each encoder.
//!
//! The rest of the program only deals with [`Encoder`]; everything GPU-specific lives here
//! so the same binary works on NVIDIA (NVENC), AMD/Intel (VAAPI) and CPU-only machines.

use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::process::{last_meaningful_line, run_with_timeout};

/// Seconds between forced keyframes. Segments are cut on keyframes, so this is also the
/// segment length and the granularity of a saved clip.
/// One second (user request): clips are trimmed to the second, at any fps. Measured on
/// NVENC 1080p60 20M: no PSNR/SSIM difference vs 2 s (see CLAUDE.md).
pub const KEYFRAME_SECONDS: u32 = 1;

/// `encoder` setting in the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPref {
    Auto,
    Nvenc,
    Vaapi,
    X264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    Nvenc,
    Vaapi,
    X264,
}

impl EncoderKind {
    /// Auto-selection order.
    pub const ALL: [EncoderKind; 3] = [EncoderKind::Nvenc, EncoderKind::Vaapi, EncoderKind::X264];

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            EncoderKind::Nvenc => "h264_nvenc",
            EncoderKind::Vaapi => "h264_vaapi",
            EncoderKind::X264 => "libx264",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            EncoderKind::Nvenc => "NVIDIA GPU encoding",
            EncoderKind::Vaapi => "AMD/Intel GPU encoding",
            EncoderKind::X264 => "CPU encoding",
        }
    }

    pub fn matches(self, pref: EncoderPref) -> bool {
        matches!(
            (self, pref),
            (_, EncoderPref::Auto)
                | (EncoderKind::Nvenc, EncoderPref::Nvenc)
                | (EncoderKind::Vaapi, EncoderPref::Vaapi)
                | (EncoderKind::X264, EncoderPref::X264)
        )
    }
}

/// A concrete, usable encoder configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Vaapi {
        device: PathBuf,
        /// Upload RGB and convert to NV12 on the GPU (`scale_vaapi`). If false, convert
        /// on the CPU before upload (for drivers that reject RGB surfaces).
        gpu_convert: bool,
    },
    X264,
}

impl fmt::Display for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Encoder::Nvenc => write!(f, "h264_nvenc"),
            Encoder::Vaapi {
                device,
                gpu_convert,
            } => write!(
                f,
                "h264_vaapi on {} ({} colour conversion)",
                device.display(),
                if *gpu_convert { "GPU" } else { "CPU" }
            ),
            Encoder::X264 => write!(f, "libx264"),
        }
    }
}

/// Video encoding parameters shared by all encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoParams {
    pub fps: u32,
    pub bitrate_bps: u64,
    /// NVENC rate-control lookahead in frames (0 = off).
    pub nvenc_lookahead: u32,
    /// NVENC B-frames (0-4). Each costs ~57 MB of pinned RAM on a GTX 1050 Ti.
    pub nvenc_bframes: u32,
}

impl Encoder {
    pub fn kind(&self) -> EncoderKind {
        match self {
            Encoder::Nvenc => EncoderKind::Nvenc,
            Encoder::Vaapi { .. } => EncoderKind::Vaapi,
            Encoder::X264 => EncoderKind::X264,
        }
    }

    /// Global options that must come before any `-i`.
    pub fn global_args(&self) -> Vec<String> {
        match self {
            Encoder::Vaapi { device, .. } => {
                vec!["-vaapi_device".into(), device.display().to_string()]
            }
            _ => Vec::new(),
        }
    }

    /// The video filter chain feeding the encoder. The input is RGB (x11grab gives `bgr0`).
    pub fn video_filter(&self) -> String {
        match self {
            // NVENC accepts bgr0 directly and converts to YUV on the GPU. For x11grab
            // input this `format` is a no-op; it only matters for the lavfi test source.
            Encoder::Nvenc => "format=bgr0".into(),
            Encoder::Vaapi {
                gpu_convert: true, ..
            } => "format=bgr0,hwupload,scale_vaapi=format=nv12".into(),
            Encoder::Vaapi {
                gpu_convert: false, ..
            } => "format=nv12,hwupload".into(),
            Encoder::X264 => "format=yuv420p".into(),
        }
    }

    /// Codec, rate-control and keyframe options (everything after the filter).
    #[rustfmt::skip]
    pub fn codec_args(&self, p: VideoParams) -> Vec<String> {
        let b = p.bitrate_bps.to_string();
        let bf = p.nvenc_bframes.to_string();
        let mut args = match self {
            // `-tune hq` + B-frames (nvenc_bframes, default 2): +2 dB over `ll` on motion
            // at the same bitrate; latency is irrelevant for a replay buffer. Lookahead
            // stays off by default (nvenc_lookahead = 0): it costs GPU time games want.
            Encoder::Nvenc => strings(&[
                "-c:v", "h264_nvenc", "-preset", "p4", "-tune", "hq", "-rc", "cbr",
                "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-profile:v", "high",
                "-bf", &bf, "-rc-lookahead", &p.nvenc_lookahead.to_string(),
                "-forced-idr", "1",
            ]),
            Encoder::Vaapi { .. } => strings(&[
                "-c:v", "h264_vaapi", "-rc_mode", "CBR",
                "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-profile:v", "high",
            ]),
            Encoder::X264 => strings(&[
                "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency",
                "-b:v", &b, "-maxrate", &b, "-bufsize", &(p.bitrate_bps * 2).to_string(),
                "-forced-idr", "1",
            ]),
        };
        args.extend(keyframe_args(p.fps));
        args
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// A keyframe every [`KEYFRAME_SECONDS`], both as GOP length and as forced keyframes, so
/// segment boundaries line up with keyframes regardless of encoder heuristics.
fn keyframe_args(fps: u32) -> Vec<String> {
    vec![
        "-g".into(),
        (fps * KEYFRAME_SECONDS).to_string(),
        "-force_key_frames".into(),
        format!("expr:gte(t,n_forced*{KEYFRAME_SECONDS})"),
    ]
}

/// A DRM render node with the kernel driver bound to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderNode {
    pub path: PathBuf,
    /// e.g. "amdgpu", "i915", "nvidia"; None if unknown.
    pub driver: Option<String>,
}

/// All `/dev/dri/renderD*` nodes, non-NVIDIA first (VAAPI encode doesn't work on NVIDIA's
/// proprietary driver), then by number.
pub fn render_nodes() -> Vec<RenderNode> {
    let mut nodes: Vec<RenderNode> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("renderD").then(|| RenderNode {
                driver: drm_driver(&name),
                path: e.path(),
            })
        })
        .collect();
    sort_render_nodes(&mut nodes);
    nodes
}

fn sort_render_nodes(nodes: &mut [RenderNode]) {
    nodes.sort_by_key(|n| {
        let is_nvidia = n.driver.as_deref() == Some("nvidia");
        let num: u32 = n
            .path
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.strip_prefix("renderD"))
            .and_then(|d| d.parse().ok())
            .unwrap_or(u32::MAX);
        (is_nvidia, num)
    });
}

fn drm_driver(node_name: &str) -> Option<String> {
    let link = std::fs::read_link(format!("/sys/class/drm/{node_name}/device/driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// Build the full test-encode command: a lavfi test pattern, through the real filter
/// chain and encoder options, into the null muxer.
pub fn test_encode_command(
    ffmpeg: &Path,
    enc: &Encoder,
    width: u32,
    height: u32,
    p: VideoParams,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    cmd.args(enc.global_args());
    cmd.args(["-f", "lavfi", "-i"]);
    cmd.arg(format!(
        "testsrc2=size={width}x{height}:rate={}:duration=1",
        p.fps
    ));
    cmd.arg("-vf").arg(enc.video_filter());
    cmd.args(enc.codec_args(p));
    cmd.args(["-f", "null", "-"]);
    cmd
}

/// Do a real 1-second encode. Ok(()) if it worked, Err(reason) otherwise.
pub fn test_encode(
    ffmpeg: &Path,
    enc: &Encoder,
    width: u32,
    height: u32,
    p: VideoParams,
) -> Result<(), String> {
    let mut cmd = test_encode_command(ffmpeg, enc, width, height, p);
    match run_with_timeout(&mut cmd, Duration::from_secs(20)) {
        Ok(out) if out.success() => Ok(()),
        Ok(out) => Err(last_meaningful_line(&out.stderr)),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Result of probing one encoder kind.
#[derive(Debug, Clone)]
pub struct Probe {
    pub kind: EncoderKind,
    /// The working configuration, if any.
    pub working: Option<Encoder>,
    /// Why each attempt failed (attempt label, reason).
    pub failures: Vec<(String, String)>,
}

/// Probe one encoder kind. For VAAPI this tries every render node, GPU colour conversion
/// first, then CPU conversion.
pub fn probe(
    ffmpeg: &Path,
    kind: EncoderKind,
    nodes: &[RenderNode],
    width: u32,
    height: u32,
    p: VideoParams,
) -> Probe {
    let candidates: Vec<Encoder> = match kind {
        EncoderKind::Nvenc => vec![Encoder::Nvenc],
        EncoderKind::X264 => vec![Encoder::X264],
        EncoderKind::Vaapi => nodes
            .iter()
            .flat_map(|n| {
                [true, false].map(|gpu_convert| Encoder::Vaapi {
                    device: n.path.clone(),
                    gpu_convert,
                })
            })
            .collect(),
    };
    let mut result = Probe {
        kind,
        working: None,
        failures: Vec::new(),
    };
    if candidates.is_empty() {
        result
            .failures
            .push(("h264_vaapi".into(), "no /dev/dri/renderD* device".into()));
        return result;
    }
    for enc in candidates {
        match test_encode(ffmpeg, &enc, width, height, p) {
            Ok(()) => {
                result.working = Some(enc);
                break;
            }
            Err(reason) => result.failures.push((enc.to_string(), reason)),
        }
    }
    result
}

/// Pick the encoder to use given the preference and probe results, in [`EncoderKind::ALL`]
/// order.
pub fn select(pref: EncoderPref, probes: &[Probe]) -> Option<Encoder> {
    EncoderKind::ALL
        .iter()
        .filter(|k| k.matches(pref))
        .find_map(|k| {
            probes
                .iter()
                .find(|p| p.kind == *k)
                .and_then(|p| p.working.clone())
        })
}

/// Outcome of startup encoder detection.
#[derive(Debug, Clone)]
pub struct Detection {
    pub encoder: Option<Encoder>,
    /// A specific encoder was forced in the config but didn't work, so auto order was used.
    pub fell_back: bool,
    pub probes: Vec<Probe>,
}

/// Find the encoder to use, probing lazily (stops at the first that works). A forced
/// encoder that fails falls back to the auto order, so one config works on every machine.
pub fn detect(
    ffmpeg: &Path,
    pref: EncoderPref,
    nodes: &[RenderNode],
    width: u32,
    height: u32,
    p: VideoParams,
) -> Detection {
    detect_with(pref, |kind| probe(ffmpeg, kind, nodes, width, height, p))
}

fn detect_with(pref: EncoderPref, mut prober: impl FnMut(EncoderKind) -> Probe) -> Detection {
    let mut probes: Vec<Probe> = Vec::new();
    let order = EncoderKind::ALL
        .iter()
        .filter(|k| pref != EncoderPref::Auto && k.matches(pref))
        .chain(EncoderKind::ALL.iter());
    for &kind in order {
        if probes.iter().any(|p| p.kind == kind) {
            continue;
        }
        let pr = prober(kind);
        let working = pr.working.clone();
        probes.push(pr);
        if let Some(enc) = working {
            return Detection {
                fell_back: !kind.matches(pref),
                encoder: Some(enc),
                probes,
            };
        }
    }
    Detection {
        encoder: None,
        fell_back: pref != EncoderPref::Auto,
        probes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: VideoParams = VideoParams {
        fps: 60,
        bitrate_bps: 20_000_000,
        nvenc_lookahead: 0,
        nvenc_bframes: 2,
    };

    fn has_pair(args: &[String], k: &str, v: &str) -> bool {
        args.windows(2).any(|w| w[0] == k && w[1] == v)
    }

    #[test]
    fn nvenc_args() {
        let e = Encoder::Nvenc;
        assert!(e.global_args().is_empty());
        assert_eq!(e.video_filter(), "format=bgr0");
        let a = e.codec_args(P);
        assert!(has_pair(&a, "-c:v", "h264_nvenc"));
        assert!(has_pair(&a, "-preset", "p4"));
        assert!(has_pair(&a, "-tune", "hq"));
        assert!(has_pair(&a, "-bf", "2"));
        assert!(has_pair(&a, "-rc-lookahead", "0"));
        assert!(has_pair(&a, "-rc", "cbr"));
        assert!(has_pair(&a, "-b:v", "20000000"));
        assert!(has_pair(&a, "-forced-idr", "1"));
        // One keyframe per second at any fps.
        assert!(has_pair(&a, "-g", "60"));
        assert!(has_pair(&a, "-force_key_frames", "expr:gte(t,n_forced*1)"));
    }

    #[test]
    fn keyframes_every_second_at_any_fps() {
        for fps in [24, 30, 60, 120, 144, 240] {
            let a = keyframe_args(fps);
            assert_eq!(a[1], fps.to_string(), "GOP = 1 s at {fps} fps");
            assert_eq!(a[3], "expr:gte(t,n_forced*1)");
        }
    }

    #[test]
    fn vaapi_args() {
        let e = Encoder::Vaapi {
            device: "/dev/dri/renderD129".into(),
            gpu_convert: true,
        };
        assert_eq!(e.global_args(), ["-vaapi_device", "/dev/dri/renderD129"]);
        assert_eq!(
            e.video_filter(),
            "format=bgr0,hwupload,scale_vaapi=format=nv12"
        );
        let a = e.codec_args(VideoParams {
            fps: 30,
            bitrate_bps: 12_000_000,
            nvenc_lookahead: 8,
            nvenc_bframes: 2,
        });
        assert!(!a.contains(&"-bf".to_string()));
        assert!(!a.contains(&"-rc-lookahead".to_string()));
        assert!(has_pair(&a, "-c:v", "h264_vaapi"));
        assert!(has_pair(&a, "-rc_mode", "CBR"));
        assert!(has_pair(&a, "-b:v", "12000000"));
        assert!(has_pair(&a, "-g", "30"));

        let cpu = Encoder::Vaapi {
            device: "/dev/dri/renderD128".into(),
            gpu_convert: false,
        };
        assert_eq!(cpu.video_filter(), "format=nv12,hwupload");
    }

    #[test]
    fn x264_args() {
        let e = Encoder::X264;
        assert!(e.global_args().is_empty());
        assert_eq!(e.video_filter(), "format=yuv420p");
        let a = e.codec_args(P);
        assert!(has_pair(&a, "-c:v", "libx264"));
        assert!(has_pair(&a, "-preset", "veryfast"));
        assert!(has_pair(&a, "-tune", "zerolatency"));
        assert!(has_pair(&a, "-bufsize", "40000000"));
        assert!(has_pair(&a, "-g", "60"));
    }

    #[test]
    fn test_command_shape() {
        let cmd = test_encode_command(
            Path::new("ffmpeg"),
            &Encoder::Vaapi {
                device: "/dev/dri/renderD128".into(),
                gpu_convert: true,
            },
            1920,
            1080,
            P,
        );
        let a: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        // -vaapi_device must precede the input.
        let dev = a.iter().position(|x| x == "-vaapi_device").unwrap();
        let input = a.iter().position(|x| x == "-i").unwrap();
        assert!(dev < input);
        assert!(a.contains(&"testsrc2=size=1920x1080:rate=60:duration=1".to_string()));
        assert_eq!(&a[a.len() - 3..], ["-f", "null", "-"]);
    }

    fn probe_of(kind: EncoderKind, working: Option<Encoder>) -> Probe {
        Probe {
            kind,
            working,
            failures: vec![],
        }
    }

    #[test]
    fn selection_order_and_forcing() {
        let vaapi = Encoder::Vaapi {
            device: "/dev/dri/renderD128".into(),
            gpu_convert: true,
        };
        let all = vec![
            probe_of(EncoderKind::Nvenc, Some(Encoder::Nvenc)),
            probe_of(EncoderKind::Vaapi, Some(vaapi.clone())),
            probe_of(EncoderKind::X264, Some(Encoder::X264)),
        ];
        assert_eq!(select(EncoderPref::Auto, &all), Some(Encoder::Nvenc));
        assert_eq!(select(EncoderPref::X264, &all), Some(Encoder::X264));
        assert_eq!(select(EncoderPref::Vaapi, &all), Some(vaapi.clone()));

        let amd = vec![
            probe_of(EncoderKind::Nvenc, None),
            probe_of(EncoderKind::Vaapi, Some(vaapi.clone())),
            probe_of(EncoderKind::X264, Some(Encoder::X264)),
        ];
        assert_eq!(select(EncoderPref::Auto, &amd), Some(vaapi));
        assert_eq!(select(EncoderPref::Nvenc, &amd), None);

        let cpu_only = vec![
            probe_of(EncoderKind::Nvenc, None),
            probe_of(EncoderKind::Vaapi, None),
            probe_of(EncoderKind::X264, Some(Encoder::X264)),
        ];
        assert_eq!(select(EncoderPref::Auto, &cpu_only), Some(Encoder::X264));
        assert_eq!(select(EncoderPref::Auto, &[]), None);
    }

    #[test]
    fn nvenc_lookahead_option() {
        let a = Encoder::Nvenc.codec_args(VideoParams {
            nvenc_lookahead: 16,
            ..P
        });
        assert!(has_pair(&a, "-rc-lookahead", "16"));
        let a = Encoder::Nvenc.codec_args(VideoParams {
            nvenc_bframes: 0,
            ..P
        });
        assert!(has_pair(&a, "-bf", "0"));
    }

    #[test]
    fn detect_is_lazy_and_falls_back() {
        let fake = |works: &'static [EncoderKind]| {
            move |kind: EncoderKind| Probe {
                kind,
                working: works.contains(&kind).then(|| match kind {
                    EncoderKind::Nvenc => Encoder::Nvenc,
                    EncoderKind::Vaapi => Encoder::Vaapi {
                        device: "/dev/dri/renderD128".into(),
                        gpu_convert: true,
                    },
                    EncoderKind::X264 => Encoder::X264,
                }),
                failures: vec![],
            }
        };
        // NVIDIA box: stops after the first probe.
        let d = detect_with(
            EncoderPref::Auto,
            fake(&[EncoderKind::Nvenc, EncoderKind::X264]),
        );
        assert_eq!(d.encoder, Some(Encoder::Nvenc));
        assert_eq!(d.probes.len(), 1);
        assert!(!d.fell_back);

        // Config forces nvenc, but this is the AMD box: fall back to vaapi.
        let d = detect_with(
            EncoderPref::Nvenc,
            fake(&[EncoderKind::Vaapi, EncoderKind::X264]),
        );
        assert_eq!(
            d.encoder.as_ref().map(Encoder::kind),
            Some(EncoderKind::Vaapi)
        );
        assert!(d.fell_back);
        assert_eq!(d.probes.len(), 2); // nvenc not probed twice

        // Forced x264 works: probed first, no fallback.
        let d = detect_with(
            EncoderPref::X264,
            fake(&[EncoderKind::Nvenc, EncoderKind::X264]),
        );
        assert_eq!(d.encoder, Some(Encoder::X264));
        assert_eq!(d.probes.len(), 1);
        assert!(!d.fell_back);

        let d = detect_with(EncoderPref::Auto, fake(&[]));
        assert_eq!(d.encoder, None);
        assert_eq!(d.probes.len(), 3);
    }

    #[test]
    fn render_nodes_non_nvidia_first() {
        let mut nodes = vec![
            RenderNode {
                path: "/dev/dri/renderD128".into(),
                driver: Some("nvidia".into()),
            },
            RenderNode {
                path: "/dev/dri/renderD130".into(),
                driver: Some("i915".into()),
            },
            RenderNode {
                path: "/dev/dri/renderD129".into(),
                driver: Some("amdgpu".into()),
            },
        ];
        sort_render_nodes(&mut nodes);
        let order: Vec<_> = nodes.iter().map(|n| n.path.display().to_string()).collect();
        assert_eq!(
            order,
            [
                "/dev/dri/renderD129",
                "/dev/dri/renderD130",
                "/dev/dri/renderD128"
            ]
        );
    }
}
