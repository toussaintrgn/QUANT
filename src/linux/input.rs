//! Input for Auto clicker, Remote Touchpad and global shortcuts.
//!
//! Virtual devices use uinput and shortcuts read evdev, so the same code works
//! on X11 and every Wayland compositor. Both need access to the `input` group.
use quant::engine::Result;
use serde_json::Value as V;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
/// Range of the absolute pointer, spread over the whole desktop.
pub const RANGE: i32 = 65535;

/// Only used on macOS.
pub const SETTINGS: &str = "";
pub const SETUP: &str = "sudo usermod -aG input \"$USER\" && echo 'KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\", OPTIONS+=\"static_node=uinput\"' | sudo tee /etc/udev/rules.d/70-quant-uinput.rules && sudo modprobe uinput && sudo udevadm control --reload && sudo udevadm trigger /dev/uinput";

const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_SETUP: libc::c_ulong = 0x405c5503;
const UI_ABS_SETUP: libc::c_ulong = 0x401c5504;
const UI_SET_EVBIT: libc::c_ulong = 0x40045564;
const UI_SET_KEYBIT: libc::c_ulong = 0x40045565;
const UI_SET_RELBIT: libc::c_ulong = 0x40045566;
const UI_SET_ABSBIT: libc::c_ulong = 0x40045567;

const KEYS: &[(&str, u16)] = &[
    ("backspace", 14),
    ("leftctrl", 29),
    ("v", 47),
    ("space", 57),
    ("pageup", 104),
    ("left", 105),
    ("right", 106),
    ("pagedown", 109),
    ("delete", 111),
    ("volumedown", 114),
    ("volumeup", 115),
    ("nextsong", 163),
    ("playpause", 164),
    ("previoussong", 165),
];
fn key(name: &str) -> u16 {
    KEYS.iter().find(|k| k.0 == name).map_or(0, |k| k.1)
}

fn event(kind: u16, code: u16, value: i32) -> Vec<u8> {
    // SAFETY: input_event is plain old data without padding on Linux targets.
    unsafe {
        let mut e: libc::input_event = std::mem::zeroed();
        e.type_ = kind;
        e.code = code;
        e.value = value;
        std::slice::from_raw_parts(
            (&e as *const libc::input_event).cast::<u8>(),
            size_of::<libc::input_event>(),
        )
        .to_vec()
    }
}

/// A virtual device. The kernel removes it when the file is closed.
pub struct Device(File);
impl Device {
    /// Relative mouse with the keys the phone page can press.
    pub fn touchpad() -> Result<Self> {
        Self::open("QUANT Touchpad", false)
    }
    /// Pointer that jumps to a position on the desktop.
    pub fn pointer() -> Result<Self> {
        Self::open("QUANT Pointer", true)
    }
    fn open(name: &str, absolute: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
            .map_err(|e| format!("/dev/uinput: {e}"))?;
        let fd = file.as_raw_fd();
        // SAFETY: every request gets the integer or struct its number encodes.
        let ok = unsafe {
            let bit =
                |request, value: u16| libc::ioctl(fd, request as _, value as libc::c_int) >= 0;
            let mut ok = bit(UI_SET_EVBIT, EV_KEY)
                && [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]
                    .iter()
                    .all(|b| bit(UI_SET_KEYBIT, *b));
            if absolute {
                ok &= bit(UI_SET_EVBIT, EV_ABS);
                for axis in [0u16, 1] {
                    let mut abs: libc::uinput_abs_setup = std::mem::zeroed();
                    abs.code = axis;
                    abs.absinfo.maximum = RANGE;
                    ok &= bit(UI_SET_ABSBIT, axis) && libc::ioctl(fd, UI_ABS_SETUP as _, &abs) >= 0;
                }
            } else {
                ok &= bit(UI_SET_EVBIT, EV_REL)
                    && [0u16, 1, 8].iter().all(|r| bit(UI_SET_RELBIT, *r))
                    && KEYS.iter().all(|k| bit(UI_SET_KEYBIT, k.1));
            }
            let mut setup: libc::uinput_setup = std::mem::zeroed();
            setup.id.bustype = 0x06; // BUS_VIRTUAL
            setup.id.vendor = 0x5155;
            setup.id.product = 1 + absolute as u16;
            for (to, from) in setup.name.iter_mut().zip(name.bytes()) {
                *to = from as _;
            }
            ok && libc::ioctl(fd, UI_DEV_SETUP as _, &setup) >= 0
                && libc::ioctl(fd, UI_DEV_CREATE as _) >= 0
        };
        if !ok {
            return Err(format!("uinput: {}", std::io::Error::last_os_error()));
        }
        Ok(Self(file))
    }
    pub fn emit(&mut self, events: &[(u16, u16, i32)]) -> Result<()> {
        let mut bytes: Vec<u8> = events
            .iter()
            .flat_map(|&(t, c, v)| event(t, c, v))
            .collect();
        bytes.extend(event(0, 0, 0));
        self.0.write_all(&bytes).map_err(|e| format!("uinput: {e}"))
    }
    pub fn tap(&mut self, code: u16) -> Result<()> {
        self.emit(&[(EV_KEY, code, 1)])?;
        // Compositors and games drop presses that begin and end in one frame.
        thread::sleep(Duration::from_millis(12));
        self.emit(&[(EV_KEY, code, 0)])
    }
    /// Position as a fraction of the whole desktop.
    pub fn jump(&mut self, x: f32, y: f32) -> Result<()> {
        let at = |v: f32| (v.clamp(0., 1.) * RANGE as f32).round() as i32;
        // The kernel drops an axis whose value did not change.
        self.emit(&[(EV_ABS, 0, at(x)), (EV_ABS, 1, at(y))])
    }
}

/// Type text that may not exist on the current keyboard layout.
fn type_text(device: &mut Device, text: &str) -> Result<()> {
    let text: String = text.chars().filter(|c| !c.is_control()).take(400).collect();
    if text.is_empty() {
        return Ok(());
    }
    let run = |name: &str, args: &[&str]| {
        quant::engine::hidden(Command::new(name))
            .args(args)
            .arg(&text)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let typed = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        run("wtype", &["--"])
    } else {
        run("xdotool", &["type", "--clearmodifiers", "--"])
    };
    if typed {
        return Ok(());
    }
    super::copy_text(&text)?;
    thread::sleep(Duration::from_millis(60));
    let (ctrl, v) = (key("leftctrl"), key("v"));
    device.emit(&[(EV_KEY, ctrl, 1)])?;
    device.tap(v)?;
    device.emit(&[(EV_KEY, ctrl, 0)])
}

/// One message from the phone's touchpad page.
pub fn remote(device: &mut Device, msg: &V) -> Result<()> {
    let delta = |k: &str| msg[k].as_i64().unwrap_or_default().clamp(-300, 300) as i32;
    let name = match msg["k"].as_str().unwrap_or_default() {
        "move" => return device.emit(&[(EV_REL, 0, delta("x")), (EV_REL, 1, delta("y"))]),
        "left" => return device.tap(BTN_LEFT),
        "right" => return device.tap(BTN_RIGHT),
        "up" => return device.emit(&[(EV_REL, 8, 1)]),
        "down" => return device.emit(&[(EV_REL, 8, -1)]),
        "text" => return type_text(device, msg["text"].as_str().unwrap_or_default()),
        "erase" => "backspace",
        "delete" => "delete",
        "cursorLeft" => "left",
        "cursorRight" => "right",
        "space" => "space",
        "back" => "pageup",
        "forward" => "pagedown",
        "play" => "playpause",
        "prev" => "previoussong",
        "next" => "nextsong",
        "less" => "volumedown",
        "more" => "volumeup",
        _ => return Ok(()),
    };
    device.tap(key(name))
}

// ---------------------------------------------------------------------------
// Global shortcuts

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combo {
    mods: u8,
    key: u16,
}
const CTRL: u8 = 1;
const ALT: u8 = 2;
const SHIFT: u8 = 4;
const SUPER: u8 = 8;
fn modifier(code: u16) -> u8 {
    match code {
        29 | 97 => CTRL,
        56 | 100 => ALT,
        42 | 54 => SHIFT,
        125 | 126 => SUPER,
        _ => 0,
    }
}
impl Combo {
    pub fn parse(text: &str) -> Option<Self> {
        let mut mods = 0;
        let mut found = None;
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods |= CTRL,
                "alt" => mods |= ALT,
                "shift" => mods |= SHIFT,
                "super" | "win" | "meta" => mods |= SUPER,
                name if found.is_none() => found = Some(Self::code(name)?),
                _ => return None,
            }
        }
        Some(Self { mods, key: found? })
    }
    fn code(name: &str) -> Option<u16> {
        const ROWS: [(&str, u16); 4] = [
            ("1234567890", 2),
            ("qwertyuiop", 16),
            ("asdfghjkl", 30),
            ("zxcvbnm", 44),
        ];
        if name.len() == 1 {
            return ROWS
                .iter()
                .find_map(|(row, first)| row.find(name).map(|i| first + i as u16));
        }
        if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
            return match n {
                1..=10 => Some(58 + n),
                11..=12 => Some(76 + n),
                13..=24 => Some(170 + n),
                _ => None,
            };
        }
        Some(match name {
            "esc" | "escape" => 1,
            "print" | "printscreen" => 99,
            "home" => 102,
            "end" => 107,
            "insert" => 110,
            "delete" => 111,
            "pageup" => 104,
            "pagedown" => 109,
            "pause" => 119,
            _ => return None,
        })
    }
}

struct Keyboard(File, PathBuf);
fn keyboards() -> Vec<Keyboard> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/dev/input")
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let mut bits = [0u8; 96];
        // SAFETY: EVIOCGBIT(EV_KEY, 96) writes at most 96 bytes.
        let n = unsafe { libc::ioctl(file.as_raw_fd(), (0x8060_4521u32) as _, bits.as_mut_ptr()) };
        let has = |code: usize| bits[code / 8] & (1 << (code % 8)) != 0;
        // Real keyboards have letters and function keys.
        if n >= 0 && has(30) && has(59) {
            found.push(Keyboard(file, path));
        }
    }
    found
}

/// Reports configured shortcuts only; other keys are neither kept nor passed on.
pub struct Watcher(Arc<AtomicBool>);
impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.store(false, SeqCst);
    }
}
#[derive(Default)]
struct Matcher {
    held: std::collections::HashSet<u16>,
}
impl Matcher {
    fn feed(&mut self, code: u16, value: i32, combos: &[(Combo, usize)]) -> Vec<usize> {
        if modifier(code) != 0 {
            if value == 0 {
                self.held.remove(&code);
            } else {
                self.held.insert(code);
            }
            return Vec::new();
        }
        if value != 1 {
            return Vec::new();
        }
        let mods = self.held.iter().fold(0, |m, c| m | modifier(*c));
        combos
            .iter()
            .filter(|(c, _)| c.key == code && c.mods == mods)
            .map(|c| c.1)
            .collect()
    }
}
pub fn watch(combos: Vec<(Combo, usize)>, hit: impl Fn(usize) + Send + 'static) -> Result<Watcher> {
    let mut boards = keyboards();
    if boards.is_empty() {
        return Err("/dev/input: no readable keyboard".into());
    }
    let live = Arc::new(AtomicBool::new(true));
    let active = live.clone();
    thread::spawn(move || {
        let mut state = Matcher::default();
        let mut scanned = Instant::now();
        const SIZE: usize = size_of::<libc::input_event>();
        while active.load(SeqCst) {
            let mut fds: Vec<libc::pollfd> = boards
                .iter()
                .map(|b| libc::pollfd {
                    fd: b.0.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            // SAFETY: fds is a valid array of its own length.
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 150) };
            let mut gone = Vec::new();
            for (i, board) in boards.iter_mut().enumerate() {
                if fds[i].revents == 0 {
                    continue;
                }
                let mut buf = [0u8; SIZE * 32];
                match board.0.read(&mut buf) {
                    Ok(n) => {
                        for raw in buf[..n].chunks_exact(SIZE) {
                            // SAFETY: the kernel writes whole input_event records.
                            let e: libc::input_event =
                                unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
                            if e.type_ == EV_KEY {
                                for id in state.feed(e.code, e.value, &combos) {
                                    hit(id);
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => gone.push(i),
                }
            }
            for i in gone.into_iter().rev() {
                boards.remove(i);
                state.held.clear();
            }
            // Pick up keyboards plugged in later.
            if scanned.elapsed() > Duration::from_secs(5) {
                scanned = Instant::now();
                for b in keyboards() {
                    if !boards.iter().any(|k| k.1 == b.1) {
                        boards.push(b);
                    }
                }
            }
        }
    });
    Ok(Watcher(live))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcuts() {
        assert_eq!(
            Combo::parse("Ctrl+Alt+F9"),
            Some(Combo {
                mods: CTRL | ALT,
                key: 67
            })
        );
        assert_eq!(Combo::parse("F12").unwrap().key, 88);
        assert_eq!(Combo::parse("super + s").unwrap().key, 31);
        for bad in ["", "Ctrl", "Ctrl+", "F99", "a+b"] {
            assert_eq!(Combo::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn shortcuts_need_exact_modifiers() {
        let combos = [(Combo::parse("Ctrl+F9").unwrap(), 3)];
        let mut m = Matcher::default();
        assert!(m.feed(67, 1, &combos).is_empty());
        m.feed(97, 1, &combos); // right Ctrl
        assert_eq!(m.feed(67, 1, &combos), [3]);
        assert!(m.feed(67, 2, &combos).is_empty(), "auto-repeat");
        m.feed(42, 1, &combos);
        assert!(m.feed(67, 1, &combos).is_empty(), "extra Shift");
    }

    /// The test grabs its own virtual device first, so nothing reaches the desktop.
    #[test]
    #[ignore = "Creates temporary uinput devices"]
    fn virtual_devices_emit_events() {
        fn grab(name: &str) -> File {
            for _ in 0..100 {
                for e in std::fs::read_dir("/sys/class/input").unwrap().flatten() {
                    let node = e.file_name().into_string().unwrap();
                    if node.starts_with("event")
                        && std::fs::read_to_string(e.path().join("device/name"))
                            .is_ok_and(|n| n.trim() == name)
                        && let Ok(f) = OpenOptions::new()
                            .read(true)
                            .open(format!("/dev/input/{node}"))
                        && unsafe { libc::ioctl(f.as_raw_fd(), 0x40044590u32 as _, 1) } == 0
                    {
                        return f;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("{name} did not appear")
        }
        fn next(f: &mut File) -> (u16, u16, i32) {
            loop {
                let mut raw = [0u8; size_of::<libc::input_event>()];
                f.read_exact(&mut raw).unwrap();
                let e: libc::input_event = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
                if e.type_ != 0 {
                    return (e.type_, e.code, e.value);
                }
            }
        }
        let mut pad = Device::touchpad().unwrap();
        let mut seen = grab("QUANT Touchpad");
        remote(&mut pad, &serde_json::json!({"k":"move","x":9999,"y":-4})).unwrap();
        assert_eq!(next(&mut seen), (EV_REL, 0, 300));
        assert_eq!(next(&mut seen), (EV_REL, 1, -4));
        remote(&mut pad, &serde_json::json!({"k":"play"})).unwrap();
        assert_eq!(next(&mut seen), (EV_KEY, 164, 1));
        assert_eq!(next(&mut seen), (EV_KEY, 164, 0));
        let mut pointer = Device::pointer().unwrap();
        let mut seen = grab("QUANT Pointer");
        pointer.jump(0.5, 1.).unwrap();
        assert_eq!(next(&mut seen), (EV_ABS, 0, 32768));
        assert_eq!(next(&mut seen), (EV_ABS, 1, RANGE));
        pointer.tap(BTN_MIDDLE).unwrap();
        assert_eq!(next(&mut seen), (EV_KEY, BTN_MIDDLE, 1));
    }
}
