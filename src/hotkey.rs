//! Global hotkey: parsing ("Super+F10") and an X11 passive key grab on the root window.
//!
//! The grab is registered for every combination of the lock modifiers (CapsLock, NumLock,
//! ScrollLock), otherwise the key silently stops working when NumLock is on. NumLock and
//! ScrollLock masks are looked up from the server's modifier map, not assumed.

use anyhow::{bail, Context, Result};
use std::fmt;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, Keycode, Mapping, ModMask, Window};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

const XK_NUM_LOCK: u32 = 0xff7f;
const XK_SCROLL_LOCK: u32 = 0xff14;

/// A parsed hotkey: modifier mask plus one keysym.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    /// X modifier bits (Shift, Control, Mod1 = Alt, Mod4 = Super).
    pub mods: u16,
    pub keysym: u32,
}

const MOD_NAMES: &[(&str, u16)] = &[
    ("ctrl", 1 << 2),
    ("control", 1 << 2),
    ("shift", 1 << 0),
    ("alt", 1 << 3),
    ("mod1", 1 << 3),
    ("super", 1 << 6),
    ("win", 1 << 6),
    ("mod4", 1 << 6),
];

/// Named keys (lower-case) → X keysym. Letters, digits and F1-F35 are handled separately.
const KEY_NAMES: &[(&str, u32)] = &[
    ("print", 0xff61),
    ("printscreen", 0xff61),
    ("pause", 0xff13),
    ("scroll_lock", 0xff14),
    ("scrolllock", 0xff14),
    ("insert", 0xff63),
    ("delete", 0xffff),
    ("home", 0xff50),
    ("end", 0xff57),
    ("page_up", 0xff55),
    ("pageup", 0xff55),
    ("prior", 0xff55),
    ("page_down", 0xff56),
    ("pagedown", 0xff56),
    ("next", 0xff56),
    ("left", 0xff51),
    ("up", 0xff52),
    ("right", 0xff53),
    ("down", 0xff54),
    ("escape", 0xff1b),
    ("esc", 0xff1b),
    ("space", 0x20),
    ("tab", 0xff09),
    ("return", 0xff0d),
    ("enter", 0xff0d),
    ("backspace", 0xff08),
    ("menu", 0xff67),
    ("grave", 0x60),
    ("minus", 0x2d),
    ("equal", 0x3d),
    ("bracketleft", 0x5b),
    ("bracketright", 0x5d),
    ("semicolon", 0x3b),
    ("apostrophe", 0x27),
    ("comma", 0x2c),
    ("period", 0x2e),
    ("slash", 0x2f),
    ("backslash", 0x5c),
];

fn keysym_from_name(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=35).contains(&n).then(|| 0xffbe + n - 1);
    }
    if let Some(n) = lower
        .strip_prefix("kp_")
        .and_then(|n| n.parse::<u32>().ok())
    {
        return (n <= 9).then(|| 0xffb0 + n);
    }
    let mut chars = lower.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            return Some(c as u32);
        }
    }
    KEY_NAMES.iter().find(|(n, _)| *n == lower).map(|(_, k)| *k)
}

fn keysym_name(sym: u32) -> String {
    match sym {
        0xffbe..=0xffe0 => format!("F{}", sym - 0xffbe + 1),
        0xffb0..=0xffb9 => format!("KP_{}", sym - 0xffb0),
        0x61..=0x7a => ((sym as u8) as char).to_ascii_uppercase().to_string(),
        0x30..=0x39 => ((sym as u8) as char).to_string(),
        _ => KEY_NAMES
            .iter()
            .find(|(_, k)| *k == sym)
            .map(|(n, _)| {
                let mut c = n.chars();
                c.next()
                    .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                    .unwrap_or_default()
            })
            .unwrap_or_else(|| format!("0x{sym:x}")),
    }
}

/// Parse "Super+F10", "ctrl + shift + s", "Print"... Errors are user-facing.
pub fn parse(spec: &str) -> Result<Hotkey, String> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!(
            "{spec:?} is not a valid hotkey (example: \"Super+F10\")"
        ));
    }
    let (key, mods) = parts.split_last().ok_or("empty hotkey")?;
    let mut mask = 0u16;
    for m in mods {
        let bit = MOD_NAMES
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(m))
            .map(|(_, b)| *b)
            .ok_or_else(|| format!("unknown modifier {m:?} (use Ctrl, Shift, Alt or Super)"))?;
        mask |= bit;
    }
    let keysym = keysym_from_name(key).ok_or_else(|| {
        format!("unknown key {key:?} (examples: F10, Print, S, 5, Page_Up, KP_1)")
    })?;
    Ok(Hotkey { mods: mask, keysym })
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, bit) in [
            ("Ctrl", 1u16 << 2),
            ("Shift", 1 << 0),
            ("Alt", 1 << 3),
            ("Super", 1 << 6),
        ] {
            if self.mods & bit != 0 {
                write!(f, "{name}+")?;
            }
        }
        write!(f, "{}", keysym_name(self.keysym))
    }
}

/// All subsets of the given lock masks (each grab must be repeated for every one).
pub fn lock_combinations(locks: &[u16]) -> Vec<u16> {
    let mut out = vec![0u16];
    for &l in locks.iter().filter(|l| **l != 0) {
        let extra: Vec<u16> = out.iter().map(|c| c | l).collect();
        out.extend(extra);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Tracks press/release to swallow auto-repeat: only the first press of a hold fires.
#[derive(Debug, Default)]
pub struct RepeatFilter {
    held: bool,
}

impl RepeatFilter {
    /// Returns true if this press should trigger.
    pub fn press(&mut self) -> bool {
        !std::mem::replace(&mut self.held, true)
    }
    pub fn release(&mut self) {
        self.held = false;
    }
}

/// An active grab on its own X connection.
pub struct Grab {
    conn: RustConnection,
    root: Window,
    hotkey: Hotkey,
    keycodes: Vec<Keycode>,
    combos: Vec<u16>,
}

/// Why the hotkey listener stopped.
#[derive(Debug, Clone)]
pub enum Stopped {
    /// The X server went away (session ended).
    DisplayLost(String),
    Failed(String),
}

/// Why grabbing failed.
#[derive(Debug)]
pub enum GrabError {
    /// Another client already grabbed this combination.
    Taken,
    /// No key on the current keyboard layout produces this keysym.
    NoSuchKey,
    Other(anyhow::Error),
}

impl fmt::Display for GrabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrabError::Taken => write!(f, "another program already uses this key combination"),
            GrabError::NoSuchKey => write!(f, "no key on your keyboard layout produces it"),
            GrabError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for GrabError {
    fn from(e: anyhow::Error) -> Self {
        GrabError::Other(e)
    }
}

/// User-facing explanation for a failed grab: (problem, what to do instead).
pub fn grab_failure_parts(hotkey: &str, err: &GrabError) -> (String, String) {
    let mut problem = format!("the hotkey {hotkey} can't be used: {err}");
    if matches!(err, GrabError::Taken) && hotkey.eq_ignore_ascii_case("alt+f10") {
        problem.push_str(" (XFCE's window manager uses Alt+F10 for \"maximize window\")");
    }
    let fix = "choose another `hotkey` in the config, or bind the command `clipper save` to a \
               key in your desktop's keyboard settings (XFCE: Settings → Keyboard → \
               Application Shortcuts; i3: bindsym; sxhkd)"
        .to_string();
    (problem, fix)
}

pub fn grab_failure_help(hotkey: &str, err: &GrabError) -> String {
    let (problem, fix) = grab_failure_parts(hotkey, err);
    format!("{problem}. Fix: {fix}.")
}

impl Grab {
    /// Connect to $DISPLAY and grab the hotkey (all lock-modifier combinations).
    pub fn new(hotkey: Hotkey) -> Result<Grab, GrabError> {
        let (conn, screen) = x11rb::connect(None).context("cannot connect to the X display")?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .context("X server reported no screens")?
            .root;
        enable_detectable_autorepeat(&conn);
        let mut g = Grab {
            conn,
            root,
            hotkey,
            keycodes: Vec::new(),
            combos: Vec::new(),
        };
        g.regrab()?;
        Ok(g)
    }

    /// (Re)compute keycodes and lock masks from the current keyboard mapping and grab.
    fn regrab(&mut self) -> Result<(), GrabError> {
        self.ungrab();
        let keycodes = keycodes_for(&self.conn, self.hotkey.keysym)?;
        if keycodes.is_empty() {
            return Err(GrabError::NoSuchKey);
        }
        let num = modifier_mask_for(&self.conn, XK_NUM_LOCK)?;
        let scroll = modifier_mask_for(&self.conn, XK_SCROLL_LOCK)?;
        let combos = lock_combinations(&[u16::from(ModMask::LOCK), num, scroll]);
        // Send every grab, then check them all (one round trip each, but only at startup).
        let mut cookies = Vec::new();
        for &kc in &keycodes {
            for &c in &combos {
                let cookie = self
                    .conn
                    .grab_key(
                        false,
                        self.root,
                        ModMask::from(self.hotkey.mods | c),
                        kc,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .context("X connection failed")?;
                cookies.push(cookie);
            }
        }
        let mut taken = false;
        for cookie in cookies {
            match cookie.check() {
                Ok(()) => {}
                Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Access => taken = true,
                Err(e) => return Err(GrabError::Other(e.into())),
            }
        }
        self.keycodes = keycodes;
        self.combos = combos;
        if taken {
            self.ungrab();
            return Err(GrabError::Taken);
        }
        Ok(())
    }

    fn ungrab(&mut self) {
        for &kc in &self.keycodes {
            for &c in &self.combos {
                let _ = self
                    .conn
                    .ungrab_key(kc, self.root, ModMask::from(self.hotkey.mods | c));
            }
        }
        let _ = self.conn.flush();
        self.keycodes.clear();
    }

    /// Block on X events forever, calling `on_press` once per physical key press.
    /// Returns only if the X connection is lost or re-grabbing fails.
    pub fn run(mut self, on_press: impl Fn()) -> Stopped {
        let mut filter = RepeatFilter::default();
        loop {
            let event = match self.conn.wait_for_event() {
                Ok(e) => e,
                Err(e) => {
                    return Stopped::DisplayLost(format!(
                        "lost the connection to the X server ({e})"
                    ))
                }
            };
            match event {
                Event::KeyPress(ev) if self.keycodes.contains(&ev.detail) => {
                    if filter.press() {
                        on_press();
                    }
                }
                Event::KeyRelease(ev) if self.keycodes.contains(&ev.detail) => filter.release(),
                Event::MappingNotify(ev)
                    if ev.request == Mapping::KEYBOARD || ev.request == Mapping::MODIFIER =>
                {
                    // Layout or modifier map changed: keycodes/lock masks may differ now.
                    log::debug!("keyboard mapping changed; re-grabbing the hotkey");
                    if let Err(e) = self.regrab() {
                        return Stopped::Failed(format!(
                            "the hotkey stopped working after a keyboard layout change: {e}"
                        ));
                    }
                }
                _ => {}
            }
        }
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        self.ungrab();
    }
}

/// Ask XKB to report a held key as repeated presses without fake releases, so a hold is
/// recognised exactly. Without XKB we still work (release+press pairs look like new
/// presses, which the daemon's cooldown absorbs).
fn enable_detectable_autorepeat(conn: &RustConnection) {
    let ok = conn
        .xkb_use_extension(1, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.supported);
    if !ok {
        log::debug!("XKB not available; hotkey repeat detection is approximate");
        return;
    }
    let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
    let res = conn
        .xkb_per_client_flags(
            xkb::ID::USE_CORE_KBD.into(),
            flag,
            flag,
            0u32.into(),
            0u32.into(),
            0u32.into(),
        )
        .ok()
        .and_then(|c| c.reply().ok());
    if res.is_none() {
        log::debug!("could not enable XKB detectable auto-repeat");
    }
}

/// Every keycode whose mapping contains `keysym` (in any column).
fn keycodes_for(conn: &RustConnection, keysym: u32) -> Result<Vec<Keycode>> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let reply = conn
        .get_keyboard_mapping(min, max - min + 1)
        .context("X connection failed")?
        .reply()
        .context("could not read the keyboard mapping")?;
    let per = usize::from(reply.keysyms_per_keycode).max(1);
    Ok(reply
        .keysyms
        .chunks(per)
        .enumerate()
        .filter(|(_, syms)| syms.contains(&keysym))
        .filter_map(|(i, _)| u8::try_from(usize::from(min) + i).ok())
        .collect())
}

/// The modifier bit (Mod1..Mod5...) that a lock key like Num_Lock is mapped to, or 0.
fn modifier_mask_for(conn: &RustConnection, keysym: u32) -> Result<u16> {
    let codes = keycodes_for(conn, keysym)?;
    if codes.is_empty() {
        return Ok(0);
    }
    let reply = conn
        .get_modifier_mapping()
        .context("X connection failed")?
        .reply()
        .context("could not read the modifier mapping")?;
    let per = usize::from(reply.keycodes_per_modifier()).max(1);
    Ok(reply
        .keycodes
        .chunks(per)
        .enumerate()
        .filter(|(_, kcs)| kcs.iter().any(|k| codes.contains(k)))
        .map(|(i, _)| 1u16 << i)
        .fold(0, |a, b| a | b))
}

/// Grab the hotkey and listen on a background thread. Returns an error (with help text)
/// if the key can't be grabbed. `on_lost` is called if listening stops later.
/// A running hotkey listener. [`Listener::stop`] releases the key again (used when the
/// hotkey is changed in the config while Clipper runs).
pub struct Listener {
    pub hotkey: Hotkey,
    stopping: Arc<AtomicBool>,
    /// A duplicate of the X connection's socket, used to wake the listener thread.
    socket: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Stop listening. Shutting the socket down wakes the blocked thread; the X server
    /// drops the client and with it every grab.
    pub fn stop(mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // SAFETY: `socket` is our own valid duplicate of the X connection's fd.
        unsafe {
            libc::shutdown(self.socket.as_raw_fd(), libc::SHUT_RDWR);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Grab the hotkey and listen on a background thread. `on_lost` is called if listening
/// stops on its own later (not after [`Listener::stop`]).
pub fn start(
    spec: &str,
    on_press: impl Fn() + Send + 'static,
    on_lost: impl Fn(Stopped) + Send + 'static,
) -> Result<Listener> {
    let hotkey = parse(spec).map_err(|e| anyhow::anyhow!("`hotkey`: {e}"))?;
    // Right after another listener stopped, the server may not have released its grab
    // yet: retry "taken" briefly.
    let mut tries = 0;
    let grab = loop {
        match Grab::new(hotkey) {
            Ok(g) => break g,
            Err(GrabError::Taken) if tries < 5 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => bail!(grab_failure_help(spec, &e)),
        }
    };
    let socket = grab
        .conn
        .stream()
        .as_fd()
        .try_clone_to_owned()
        .context("could not duplicate the X connection")?;
    let stopping = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stopping);
    let thread = std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            let why = grab.run(on_press);
            if !stop_flag.load(Ordering::SeqCst) {
                on_lost(why);
            }
        })
        .context("could not start the hotkey thread")?;
    Ok(Listener {
        hotkey,
        stopping,
        socket,
        thread: Some(thread),
    })
}

/// Can the hotkey be grabbed right now? (For `clipper doctor`; releases it again.)
/// Err is (problem, fix).
pub fn probe(spec: &str) -> Result<Hotkey, (String, String)> {
    let hotkey = parse(spec).map_err(|e| (e, "fix `hotkey` in the config".to_string()))?;
    Grab::new(hotkey)
        .map(|_g| hotkey)
        .map_err(|e| grab_failure_parts(spec, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: u16 = 1;
    const CTRL: u16 = 1 << 2;
    const ALT: u16 = 1 << 3;
    const SUPER: u16 = 1 << 6;

    #[test]
    fn parses_common_hotkeys() {
        assert_eq!(
            parse("Super+F10"),
            Ok(Hotkey {
                mods: SUPER,
                keysym: 0xffc7
            })
        );
        assert_eq!(
            parse("alt+f10"),
            Ok(Hotkey {
                mods: ALT,
                keysym: 0xffc7
            })
        );
        assert_eq!(
            parse(" Ctrl + Shift + s "),
            Ok(Hotkey {
                mods: CTRL | SHIFT,
                keysym: 0x73
            })
        );
        assert_eq!(parse("Print").map(|h| (h.mods, h.keysym)), Ok((0, 0xff61)));
        assert_eq!(parse("Win+5").map(|h| h.keysym), Ok(0x35));
        assert_eq!(parse("Control+Page_Up").map(|h| h.keysym), Ok(0xff55));
        assert_eq!(parse("F1").map(|h| h.keysym), Ok(0xffbe));
        assert_eq!(parse("F35").map(|h| h.keysym), Ok(0xffe0));
        assert_eq!(parse("KP_7").map(|h| h.keysym), Ok(0xffb7));
    }

    #[test]
    fn rejects_bad_hotkeys() {
        for bad in [
            "",
            "Super+",
            "+F10",
            "Hyper+F10",
            "Super+F36",
            "Super+Banana",
            "Ctrl++",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should fail");
        }
        let e = parse("Meta+F10").unwrap_err();
        assert!(e.contains("unknown modifier"), "{e}");
    }

    #[test]
    fn display_is_canonical() {
        for (input, shown) in [
            ("super+f10", "Super+F10"),
            ("shift+ctrl+s", "Ctrl+Shift+S"),
            ("Alt+Print", "Alt+Print"),
            ("super+page_down", "Super+Page_down"),
        ] {
            assert_eq!(parse(input).unwrap().to_string(), shown);
        }
    }

    #[test]
    fn lock_combos() {
        // Caps (Lock=2), NumLock on Mod2 (16), ScrollLock unmapped (0) → 4 combinations.
        assert_eq!(lock_combinations(&[2, 16, 0]), vec![0, 2, 16, 18]);
        assert_eq!(lock_combinations(&[2, 16, 32]).len(), 8);
        assert_eq!(lock_combinations(&[]), vec![0]);
    }

    #[test]
    fn holding_fires_once() {
        let mut f = RepeatFilter::default();
        assert!(f.press());
        assert!(!f.press()); // auto-repeat while held
        assert!(!f.press());
        f.release();
        assert!(f.press());
    }

    /// Live test against the real X server using XTEST fake key events.
    /// Run with: `cargo test -- --ignored live_hotkey` (needs DISPLAY, no running Clipper).
    #[test]
    #[ignore = "needs a live X display; toggles NumLock/CapsLock briefly"]
    fn live_hotkey() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        use x11rb::protocol::xtest::ConnectionExt as _;
        use x11rb::wrapper::ConnectionExt as _;

        let hk = parse("Super+F10").unwrap();
        let grab = Grab::new(hk).expect("grab Super+F10");
        // A second client must be refused.
        assert!(matches!(Grab::new(hk), Err(GrabError::Taken)));

        let count = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&count);
        std::thread::spawn(move || {
            grab.run(move || {
                c2.fetch_add(1, Ordering::SeqCst);
            })
        });

        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let code = |sym: u32| keycodes_for(&conn, sym).unwrap()[0];
        let (sup, f10, num, caps) = (code(0xffeb), code(0xffc7), code(0xff7f), code(0xffe5));
        let key = |kc: u8, down: bool| {
            let t = if down { 2 } else { 3 }; // KeyPress / KeyRelease
            conn.xtest_fake_input(t, kc, 0, root, 0, 0, 0).unwrap();
            conn.sync().unwrap();
        };
        let tap = |kc: u8| {
            key(kc, true);
            key(kc, false);
        };
        let combo = |hold: Duration| {
            key(sup, true);
            key(f10, true);
            std::thread::sleep(hold);
            key(f10, false);
            key(sup, false);
            std::thread::sleep(Duration::from_millis(150));
        };
        let n = || count.load(Ordering::SeqCst);

        combo(Duration::from_millis(30));
        assert_eq!(n(), 1, "single press");
        combo(Duration::from_millis(1500)); // server auto-repeat kicks in after ~500 ms
        assert_eq!(n(), 2, "a long hold must count once");
        tap(num); // NumLock on
        combo(Duration::from_millis(30));
        tap(num); // NumLock back off
        assert_eq!(n(), 3, "with NumLock");
        tap(caps);
        combo(Duration::from_millis(30));
        tap(caps);
        assert_eq!(n(), 4, "with CapsLock");

        // A stoppable listener releases the key, and the same key can be taken again.
        let lost = Arc::new(AtomicUsize::new(0));
        let l2 = Arc::clone(&lost);
        let listener = start(
            "Ctrl+Shift+F11",
            || {},
            move |_| {
                l2.fetch_add(1, Ordering::SeqCst);
            },
        )
        .expect("grab Ctrl+Shift+F11");
        listener.stop();
        let again = start("Ctrl+Shift+F11", || {}, |_| {}).expect("re-grab after stop");
        again.stop();
        assert_eq!(
            lost.load(Ordering::SeqCst),
            0,
            "stop() is not reported as lost"
        );
    }

    #[test]
    fn help_mentions_alternatives() {
        let h = grab_failure_help("Alt+F10", &GrabError::Taken);
        assert!(h.contains("maximize window"));
        assert!(h.contains("clipper save"));
        let h = grab_failure_help("Super+F10", &GrabError::NoSuchKey);
        assert!(!h.contains("maximize"));
    }
}
