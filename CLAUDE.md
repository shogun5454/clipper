# Clipper: project guide for Claude

Clipper is a lightweight instant-replay clipping tool for Void Linux on X11, like
ShadowPlay or Steam's "record the last 30 seconds". A small Rust daemon runs a
rolling replay buffer, using the system `ffmpeg` to record into tmpfs. A global hotkey
saves the last ~30 s as an MP4.

**Key requirement:** the SAME binary and config must work unchanged on both target
machines. Every hardware-specific choice (encoder, render node, audio source names,
resolution) is detected at runtime, never hard-coded.

## Target machines

| | Current PC | Next PC |
|---|---|---|
| GPU | NVIDIA GTX 1050 Ti (Pascal), proprietary `nvidia` from void-repo-nonfree | AMD RX 5700 XT, Mesa + `mesa-vaapi` |
| Encoder | `h264_nvenc` | `h264_vaapi` |

Both: Void Linux (runit, xbps), X11 (no Wayland), PipeWire + pipewire-pulse, one monitor.

What was observed on the current PC (2026-12-06):
- ffmpeg 6.1.6 with `h264_nvenc`, `h264_vaapi`, and `libx264` all compiled in. A real
  1080p60 test encode with `h264_nvenc -preset p4 -tune ll -rc cbr -b:v 12M` works.
  Driver 580.196.07.
- One `/dev/dri/renderD128`, which belongs to the NVIDIA card here (so VAAPI "exists" but
  doesn't really work; the real test encode is what decides).
- Monitor: HDMI-0 at 1920x1080, 60 Hz. 16 GB RAM, 8 threads.
  `/run/user/1000` is a 1.6 GB tmpfs.
- Desktop: XFCE (xfwm4, xfce4-panel, xfce4-notifyd). D-Bus has both
  `org.freedesktop.Notifications` and `org.kde.StatusNotifierWatcher`, so SNI tray works.
- **xfwm4 binds Alt+F10 (maximize window) and Alt+F9 (hide window) by default**, so
  Clipper's grab of Alt+F10 conflicts on XFCE. `doctor` and the grab-failure message
  should mention this.
- Audio: default sink `alsa_output.pci-0000_00_1b.0.analog-stereo`, default source is
  a **mono** USB mic `alsa_input.usb-C-Media_Electronics_Inc._USB_Microphone-00.mono-fallback`.
- Not installed: Rust toolchain, `xdg-utils` (xdg-open), `libva-utils` (vainfo),
  `snixembed`, `sound-theme-freedesktop` (no camera-shutter.oga).

## Commands

```sh
cargo build && cargo test          # unit tests (no display/GPU needed)
./target/debug/clipper run --test-source   # whole pipeline without screen/mic
RUST_LOG=debug ./target/debug/clipper run  # prints the exact ffmpeg command
cargo clippy --all-targets -- -D warnings
cargo test -- --ignored live_hotkey   # real X: XTEST presses Super+F10 (press, 1.5 s hold,
                                      # NumLock, CapsLock); needs DISPLAY, no running daemon
cargo fmt
./target/debug/clipper doctor      # exit 0 = nothing FAILed
```

**Gotcha:** `cargo test` and `cargo clippy` do NOT relink `target/debug/clipper`. Always
`cargo build` before running or measuring the binary. This already caused one bogus
measurement.

## Code layout

- `main.rs`: CLI (hand-parsed). `doctor.rs`: diagnostics + fix hints.
- `config.rs`: TOML config, defaults, validation. Errors always name the key/line.
- `encoder.rs`: `Encoder` enum, all ffmpeg video args, render-node discovery, real test
  encodes, and `select()` (auto order nvenc → vaapi → x264). The recorder must reuse
  this, NOT duplicate the args.
- `audio.rs`: pactl parsing and resolution of `audio_desktop`/`audio_mic`.
- `display.rs`: x11rb + RandR. Records the primary monitor (else the first, else the root
  window), with even width/height.
- `buffer.rs`: segment list parsing, `select_newest` (what a save takes), `prune_plan`.
  This logic is pure and unit-tested. ffmpeg's `-segment_list` csv (rewritten atomically,
  completed segments only) is the source of truth for which segments are finished.
- `relay.rs`: the audio relay. Clipper runs `parec` for desktop (stereo) and mic (mono),
  mixes them on a steady 512-frame (10.67 ms) clock and writes f32le stereo into
  `<buffer>/audio.fifo` (opened O_RDWR|O_NONBLOCK *before* ffmpeg starts, pipe enlarged
  to 1 MB; 4096-byte writes = PIPE_BUF, atomic; never drops, queues instead). `Feed`
  (pure, tested) keeps a ~20 ms backlog per source: silence while a device wakes,
  ±1 frame per chunk for clock drift. ffmpeg numbers the samples; the recorder places
  sample 0 at the relay's `t0` with `-itsoffset`. Audio content lags its timestamps by
  `AUDIO_DELAY` (60 ms, measured); `save.rs` shifts it back. A wallclock/sample-clock
  skew > 0.5 s (suspend) asks the supervisor for a planned restart. `mic_volume` is read
  live from a shared `MicSettings`.
- `recorder.rs`: `ffmpeg_args()` (pure, tested) plus the supervisor thread: spawn ffmpeg,
  wait, restart with backoff 1→30 s (reset after 60 s healthy), and graceful stop
  (`q` on stdin → SIGTERM → SIGKILL). `make_spec` is called before every start (so audio
  is re-resolved). `restart()` = failure (SIGKILL, backoff); `reload()` = planned
  (SIGTERM, immediate, logged at info).
- `daemon.rs`: startup (config, flock single-instance lock, display, encoder detect,
  audio resolve), signals, and a main loop that wakes every 2 s (housekeeping) to prune and
  detect stalls (no finished segment for 12 s → kill, supervisor restarts).
- `ipc.rs`: Unix socket. The client sends one line (`save`/`status`/`quit`); the reply is
  `ok` or `error` on the first line, then a human message. The socket is bound before
  encoder detection, so early requests get "just starting". It is chmod 0600, and a stale
  socket is removed at startup (safe because we hold the flock).
- `save.rs`: pin the selected segments with hard links into `<buffer>/saves/<n>/`
  (instant, so pruning can't delete them mid-save), then `concat:` + `-c copy` +
  `aac_adtstoasc` + `+faststart` → `.clip_….mp4.part` → rename. Clip names come from
  localtime via libc (`tzset` is declared by hand; the libc crate lacks it), plus `_2`, `_3`
  on collisions. Each save runs on its own thread and reports back with `SaveDone`.
- `daemon.rs` main loop events: Signal, Client(req, stream), SaveDone, Recorder,
  AudioChanged (debounced 0.5 s). `quit` replies only after a full shutdown. Shutdown order:
  stop ffmpeg → wait for in-flight saves (≤15 s) → remove the buffer → remove the socket.
- `audio.rs` `watch()`: one long-running `pactl subscribe` (event-driven). Relevant lines
  are `'change' on server` (default device changed) and new/remove on sink/source. The
  daemon re-resolves and calls `recorder.reload()` only if the sources really changed.
- `hotkey.rs`: parse ("Super+F10"; Ctrl/Control, Shift, Alt/Mod1, Super/Win/Mod4; F1-F35,
  letters, digits, KP_0-9, named keys). `Grab` uses its own X connection and XGrabKey on
  root for every subset of {Lock, NumLock mask, ScrollLock mask}. The masks are read from
  the modifier map (NumLock = Mod2 here, ScrollLock unmapped). A BadAccess error →
  `GrabError::Taken`. XKB detectable auto-repeat + `RepeatFilter` make a hold fire exactly
  once. MappingNotify → re-grab. Losing the X connection → `Stopped::DisplayLost` → the
  daemon exits (session over), except in test mode.
- `display.rs` `ActiveWindow`: second X connection; `_NET_ACTIVE_WINDOW` →
  `_NET_WM_NAME`/`WM_NAME`. `sanitize_title` strips "(N) " unread counters and
  " — <browser>" suffixes, keeps `[A-Za-z0-9.-]`, turns the rest into `_`, and caps at 40.
- `autostart.rs`: writes/removes `$XDG_CONFIG_HOME/autostart/clipper.desktop`. Exec is
  `clipper` if that resolves to this binary on PATH, else the absolute path (with a note
  to re-run after moving the binary).
- `notify.rs`: `Notifier` (Clone, Arc inside). One worker thread sends D-Bus notifications
  (notify-rust) so a slow bus never blocks the main loop. A missing notification daemon is
  logged once. `send_once(key, …)` dedupes per run (missing audio devices). `close()`
  flushes the queue (≤3 s) before exit, which is needed for the "could not start"
  notification. Save sound: freedesktop camera-shutter if installed, else `chime_wav()`
  (synthesised E5→A5, 0.42 s, peak −11.5 dBFS) written to the buffer dir and played with
  pw-play → paplay.
  Notifications: start ("Clipper is recording", how to save), clip saved (+sound), save
  failed / couldn't save, recording stopped (once) → resumed, hotkey unavailable/stopped,
  CPU encoding, encoder fallback, missing audio (once per device), startup failure
  (including config errors).
- `tray.rs`: ksni StatusNotifierItem (async-io runtime, blocking API). It only forwards
  `Action`s (Save / OpenFolder / EditConfig / Quit) as `Event::Tray`; the daemon does the
  work and pushes a `View` (recording?, status line, hotkey) via `refresh_tray()` after
  recorder events and every housekeeping tick. `TrayHandle::set` skips unchanged views, so
  D-Bus is quiet once the buffer is full. `assume_sni_available(true)`: no panel yet
  (autostart race) → the icon appears when one starts. The icon is drawn in code (`dot_icon`:
  red = recording with something to save, grey = starting/down), in 16–48 px.
  Shut down LAST in `Daemon::shutdown`, so the reply to the panel's "Quit" click goes out.
  Open folder / Edit config use `xdg-open` (missing → notification with the xbps command;
  non-zero exit → notification).
  Test without clicking: `dbus-send` to `org.kde.StatusNotifierItem-<pid>-1`
  (`/StatusNotifierItem` properties, `/MenuBar` `com.canonical.dbusmenu.GetLayout` / `Event`
  `clicked`). **Beware:** with xdg-utils installed, clicking Open/Edit opens real windows
  on the user's screen. Close them afterwards with `_NET_CLOSE_WINDOW`, never by killing
  `Thunar --daemon`.
- **Live config reload** (`daemon.rs`): `watch_config_file()` runs every 2 s tick and
  compares `config::stamp` (mtime, size). A new stamp must be seen unchanged on two
  ticks before it is applied, so editors' truncate-then-write never applies a
  half-written file. `clipper reload` (IPC `reload`) applies immediately.
  `reload_config()`: an invalid file → error notification, old settings kept.
  `config::changed_keys` → VIDEO_KEYS re-run `prepare()` (encoder re-detect, ~1 s on
  the main thread) + `recorder.reload`; AUDIO_KEYS → `recorder.reload`; hotkey →
  `start_hotkey()` (old `hotkey::Listener::stop()`: shutdown(2) on a dup of the X socket
  wakes the thread, the server drops the grab; the new grab retries "taken" 5×100 ms);
  notify/sound → `Notifier::configure`; tray → `apply_tray()`; output_dir → nothing to do.
  The recorder's `make_spec` reads `Arc<Mutex<SpecSource {template, cfg}>>`, which a
  reload swaps.
- Config errors: `problems()` lists every problem (each names its key). serde's "unknown
  field/variant" errors are rewritten by `did_you_mean` (Levenshtein): "unknown setting
  `bitrat` (did you mean `bitrate`?)".
- `paths.rs`: config file, tmpfs buffer dir, lock file, socket path. `process.rs`: `find_in_path`,
  `run_with_timeout` for one-shot probes.

## Void packaging facts (verified 2026-12-06; doctor's fix hints rely on these)

- `/usr/bin/ffmpeg` with nvenc/vaapi/x264 comes from **`ffmpeg6`** (6.1). The plain `ffmpeg`
  package is 4.4. Recommend `ffmpeg6`.
- NVIDIA: the plain `nvidia` package is now the 595 series, which **dropped Maxwell/Pascal**
  (GTX 9xx/10xx). Those need **`nvidia580`**, and Kepler needs `nvidia470`. doctor picks the
  package from the PCI device id (< 0x1300 → 470, < 0x1E00 → 580, else `nvidia`).
- pactl/paplay come from `pulseaudio-utils`, pw-play from `pipewire`, xdg-open from
  `xdg-utils`, vainfo from `libva-utils`, plus `snixembed` and `sound-theme-freedesktop`.
- doctor queries D-Bus with `dbus-send` (package `dbus`), so it needs no D-Bus crate.

## Dependency notes

- `libc` (already in the tree via signal-hook): `kill(2)` to signal ffmpeg, and
  `prctl(PR_SET_PDEATHSIG)` so ffmpeg dies even if the daemon is SIGKILLed. PDEATHSIG is
  tied to the *thread* that spawned the child, so ffmpeg is always spawned from the
  long-lived supervisor thread.
- env_logger is built without default features (humantime only: no regex/colour crates).

- **D-Bus (decided 2026-12-06 by the user):** `ksni = { version = "0.3.8",
  default-features = false, features = ["async-io", "blocking"] }` plus
  `notify-rust = { version = "=4.18.0", default-features = false, features = ["z"] }`.
  notify-rust 4.19+ moved to zbus 6, but ksni 0.3 is on zbus 5. Pinning 4.18 keeps ONE
  zbus 5 and no tokio (~99 crates total). Unpin when ksni moves to zbus 6.

## Language and dependencies

- Rust stable, edition 2021. Keep dependencies minimal and pure-Rust where possible.
- Allowed crates: `x11rb` (hotkey, screen size), `ksni` (SNI tray over D-Bus),
  `serde` + `toml` (config), `notify-rust` (notifications), `anyhow`, `log` +
  `env_logger`, `signal-hook`. **Justify anything else and ask the user before adding
  any big dependency.**
- Recording and encoding: spawn the system `ffmpeg` with `std::process::Command`.
  **Never link libav.**

## Behaviour (v0.1)

1. `clipper` / `clipper run`: background daemon that continuously records screen + audio into
   a rolling replay buffer.
2. Global hotkey (default `Super+F10`, configurable) saves the last ~30 s to
   `~/Videos/Clips/clip_YYYY-MM-DD_HH-MM-SS.mp4`.
3. On save: desktop notification ("Clip saved: <name>") AND a short sound.
4. Tray icon menu: Save clip, Open clips folder (xdg-open), Edit config (xdg-open the
   config file), Quit.
5. IPC over a Unix socket at `$XDG_RUNTIME_DIR/clipper.sock`, falling back to
   `/tmp/clipper-$UID.sock`. CLI: `clipper save`, `clipper status`, `clipper quit`.
6. `clipper doctor` prints in plain language what works and what to install. It checks:
   - ffmpeg present + version
   - which of h264_nvenc / h264_vaapi / libx264 ACTUALLY work (real 1 s test encode,
     not a grep of `ffmpeg -encoders`)
   - /dev/dri/renderD* present; `vainfo` output if available
   - nvidia driver loaded
   - PipeWire/pulse reachable; default sink monitor + default mic names
   - DISPLAY set and the detected resolution
   - notification daemon on D-Bus; SNI tray host (StatusNotifierWatcher) on D-Bus
   - clips folder writable
   - every failure shows the exact `xbps-install` command that fixes it

## Video

- Capture: `x11grab` of the whole single monitor at native resolution (detected at startup
  via x11rb), 60 fps, cursor drawn.
- Codec: always H.264 (Discord/browser compatibility). Default **20 Mbps CBR**.
- Encoder auto-selection: the first one that passes a real test encode:
  1. `h264_nvenc`: `-c:v h264_nvenc -preset p4 -tune ll -rc cbr -b:v 20M`. Feed x11grab's
     `bgr0` straight in so the RGB→YUV conversion happens on the GPU (no CPU `format=`).
  2. `h264_vaapi`: `-vaapi_device /dev/dri/renderDXXX -vf hwupload,scale_vaapi=format=nv12 -c:v h264_vaapi -b:v 20M`
     (upload RGB, convert on the GPU; auto-pick the render node that actually works).
     If a driver rejects RGB upload, fall back to the spec's CPU `format=nv12,hwupload`.
  3. `libx264 -preset veryfast -tune zerolatency`, plus a warning notification that CPU
     encoding is in use.
  Config can force one: `encoder = "auto" | "nvenc" | "vaapi" | "x264"`.
- Keyframe every 2 s (`-force_key_frames "expr:gte(t,n_forced*2)"` or a matching GOP) so
  segments cut cleanly. **Changed 2026-12-07 to 1 s** (`KEYFRAME_SECONDS`), see the log.
- `fps` may be `"auto"` (RandR refresh rate of the recorded monitor, fallback 60 with a
  warning). `bitrate = "auto"` (default since 2026-12-07) = 20M × pixels/1080p ×
  (fps/60)^0.75. ffmpeg gets `-r <fps>` (without it, ffmpeg guesses x11grab's rate from
  a probe that can't fit one 1080p frame and falls back to 1 MHz → no output at 144).
- **One clock for all inputs:** `-copyts` + `-itsoffset -<spawn wallclock>` on x11grab;
  the relay input gets `-itsoffset <t0 - base>`. MPEG-TS adds +1.4 s to everything.

## Audio

- Desktop (default sink's `.monitor`) + default mic. **Since 2026-12-07 captured by
  Clipper's relay (`parec`), not ffmpeg's `pulse` input** (see `relay.rs` and the log). Resolve real names at startup (`pactl get-default-sink`
  → `<sink>.monitor`, `pactl get-default-source`). Both can be overridden in config.
- Mix into ONE AAC stereo track (`amix`, ~160 kbps). Mic volume configurable.
  Note: use `amix ... normalize=0` (or equivalent), because by default amix halves each input.
  The mic may be mono, so upmix it to the centre.
- If the mic or desktop source is missing, keep recording with whatever is available and
  warn once. **Never fail to start because of audio.**

## Replay buffer

- ffmpeg `segment` muxer writes 1 s MPEG-TS segments (2 s before 2026-12-07) into tmpfs:
  `$XDG_RUNTIME_DIR/clipper/`, else `/dev/shm/clipper-$UID/`. Nothing touches the SSD while
  idle. At 20 Mbps the target RAM is ~80 MB (bitrate × ~32 s).
- The daemon prunes segments older than buffer length + a small margin.
- Save: take the newest segments covering ≥ buffer_seconds. Concat with stream copy (no
  re-encode, `aac_adtstoasc`) and write MP4 with `+faststart`. This must take well under 1 s.
  A keyframe-aligned clip of 30–32 s is fine. Never include the segment ffmpeg is
  still writing.
- Write to a temp file in the output dir, then rename into place, so a half-written clip
  never appears.
- Watchdog: if ffmpeg exits unexpectedly, log its stderr, notify, and restart with backoff.
  Saving while recording is down gives a clear error notification.
- Clean shutdown on SIGINT/SIGTERM/Quit: send `q` on ffmpeg's stdin, kill after a timeout,
  and remove the tmpfs segments and the socket.
- Single instance: check the socket/lockfile before starting.

## Hotkey

- x11rb `XGrabKey` on the root window, grabbed with every NumLock/CapsLock/ScrollLock mask
  combination.
- Parse from config, e.g. `hotkey = "Super+F10"`. Modifiers are Ctrl, Shift, Alt, Super,
  plus key names.
- If the grab fails (key owned by another app), print and notify a clear message that
  suggests binding `clipper save` in the WM/sxhkd instead.
- Debounce so that holding the key doesn't save multiple clips.

## Tray

- `ksni` (StatusNotifierItem). Many X11 bars (i3bar, polybar, stalonetray, some WMs) only
  support XEmbed. `doctor` detects a missing SNI host and suggests `snixembed`.
- Optional (`tray = true/false`); the daemon must work fine without it.
- Icon: a bundled small icon or the freedesktop name `media-record`.

## Notifications and sound

- notify-rust over D-Bus. No notification daemon → log it and continue.
- Sound: a short bundled sound, or `/usr/share/sounds/freedesktop/stereo/camera-shutter.oga`
  if present, played with `pw-play`, falling back to `paplay`. Configurable on/off.

## Config

(The live list of keys is `Config` / `DEFAULT_TOML` in `config.rs`. The spec's list plus
`nvenc_lookahead = 0` and `nvenc_bframes = 2`.)

`~/.config/clipper/clipper.toml`, created with commented defaults on first run. Every
option is documented inline. An invalid config gives a clear error naming the bad key,
never a panic.

```toml
buffer_seconds = 30
fps = 60
bitrate = "20M"
encoder = "auto"          # auto | nvenc | vaapi | x264
resolution = "auto"       # or "1920x1080"
hotkey = "Super+F10"
output_dir = "~/Videos/Clips"
audio_desktop = "auto"    # or a pulse source name
audio_mic = "auto"        # or a source name, or "none"
mic_volume = 1.0
notify = true
sound = true
tray = true
```

## Quality bar

- The daemon (excluding ffmpeg) is essentially idle: no busy loops, and no polling faster
  than needed.
- Errors are human-readable. **No `unwrap()`/`expect()` on anything that can fail at
  runtime.**
- Unit tests: config parsing, hotkey parsing, segment selection/pruning, and ffmpeg argument
  building for each encoder.
- Dev mode `clipper run --test-source` uses lavfi `testsrc2` + `sine` instead of
  x11grab/pulse, so record → save can be tested without a display/GPU. Verify with ffprobe
  that a save gives a playable ~30 s MP4.
- `cargo clippy` clean (no warnings) and `cargo fmt`.

## Docs (README.md)

- One-paragraph description.
- Void install per GPU. NVIDIA: `void-repo-nonfree`, `nvidia`, and an ffmpeg with nvenc.
  AMD: `mesa-vaapi`, `libva-utils`. Common: `ffmpeg pipewire libnotify`, plus Rust via
  rustup or xbps. Run `clipper doctor` first.
- Autostart in an X session (`.xinitrc` / WM autostart). Explain why it must NOT be a system
  runit service: it needs DISPLAY and the user's audio session.
- Config reference.
- Troubleshooting: hotkey not firing, no tray icon (snixembed), black/no video, no audio,
  CPU fallback in use.
- Swapping GPUs: just run `clipper doctor` on the new PC; nothing else changes.

## How to work

1. Build in this order. `doctor` comes FIRST, and the user runs it on their machine
   before the recorder is built.
   doctor → recorder + buffer (test with `--test-source`) → save + IPC → hotkey →
   notifications/sound → tray → config polish → README.
2. After each milestone: run the tests + clippy + fmt, tell the user exactly what to try on
   their machine, and commit.
3. Ask before adding big dependencies or changing any design decision in this file.

## Testing audio-device following without disturbing playback

PipeWire refuses a monitor as the default source, so use a virtual mic:
`pactl load-module module-null-sink media.class=Audio/Source/Virtual sink_name=clipper_vmic channel_map=mono`,
then `pactl set-default-source clipper_vmic`, restore the original, and `unload-module`.
Unloading it while it is the default simulates unplugging a USB mic: PipeWire falls back,
and Clipper reloads within ~1 s. Verified 2026-12-06. The PC also has a second sink (GPU
HDMI audio), so output switching is a real use case.

## Measurements (GTX 1050 Ti PC, 1080p60, 20M, hq+bf2, 2026-12-06)

- Daemon: 4.5 MB RSS, 0% CPU. ffmpeg (real x11grab + 2 pulse inputs): ~21% of one core.
  Memory: ~385 MB RSS, of which ~270 MB is NVIDIA driver pinned memory (`/dev/nvidiactl`,
  `/dev/zero`), 55 MB x11grab shm and 24 MB heap. Without B-frames it's ~270 MB.
- tmpfs buffer: 17 completed segments (34 s) plus the one in progress, ~88 MB.
- `clipper save` end to end (release build, 30 s / 75 MB clip to the SSD): 0.35 s.
  The release binary is 1.35 MB.
- Concat of 15 segments → 30.02 s MP4 (stream copy, +faststart): 0.29 s. A/V start
  offset 21 ms, keyframes every 2.000 s, and every segment decodes on its own.

## Measurements after the fps work (GTX 1050 Ti, 1080p, desktop + mic, 2026-12-07)

- Real captured frames (ffmpeg dup counter with CFR output; dup≈drop pairs only in the
  first second): 60 fps 2785 frames in 46 s; 144 fps 3450 in 24 s. Before the relay:
  60 fps captured 25–45 real fps (≈248/600), 144 fps 15–55%.
- ffmpeg CPU 17–18% at 60 fps (was ~21% while dropping frames), 50–53% at 144; RSS 385 MB
  either way (x11grab queue stays 4). Clipper ~0% CPU, 5 MB. NVENC engine 21% / 48%.
- x11grab alone: interval stdev 0.014 ms at 60, 0.077 ms at 144; no late frames.
- Clip A/V sync (click test, see log): within ±5 ms at 60 and 144 fps.
- 30 s buffer → clips of exactly 30.000 s, keyframes 1.000 s apart, save 0.5 s.

## Out of scope for v0.1 (future ideas)

- Wayland / PipeWire screencast portal capture
- kmsgrab / NvFBC for lower capture overhead
- Multi-monitor capture / monitor selection
- Separate audio tracks (desktop vs mic)
- HEVC / AV1
- Clip trimming GUI
- Settings window
- Discord-size re-encode (e.g. fit under 10 MB)

## Decisions log

Record answers to open questions and any design changes here, with dates.

- 2026-12-06: Default hotkey is **Super+F10** (was Alt+F10), because xfwm4 binds Alt+F10 by
  default. Error messages/doctor still mention the XFCE conflict if a user picks Alt+F10.
- 2026-12-06: Default bitrate is **20M CBR** (was 12M) for better fast-motion quality on
  Pascal NVENC. This accepts ~80 MB RAM for the buffer and ~76 MB per 30 s clip.
- 2026-12-06: RGB→YUV conversion is done **on the GPU** for nvenc (bgr0 input) and vaapi
  (`hwupload,scale_vaapi=format=nv12`). x264 converts on the CPU as before.
- 2026-12-06: Mic stays **on by default** (`audio_mic = "auto"`), as in the spec.
- 2026-12-06: No `clap`. The CLI is parsed by hand (only run/save/status/quit/doctor and
  `--test-source`).
- 2026-12-06: Milestone 0 (`doctor`) done; all checks pass on the GTX 1050 Ti PC.
- 2026-12-06: NVENC uses `-tune hq -bf 2 -rc-lookahead 0` (lookahead set by the
  `nvenc_lookahead` config, 0..32). A/B at 20M CBR 1080p60 on the GTX 1050 Ti:
  `hq` with 0 B-frames is bit-identical to `ll`. ALL the gain comes from B-frames: on
  structured motion, 1 B-frame = +1.7 dB PSNR and 2 = +2.05 dB (SSIM 0.9917 → 0.9950); on
  grain/noise it's neutral (−0.15 dB). Cost per B-frame: ~57 MB more pinned host RAM in
  ffmpeg, and NVENC engine load +3..9 points. SM (shader) load and clocks are unchanged, so
  games aren't affected. Keyframes stay exactly 2.000 s apart.
- 2026-12-06: x11grab `-thread_queue_size 4` (64 let x11grab's SysV shared-memory frame pool
  grow to ~200 MB). Video uses `-filter:v` and audio its own `-filter_complex`.
- 2026-12-06: The buffer is cleared at every ffmpeg (re)start, so segments never mix runs
  (no timestamp jumps or encoder changes inside a clip). A crash loses at most the buffer.
- 2026-12-06: A forced `encoder` that doesn't work falls back to auto with a warning
  (needed for one config on two PCs).
- 2026-12-06: The default config file is written on first `run` (milestone 6 work pulled
  forward because doctor already promised it). A test keeps it in sync with
  `Config::default()`.
- 2026-12-06 (user): keep **2 B-frames** by default. It's configurable as
  `nvenc_bframes` (0-4) so a RAM-tight machine can trade quality for ~57 MB per B-frame.
- 2026-12-06 (user): **audio follows default-device changes live.** If the default sink
  or source changes (speakers → headphones, new mic), recording switches to the new
  device. A restart that starts a fresh buffer is acceptable. TODO (with milestone 2):
  first check whether pipewire-pulse makes ffmpeg's pulse input follow the default
  (`default` / `@DEFAULT_MONITOR@`). Otherwise compare `pactl get-default-sink/-source` on
  the 2 s housekeeping tick and restart the recorder with re-resolved sources. Explicit
  source names in the config never follow.
- 2026-12-06 (user): after an ffmpeg crash/restart the buffer **starts fresh**. Pre-crash
  footage is not kept. A save right after a restart gives a shorter clip, with a notice.
- 2026-12-06: Milestone 2 done (save + IPC + audio following). Concurrent saves are
  allowed (unique names). A save during startup or while recording is down gives a clear
  error. A save with < buffer_seconds available succeeds, with a "only N s" note.
- 2026-12-06 (user): **clip names include the focused window's title**:
  `clip_YYYY-MM-DD_HH-MM-SS_<Title>.mp4`. Read `_NET_ACTIVE_WINDOW` → `_NET_WM_NAME`
  (UTF-8), falling back to `WM_NAME`, at save time. Sanitise to `[A-Za-z0-9._-]` (other
  characters → `_`, runs collapsed, trimmed) and cut to ~40 chars. No window/title → the
  plain spec name. Do it with the hotkey milestone (needs the X connection). Not in test
  mode.
- 2026-12-06 (user): "Clip saved" notification is **plain** (no action buttons).
- 2026-12-06 (user): hotkey **ignores presses for 5 s after a save** (covers key-repeat
  and accidental double taps). This applies to the hotkey only; `clipper save` from the
  CLI/tray is not debounced.
- 2026-12-06 (user): add **`clipper autostart on|off`** (plus `status`), which writes/removes
  `~/.config/autostart/clipper.desktop` (`Exec=clipper run`). README still documents
  `.xinitrc` / WM autostart lines and why it is not a runit service.
- 2026-12-06: Milestone 3 done (hotkey, 5 s hotkey cooldown, window-title clip names,
  `clipper autostart`, doctor hotkey check). A taken hotkey is not fatal: the daemon
  records, `status`/`doctor` explain it and suggest binding `clipper save` instead.
  Verified live: XFCE's Alt+F10 is detected as taken, and Super+F10 is free.
- 2026-12-06 (user): built-in save sound = **soft two-note rising chime** (~0.25 s,
  quiet), synthesised in code as WAV, written to the tmpfs and played with pw-play →
  paplay. The freedesktop camera-shutter is still preferred if it's installed.
- 2026-12-06 (user): **no log file**. Logs go to stderr only. Messages must not say "see
  the log"; point to `clipper doctor` or to running `clipper` in a terminal.
- 2026-12-06 (user): **startup notification every time** ("Clipper is recording. Press
  Super+F10 to save the last 30 s."), sent when ffmpeg first really starts.
- 2026-12-06 (user): ffmpeg crash → ONE "recording stopped" notification, then ONE
  "recording resumed" once it works again. A crash loop doesn't repeat them.
- 2026-12-06: Milestone 4 done. Every notification was verified live with dbus-monitor.
  Release profile is now full LTO + codegen-units=1 + opt-level "s" (2.06 MB).
  Known/accepted: the chime plays through the default sink, so the desktop monitor
  records it into the buffer (as with ShadowPlay).
- 2026-12-06 (user): tray **left click opens the menu** (`MENU_ON_ACTIVATE`), same as
  right click; no accidental saves.
- 2026-12-06 (user): tray icon is a **built-in dot** (red recording / grey otherwise), not
  a theme icon, so it looks the same on both PCs.
- 2026-12-06: Milestone 5 done. The menu has a status line (disabled), "Save clip
  (Super+F10)" (disabled until something is recorded), Open clips folder, Edit config (with
  a one-time "changes apply after restart" notification), and Quit Clipper. Cost: +0.7 MB
  RSS, +2 threads, ~0.07% CPU when idle. Release binary 2.78 MB (ksni added ~0.7 MB).
- 2026-12-06 (user): **config changes apply automatically on save** (plus
  `clipper reload`). Video/audio changes restart recording (buffer starts fresh).
- 2026-12-06: Milestone 6 done (live reload, typo suggestions, all problems at once).
  Verified live: output_dir/hotkey/tray apply without a restart, fps restarts at
  30 fps, a two-step editor write is applied once, and a typo keeps the old settings.
  The user's unmodified default config was refreshed to the new header text.
- 2026-12-06 (user): install to **`~/.local/bin/clipper`** (on PATH, so the autostart
  `Exec=clipper` survives rebuilds). README: `cargo build --release && install -Dm755
  target/release/clipper ~/.local/bin/clipper`. Installed there on 2026-12-06.
- 2026-12-06 (user): **MIT** license (LICENSE, copyright shogun5454). The repository will
  be **github.com/shogun5454/clipper** (Cargo.toml `repository`; README clone URL). No
  remote has been configured or pushed by Claude.
- 2026-12-06: Milestone 7 done: README.md. It deviates from the spec's package list:
  `libnotify` isn't needed (notifications go over D-Bus directly). It lists `ffmpeg6`,
  `pulseaudio-utils` (pactl) and `xdg-utils`. Void's `rust` 1.99 is new enough
  (`rust-version = "1.89"` for `File::try_lock`; clippy's MSRV lint passes). The binary
  links only libc/libgcc/libm. `/dev/dri/renderD128` is 0666 here; the README mentions
  the `video` group as a fallback.
- 2026-12-06: Save sound: use the freedesktop camera-shutter if installed, else a short
  sound bundled in the binary (no extra package needed).
- 2026-12-07 (user): new `fps = "auto"` (RandR refresh of the recorded monitor) and
  `bitrate = "auto"` (sublinear: 20M × pixels/1080p × (fps/60)^0.75, rounded to 0.1M,
  1M–200M). Defaults: fps stays 60; bitrate default is "auto" (= 20M at 1080p60, so
  existing setups are unchanged). The user's untouched default config was switched to
  `bitrate = "auto"`.
- 2026-12-07 (user request): keyframes/segments every **1 s** (was 2 s). A/B on NVENC
  1080p60 20M (hard synthetic sources): no PSNR/SSIM loss (21.886→21.889 dB), same size.
  Clips are 30–31 s.
- 2026-12-07: x11grab already uses MIT-SHM (XCB shm) in ffmpeg 6.1; nothing to change.
- 2026-12-07: **pre-existing bug found and fixed: frames were silently dropped.** With
  ffmpeg's `pulse` inputs, ffmpeg 6.1's single-threaded scheduler stops reading video
  while audio (the lowest timestamp) waits for data; x11grab's 4-frame queue filled and
  capture ran at 25–45 fps at "60 fps" (CFR duplicates hid it). Also each input's clock
  starts at its own first packet and `amix` aligns by sample count, so a mic waking from
  suspend (~0.3 s) stayed out of sync all run. Bigger queues cost ~8 MB/frame and still
  failed at 144. Fix: the audio relay (`relay.rs`), `-copyts` with a shared base, and
  sample-count audio timestamps. Stamping on arrival (`-use_wallclock_as_timestamps`) was
  tried and measured ~0.4 s off (data waits in the pipe/avio buffer before being read).
- 2026-12-07: audio delay compensation is done **at save time** (`-copyts`, second
  `concat:` input with `-itsoffset -0.060`, `-avoid_negative_ts make_zero`). Doing it in
  the recorder would make ffmpeg hold video back by the same amount (scheduler again).
  Without `-copyts` in the save, ffmpeg zeroes each input separately and loses the
  audio's lead over the first frame (measured 88 ms error). Calibration: clicks played
  into two null sinks (desktop/mic), arrival wallclock from a separate parec, position in
  the buffer minus the 1.4 s MPEG-TS offset: 58–62 ms, desktop and mic within 2 ms.
- 2026-12-07 (user): mic noise suppression (RNNoise/nnnoiseless, gate) was prototyped
  and then **dropped at the user's request** ("skip the noise suppression and just work
  on frame rate"). No nnnoiseless dependency, no `mic_noise` setting.
- 2026-12-07: `clipper doctor` tests audio sources with `parec` (what recording uses) and
  warns when a device connects but sends no sound (seen with a game controller's mic).
- 2026-12-09: **CPU fallback after suspend (NVIDIA).** After 3 suspends, NVENC failed:
  `cuInit(0) failed -> CUDA_ERROR_UNKNOWN` (cuInit returns 999 even in a bare test
  program), while nvidia-smi, the libraries and /dev/nvidia-uvm looked fine. The nvidia580
  package ships elogind (`/usr/libexec/elogind/system-sleep/nvidia.sh`) and zzz hooks
  that call `nvidia-sleep.sh`, but `NVreg_PreserveVideoMemoryAllocations` was 0.
  Fix: `contrib/fix-nvidia-sleep.sh` (reload nvidia_uvm now, plus
  `/etc/modprobe.d/nvidia-sleep.conf` with Preserve=1 and TemporaryFilePath=/var/tmp,
  rebuilding the initramfs if nvidia.ko is in it). Clipper changes: "Error while
  filtering" is ffmpeg trailer noise, so the cuInit line is now shown; doctor gives a CUDA
  hint and warns when Preserve is 0 and not configured. Not added: a second elogind hook
  (it would run nvidia-sleep.sh twice). Also not added: automatic re-probing of the GPU
  encoder while on x264 (would be a design change).
