# Clipper

Instant replay for Linux on X11: Clipper quietly keeps the last 30 seconds of your screen,
desktop audio and microphone in RAM, and saves them as an MP4 when you press
**Super+F10**. It's a small Rust daemon that drives your system's `ffmpeg`, encodes on
the GPU (NVIDIA NVENC or AMD/Intel VAAPI, with a CPU fallback), and never touches the disk
until you save. Saving a clip takes well under a second because nothing is re-encoded.
Built for Void Linux (runit, xbps, PipeWire), it works the same on an NVIDIA and an AMD
machine without changing a single setting.

- Hotkey, tray icon, or `clipper save` to save a clip
- Notification and a soft chime when a clip is saved
- Desktop audio and microphone mixed into one track, following your default devices live
- Clips named after the game or window: `clip_2026-12-06_21-13-19_Counter-Strike_2.mp4`
- `clipper doctor` checks your machine and tells you the exact `xbps-install` command for
  anything missing
- Config changes apply as soon as you save the file

## Install (Void Linux)

### 1. Common packages

```sh
sudo xbps-install -S ffmpeg6 pipewire pulseaudio-utils xdg-utils git rust cargo
```

- **`ffmpeg6`**, not `ffmpeg`: the plain `ffmpeg` package is the old 4.4 series.
- PipeWire must be running with its PulseAudio server (pipewire-pulse); `pactl info`
  should say `Server Name: PulseAudio (on PipeWire ...)`.
- You need a notification daemon (XFCE has one; otherwise e.g. `dunst`).
- Void's `rust` package is recent enough. No `-devel` packages are needed: the binary
  only links against libc.

### 2. GPU driver (for hardware encoding)

**NVIDIA** (proprietary driver, from the nonfree repo):

```sh
sudo xbps-install -S void-repo-nonfree && sudo xbps-install -S
sudo xbps-install nvidia580    # GTX 9xx / 10xx (Maxwell, Pascal), e.g. GTX 1050 Ti
sudo xbps-install nvidia       # RTX 20xx and newer (Turing+)
sudo xbps-install nvidia470    # GTX 6xx / 7xx (Kepler)
```

The plain `nvidia` package dropped GTX 9xx/10xx cards, so those need `nvidia580`.
`clipper doctor` names the right package for your card. Reboot afterwards.

**AMD or Intel** (Mesa):

```sh
sudo xbps-install -S mesa-dri mesa-vaapi libva-utils
vainfo    # should list VAProfileH264... : VAEntrypointEncSlice
```

### 3. Build and install Clipper

```sh
git clone https://github.com/shogun5454/clipper
cd clipper
cargo build --release
install -Dm755 target/release/clipper ~/.local/bin/clipper
```

`~/.local/bin` must be on your `PATH` (it is on most setups; otherwise add
`export PATH="$HOME/.local/bin:$PATH"` to `~/.profile`). To update later, `git pull` and
repeat the last two commands, then restart Clipper (`clipper quit; clipper &`).

### 4. Check everything

```sh
clipper doctor
```

```
Video encoders (real 1-second test encodes at 1920x1080, 60 fps, 20M)
  [ OK ] h264_nvenc works (NVIDIA GPU encoding)
  [INFO] h264_vaapi does not work: ...
         expected on NVIDIA's proprietary driver (it has no VAAPI encoder); NVENC is used instead
  [ OK ] libx264 works (CPU encoding)
  [ OK ] => Clipper will use: h264_nvenc
...
Everything looks good. Clipper is ready.
```

Doctor really test-encodes with every encoder, test-records your screen and audio
devices, checks the hotkey, the notification daemon, the tray, and the RAM disk for the
buffer. Anything that FAILs comes with the command that fixes it.

### Optional extras

| Package | What for |
|---|---|
| `snixembed` | Tray icon on bars that only support old-style (XEmbed) trays: i3bar, polybar, stalonetray, ... Run `snixembed &` before Clipper. XFCE, KDE and LXQt don't need it. |
| `sound-theme-freedesktop` | Use the freedesktop camera-shutter sound instead of Clipper's built-in chime. |
| `dex` | Runs XDG autostart entries in plain window managers (`dex -a`). |

## Usage

```sh
clipper &            # start (same as `clipper run`)
```

Wait about 30 seconds for the buffer to fill, then press **Super+F10**. You'll hear a
chime and see "Clip saved"; the clip is in `~/Videos/Clips`.

| Command | |
|---|---|
| `clipper` / `clipper run` | Start the daemon (only one can run). |
| `clipper save` | Save a clip now (handy to bind to a key in your WM). |
| `clipper status` | Is it recording, how much is ready, which encoder/audio/hotkey, last clip. |
| `clipper reload` | Apply config changes now (normally automatic). |
| `clipper quit` | Stop the daemon (waits for clips still being written). |
| `clipper doctor` | Check this machine; exit code 1 if something FAILs. |
| `clipper autostart on\|off` | Start Clipper when you log in. |

**Tray icon:** a red dot while recording (grey while starting, or if recording is down).
Click it for: Save clip, Open clips folder, Edit config, Quit Clipper. Hovering shows how
many seconds are ready.

**Clips** are `clip_YYYY-MM-DD_HH-MM-SS_<window title>.mp4`: H.264 + AAC, 30–31 seconds
(cut on 1-second keyframes), "fast start" MP4 that plays in browsers and uploads to
Discord as is. At 1080p60 (20 Mbit/s) a clip is about 75 MB.

**Holding the hotkey** saves one clip; presses within 5 seconds of a hotkey save are
ignored (so a double tap doesn't make two clips). `clipper save` and the tray aren't
limited.

## Start at login

```sh
clipper autostart on      # off / status
```

This writes `~/.config/autostart/clipper.desktop`, which XFCE, LXQt, MATE, KDE and GNOME
start at login. Plain window managers don't read that folder; instead add one line to your
WM's startup:

```sh
# ~/.xinitrc (before the final `exec <your WM>`)
clipper &
# i3 / sway-style config
exec --no-startup-id clipper
# bspwm (bspwmrc), openbox (autostart), etc.
clipper &
```

(or run `dex -a` from there to start all XDG autostart entries).

**Why not a runit service?** Void's runit services start at boot, as root, outside your
login. Clipper has to live *inside* your graphical session: it needs your `DISPLAY` and X
authority to capture the screen and grab the hotkey, your PipeWire session for audio, and
your D-Bus session bus for notifications and the tray. A system service has none of these.
Clipper starts with your session and exits by itself when the X session ends.

## Configuration

`~/.config/clipper/clipper.toml` is created with commented defaults the first time
Clipper runs (tray → Edit config opens it). **A running Clipper applies changes as soon as
you save the file.** If something is wrong you get a notification that names the setting
(with a suggestion for typos), and the old settings stay in use.

| Setting | Default | |
|---|---|---|
| `buffer_seconds` | `30` | Length of a saved clip (5–600). RAM use ≈ bitrate × seconds. |
| `fps` | `60` | Frames per second (1–240), or `"auto"` = your monitor's refresh rate (e.g. 144 on a 144 Hz screen; 60 if it can't be read). Capture and encoding use the same rate. |
| `bitrate` | `"auto"` | Constant video bitrate. `"auto"` scales with resolution and frame rate: 20M at 1080p60, 38.6M at 1080p144, 35.6M at 1440p60, 8.9M at 720p60. Or a fixed value like `"12M"`, `"8000k"` (0.5M–200M). RAM ≈ bitrate × buffer seconds. |
| `encoder` | `"auto"` | `auto` (nvenc → vaapi → x264, first that works), `nvenc`, `vaapi`, `x264`. A forced encoder that doesn't work on this PC falls back to auto. |
| `nvenc_lookahead` | `0` | NVIDIA only: rate-control lookahead (0–32 frames). Slightly better quality, costs GPU time. |
| `nvenc_bframes` | `2` | NVIDIA only: B-frames (0–4). Better quality in motion (~+2 dB); each costs ~57 MB RAM in ffmpeg. |
| `resolution` | `"auto"` | Native monitor size, or e.g. `"1280x720"` to scale down. |
| `hotkey` | `"Super+F10"` | Modifiers `Ctrl`, `Shift`, `Alt`, `Super`; keys like `F1`–`F24`, `A`–`Z`, `0`–`9`, `Print`, `Pause`, `Insert`, `Home`, `Page_Up`, `KP_1`. |
| `output_dir` | `"~/Videos/Clips"` | Where clips go. |
| `audio_desktop` | `"auto"` | What you hear (default output's monitor), `"none"`, or a source name from `pactl list short sources`. |
| `audio_mic` | `"auto"` | Default microphone, `"none"`, or a source name. |
| `mic_volume` | `1.0` | Microphone level in the mix (0.0–4.0). Applies instantly. |
| `notify` | `true` | Desktop notifications. |
| `sound` | `true` | Chime when a clip is saved. |
| `tray` | `true` | Tray icon. |

Changing the video or audio settings restarts the recording, so the replay buffer starts
over; the other settings change instantly. With `"auto"` audio, Clipper follows your
default devices: switch to headphones or plug in another mic and it switches too.

## How it works

`ffmpeg` captures the screen (x11grab, via MIT-SHM shared memory), encodes on the GPU,
and writes 1-second MPEG-TS segments to a RAM disk (`$XDG_RUNTIME_DIR/clipper`).
Clipper itself records the desktop audio and the mic with `parec`, mixes them, and feeds
ffmpeg one audio stream through a pipe, timed by the same clock as the video. (Letting
ffmpeg record PulseAudio directly made it skip screen frames: only 25–45 of 60 frames
per second were real.) Clipper deletes segments older than the buffer. Saving joins the
newest segments without re-encoding into a temporary file in the clips folder and renames
it into place, so a half-written clip never appears. If ffmpeg crashes or stalls,
Clipper restarts it (backing off up to 30 s) and tells you once.

Measured on a GTX 1050 Ti (1920x1080, desktop audio + mic, every frame captured):

| | 60 fps, 20M | 144 fps, 38.6M |
|---|---|---|
| Clipper daemon | ~5 MB RAM, ~0% CPU | same |
| ffmpeg | ~18% of one CPU core; ~385 MB RAM, most of it NVIDIA driver buffers | ~50% of one core; ~385 MB |
| Replay buffer (RAM disk) | ~85 MB | ~155 MB |
| Saving a 30 s clip | ~0.5 s | |
| Audio/video sync in clips | within ±5 ms | within ±5 ms |
| GPU | uses the separate NVENC video engine; game (shader) load is unaffected |

## Troubleshooting

Start with **`clipper doctor`**. To see Clipper's log, quit it and run `clipper` in a
terminal; `RUST_LOG=debug clipper` also prints the exact ffmpeg command.

**The hotkey does nothing.** Check `clipper status` → `hotkey:`. If another program
already uses the combination (XFCE uses Alt+F10 for "maximize window"), pick another
`hotkey`, or bind the command `clipper save` to a key yourself (XFCE: Settings →
Keyboard → Application Shortcuts; i3: `bindsym`; or sxhkd). The hotkey works with
NumLock and CapsLock on.

**No tray icon.** Your bar needs a StatusNotifierItem tray. XFCE, KDE and LXQt panels
have one; i3bar, polybar and stalonetray only speak the older XEmbed protocol: install
`snixembed` and start it before Clipper. `clipper doctor` tells you which case you're in.
Everything works without the tray too.

**Black or no video.** Clipper records X11 only (not Wayland sessions). Check doctor's
"Display" section; it test-captures a frame.

**No sound in clips.** `pactl info` must work (pipewire-pulse running), and `parec`
(package `pulseaudio-utils`) must be installed. Check doctor's "Audio" section, which
test-records both sources and warns about a device that connects but sends no sound. If your default input is a monitor of
an output (some setups), set `audio_mic` to your real mic from `pactl list short sources`.

**"Clipper is using CPU encoding".** No GPU encoder passed the test. On NVIDIA: is the
driver loaded and the right package installed (`nvidia580` for GTX 9xx/10xx)? Is ffmpeg
from `ffmpeg6`? On AMD/Intel: install `mesa-vaapi` and check `vainfo`. If doctor reports
permission errors on `/dev/dri/renderD*`, add yourself to the `video` group
(`sudo usermod -aG video $USER`, then log in again). Doctor shows the exact error per
encoder.

**CPU encoding after the PC woke from sleep (NVIDIA).** If doctor shows
`cuInit(0) failed -> CUDA_ERROR_UNKNOWN`, CUDA (which NVENC needs) didn't survive
suspend. The NVIDIA driver only keeps its state across sleep with
`NVreg_PreserveVideoMemoryAllocations=1`, which is off by default. To fix it, run this
in Clipper's source folder, then reboot:

```sh
sudo sh contrib/fix-nvidia-sleep.sh
```

It reloads `nvidia_uvm`, so GPU encoding works again right away (then restart Clipper).
It also turns the option on in `/etc/modprobe.d/nvidia-sleep.conf`, rebuilding the
initramfs if the driver loads from it. The sleep hooks that use the option come with
the nvidia package. For a one-off fix without the script, run
`sudo modprobe -r nvidia_uvm && sudo modprobe nvidia_uvm`, or reboot.

**A clip is shorter than 30 s.** The buffer starts over when recording (re)starts: right
after Clipper starts, after a crash, a config change, or an audio-device switch. The
notification says how much was available.

**The chime is audible in my next clip.** Clipper records what you hear, including its own
sound; saving two clips within 30 seconds catches it. Set `sound = false` if that bothers
you.

## Switching GPUs (e.g. GTX 1050 Ti → RX 5700 XT)

Nothing in Clipper changes; the encoder is detected every time it starts. On the new
machine install the Mesa packages (`mesa-dri mesa-vaapi libva-utils`), remove the NVIDIA
driver if you're moving the same install, and run `clipper doctor`: it should end with
`=> Clipper will use: h264_vaapi`. The `nvenc_*` settings are simply ignored on AMD.

## Not supported (yet)

Wayland, choosing a monitor on multi-monitor setups (the primary monitor is recorded),
separate desktop/mic audio tracks, HEVC/AV1, trimming clips, a settings window,
re-encoding to fit Discord's size limit.

## Development

```sh
cargo build && cargo test
cargo clippy --all-targets -- -D warnings && cargo fmt
./target/debug/clipper run --test-source   # whole pipeline with a test pattern, no screen/mic
cargo test -- --ignored live_hotkey        # presses the hotkey for real via XTEST (needs X)
```

`CLAUDE.md` holds the full design notes and decisions.

## License

MIT, see [LICENSE](LICENSE).
