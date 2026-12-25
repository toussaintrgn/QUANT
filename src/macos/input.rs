//! Input on macOS for Auto clicker, Remote Touchpad and global shortcuts.
//!
//! Events are posted and observed through Core Graphics, which needs the
//! Accessibility permission. The interface matches `linux/input.rs`.
#![allow(dead_code)]
use quant::engine::Result;
use serde_json::Value as V;
use std::{
    ffi::{CStr, c_char, c_void},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const SETUP: &str = "";
pub const SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

const DENIED: &str =
    "Allow QUANT in System Settings > Privacy & Security > Accessibility, then try again";

type Ref = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Point {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    origin: Point,
    width: f64,
    height: f64,
}
type TapCallback = extern "C" fn(Ref, u32, Ref, *mut c_void) -> Ref;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> Rect;
    fn CGEventCreate(source: Ref) -> Ref;
    fn CGEventGetLocation(event: Ref) -> Point;
    fn CGEventCreateMouseEvent(source: Ref, kind: u32, at: Point, button: u32) -> Ref;
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventCreateScrollWheelEvent2(
        source: Ref,
        units: u32,
        count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> Ref;
    fn CGEventKeyboardSetUnicodeString(event: Ref, len: usize, text: *const u16);
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventGetFlags(event: Ref) -> u64;
    fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: Ref, field: u32) -> i64;
    fn CGEventPost(tap: u32, event: Ref);
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: TapCallback,
        info: *mut c_void,
    ) -> Ref;
    fn CGEventTapEnable(tap: Ref, enable: bool);
    fn CGEventTapIsEnabled(tap: Ref) -> bool;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: Ref;
    fn CFRelease(object: Ref);
    fn CFMachPortCreateRunLoopSource(allocator: Ref, port: Ref, order: isize) -> Ref;
    fn CFMachPortInvalidate(port: Ref);
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopAddSource(run_loop: Ref, source: Ref, mode: Ref);
    fn CFRunLoopRunInMode(mode: Ref, seconds: f64, once: u8) -> i32;
}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Ref;
    fn sel_registerName(name: *const c_char) -> Ref;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Ref;
    fn objc_autoreleasePoolPop(pool: Ref);
}

const NONE: Ref = std::ptr::null_mut();
const HID_TAP: u32 = 0;
const SESSION_TAP: u32 = 1;
const KEY_DOWN: u32 = 10;
const MOUSE_MOVED: u32 = 5;
const FIELD_CLICKS: u32 = 1;
const FIELD_REPEAT: u32 = 8;
const FIELD_KEY: u32 = 9;

/// Asks for the permission the first time. macOS drops events without it.
fn allowed() -> Result<()> {
    // SAFETY: both functions take no arguments.
    if unsafe { CGPreflightPostEventAccess() || CGRequestPostEventAccess() } {
        Ok(())
    } else {
        Err(DENIED.into())
    }
}

/// Posts an event made by one of the CGEventCreate functions and releases it.
fn post(event: Ref) -> Result<()> {
    if event.is_null() {
        return Err("macOS did not create the input event".into());
    }
    // SAFETY: the event is valid and owned by this function.
    unsafe {
        CGEventPost(HID_TAP, event);
        CFRelease(event);
    }
    Ok(())
}

fn cursor() -> Point {
    // SAFETY: the event is checked, read once and released.
    unsafe {
        let event = CGEventCreate(NONE);
        if event.is_null() {
            return Point::default();
        }
        let at = CGEventGetLocation(event);
        CFRelease(event);
        at
    }
}

struct Click {
    code: u16,
    at: Point,
    when: Instant,
    count: i64,
}

pub struct Device {
    /// Where the next click goes after a jump.
    target: Option<Point>,
    last: Option<Click>,
}
impl Device {
    pub fn touchpad() -> Result<Self> {
        Self::pointer()
    }
    pub fn pointer() -> Result<Self> {
        allowed()?;
        Ok(Self {
            target: None,
            last: None,
        })
    }
    /// Apps read double clicks from a counter in the event.
    fn count(&mut self, code: u16, at: Point) -> i64 {
        let count = match &self.last {
            Some(c)
                if c.code == code
                    && c.when.elapsed() < Duration::from_millis(400)
                    && (c.at.x - at.x).abs() < 4.
                    && (c.at.y - at.y).abs() < 4. =>
            {
                c.count + 1
            }
            _ => 1,
        };
        self.last = Some(Click {
            code,
            at,
            when: Instant::now(),
            count,
        });
        count
    }
    pub fn tap(&mut self, code: u16) -> Result<()> {
        let (down, up, button) = match code {
            BTN_LEFT => (1, 2, 0),
            BTN_RIGHT => (3, 4, 1),
            BTN_MIDDLE => (25, 26, 2),
            _ => return Err("unknown button".into()),
        };
        let at = self.target.take().unwrap_or_else(cursor);
        let count = self.count(code, at);
        let send = |kind| {
            // SAFETY: a null event is not touched and post reports it.
            let event = unsafe { CGEventCreateMouseEvent(NONE, kind, at, button) };
            if !event.is_null() {
                unsafe { CGEventSetIntegerValueField(event, FIELD_CLICKS, count) };
            }
            post(event)
        };
        send(down)?;
        // Games drop presses that begin and end in one frame.
        thread::sleep(Duration::from_millis(12));
        send(up)
    }
    fn move_to(&mut self, at: Point) -> Result<()> {
        // SAFETY: plain values, the result is checked by post.
        post(unsafe { CGEventCreateMouseEvent(NONE, MOUSE_MOVED, at, 0) })
    }
    /// Position as a fraction of the main display, which is what screenshots show.
    pub fn jump(&mut self, x: f32, y: f32) -> Result<()> {
        // SAFETY: the main display always exists.
        let screen = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        let at = place(screen, x, y);
        self.move_to(at)?;
        self.target = Some(at);
        Ok(())
    }
}

fn place(screen: Rect, x: f32, y: f32) -> Point {
    let along = |start: f64, size: f64, v: f32| {
        start + (v.clamp(0., 1.) as f64 * size).min((size - 1.).max(0.))
    };
    Point {
        x: along(screen.origin.x, screen.width, x),
        y: along(screen.origin.y, screen.height, y),
    }
}

fn press(key: u16) -> Result<()> {
    for down in [true, false] {
        // SAFETY: a null event is not touched and post reports it.
        let event = unsafe { CGEventCreateKeyboardEvent(NONE, key, down) };
        post(event)?;
        thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

/// Sends the characters themselves, so the keyboard layout does not matter.
fn type_text(text: &str) -> Result<()> {
    for c in text.chars().filter(|c| !c.is_control()).take(400) {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        for down in [true, false] {
            // SAFETY: the text outlives the call, which copies it.
            let event = unsafe { CGEventCreateKeyboardEvent(NONE, 0, down) };
            if !event.is_null() {
                unsafe {
                    CGEventSetFlags(event, 0);
                    CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
                }
            }
            post(event)?;
        }
        thread::sleep(Duration::from_millis(4));
    }
    Ok(())
}

fn scroll(lines: i32) -> Result<()> {
    // SAFETY: plain values, the result is checked by post. Unit 1 means lines.
    post(unsafe { CGEventCreateScrollWheelEvent2(NONE, 1, 1, lines, 0, 0) })
}

/// Volume and playback keys only exist as AppKit system events.
fn media(key: isize) -> Result<()> {
    type Make = unsafe extern "C" fn(
        Ref,
        Ref,
        usize,
        Point,
        usize,
        f64,
        isize,
        Ref,
        i16,
        isize,
        isize,
    ) -> Ref;
    type Get = unsafe extern "C" fn(Ref, Ref) -> Ref;
    const CLASS: &CStr = c"NSEvent";
    const MAKE: &CStr = c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:";
    // SAFETY: the signatures match the two AppKit methods. The NSEvent and its
    // CGEvent live until the pool is popped.
    unsafe {
        let make: Make = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let get: Get = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let pool = objc_autoreleasePoolPush();
        let mut sent = true;
        for state in [0xa_isize, 0xb] {
            let event = make(
                objc_getClass(CLASS.as_ptr()),
                sel_registerName(MAKE.as_ptr()),
                14,
                Point::default(),
                (state << 8) as usize,
                0.,
                0,
                NONE,
                8,
                (key << 16) | (state << 8),
                -1,
            );
            let raw = if event.is_null() {
                NONE
            } else {
                get(event, sel_registerName(c"CGEvent".as_ptr()))
            };
            if raw.is_null() {
                sent = false;
            } else {
                CGEventPost(HID_TAP, raw);
            }
        }
        objc_autoreleasePoolPop(pool);
        if sent {
            Ok(())
        } else {
            Err("macOS did not create the media key".into())
        }
    }
}

/// One message from the phone's touchpad page.
pub fn remote(device: &mut Device, msg: &V) -> Result<()> {
    let delta = |k: &str| msg[k].as_i64().unwrap_or_default().clamp(-300, 300) as f64;
    match msg["k"].as_str().unwrap_or_default() {
        "move" => {
            let at = cursor();
            device.move_to(Point {
                x: at.x + delta("x"),
                y: at.y + delta("y"),
            })
        }
        "left" => device.tap(BTN_LEFT),
        "right" => device.tap(BTN_RIGHT),
        "up" => scroll(3),
        "down" => scroll(-3),
        "text" => type_text(msg["text"].as_str().unwrap_or_default()),
        "erase" => press(51),
        "delete" => press(117),
        "cursorLeft" => press(123),
        "cursorRight" => press(124),
        "space" => press(49),
        "back" => press(116),
        "forward" => press(121),
        "more" => media(0),
        "less" => media(1),
        "play" => media(16),
        "next" => media(17),
        "prev" => media(18),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Global shortcuts

const SHIFT: u64 = 1 << 17;
const CTRL: u64 = 1 << 18;
const ALT: u64 = 1 << 19;
const COMMAND: u64 = 1 << 20;

/// Letters mean positions on a US keyboard, the same as on Linux.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combo {
    mods: u64,
    key: u16,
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
                "super" | "win" | "meta" => mods |= COMMAND,
                name if found.is_none() => found = Some(Self::code(name)?),
                _ => return None,
            }
        }
        Some(Self { mods, key: found? })
    }
    fn code(name: &str) -> Option<u16> {
        const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz0123456789";
        const CODES: [u16; 36] = [
            0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7,
            16, 6, 29, 18, 19, 20, 21, 23, 22, 26, 28, 25,
        ];
        const FUNCTION: [u16; 20] = [
            122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111, 105, 107, 113, 106, 64, 79, 80,
            90,
        ];
        if name.len() == 1 {
            return LETTERS.find(name).map(|i| CODES[i]);
        }
        if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()) {
            return FUNCTION.get(n.checked_sub(1)?).copied();
        }
        Some(match name {
            "esc" | "escape" => 53,
            // Apple keyboards have F13, Help and F15 in these places.
            "print" | "printscreen" => 105,
            "insert" => 114,
            "pause" => 113,
            "home" => 115,
            "end" => 119,
            "delete" => 117,
            "pageup" => 116,
            "pagedown" => 121,
            _ => return None,
        })
    }
}

fn matching(combos: &[(Combo, usize)], key: u16, flags: u64) -> Vec<usize> {
    let mods = flags & (SHIFT | CTRL | ALT | COMMAND);
    combos
        .iter()
        .filter(|(c, _)| c.key == key && c.mods == mods)
        .map(|c| c.1)
        .collect()
}

struct Listener {
    combos: Vec<(Combo, usize)>,
    hit: Box<dyn Fn(usize) + Send>,
}

extern "C" fn on_key(_proxy: Ref, kind: u32, event: Ref, info: *mut c_void) -> Ref {
    if kind == KEY_DOWN && !event.is_null() {
        // SAFETY: info is the Listener that outlives the tap, event is valid here.
        let (listener, key, flags, repeat) = unsafe {
            (
                &*info.cast::<Listener>(),
                CGEventGetIntegerValueField(event, FIELD_KEY) as u16,
                CGEventGetFlags(event),
                CGEventGetIntegerValueField(event, FIELD_REPEAT) != 0,
            )
        };
        if !repeat {
            for id in matching(&listener.combos, key, flags) {
                (listener.hit)(id);
            }
        }
    }
    event
}

/// Reports configured shortcuts only; other keys are neither kept nor passed on.
pub struct Watcher(Arc<AtomicBool>);
impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.store(false, SeqCst);
    }
}
pub fn watch(combos: Vec<(Combo, usize)>, hit: impl Fn(usize) + Send + 'static) -> Result<Watcher> {
    // Runs when the app starts, so it must not open the permission dialog.
    // SAFETY: the function takes no arguments.
    if unsafe { !CGPreflightPostEventAccess() } {
        return Err(DENIED.into());
    }
    let live = Arc::new(AtomicBool::new(true));
    let active = live.clone();
    let listener = Listener {
        combos,
        hit: Box::new(hit),
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let info = Box::into_raw(Box::new(listener));
        // SAFETY: the tap only runs inside this thread's run loop, and it is
        // invalidated before the listener is freed.
        unsafe {
            // Option 1 only listens, so keys still reach the active app.
            let tap = CGEventTapCreate(SESSION_TAP, 0, 1, 1 << KEY_DOWN, on_key, info.cast());
            let source = if tap.is_null() {
                NONE
            } else {
                CFMachPortCreateRunLoopSource(NONE, tap, 0)
            };
            let ready = !source.is_null();
            if ready {
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
                CGEventTapEnable(tap, true);
            }
            let _ = tx.send(ready);
            while ready && active.load(SeqCst) {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.15, 0);
                // macOS turns off taps that answered too slowly.
                if !CGEventTapIsEnabled(tap) {
                    CGEventTapEnable(tap, true);
                }
            }
            if !tap.is_null() {
                CFMachPortInvalidate(tap);
                CFRelease(tap);
            }
            if ready {
                CFRelease(source);
            }
            drop(Box::from_raw(info));
        }
    });
    if rx.recv().unwrap_or(false) {
        Ok(Watcher(live))
    } else {
        Err(DENIED.into())
    }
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
                key: 101
            })
        );
        for (name, key) in [
            ("Esc", 53),
            ("F6", 97),
            ("super + s", 1),
            ("9", 25),
            ("z", 6),
        ] {
            assert_eq!(Combo::parse(name).unwrap().key, key, "{name}");
        }
        for bad in ["", "Ctrl", "Ctrl+", "F0", "F99", "a+b"] {
            assert_eq!(Combo::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn shortcuts_need_exact_modifiers() {
        let combos = [(Combo::parse("Ctrl+F9").unwrap(), 3)];
        // Function keys also set the Fn flag.
        assert_eq!(matching(&combos, 101, CTRL | 1 << 23), [3]);
        assert!(matching(&combos, 101, 0).is_empty());
        assert!(matching(&combos, 101, CTRL | SHIFT).is_empty());
        assert!(matching(&combos, 100, CTRL).is_empty());
    }

    #[test]
    fn positions_stay_on_the_display() {
        let screen = Rect {
            origin: Point { x: 100., y: 0. },
            width: 1000.,
            height: 500.,
        };
        assert_eq!(place(screen, 0.5, 0.5), Point { x: 600., y: 250. });
        assert_eq!(place(screen, 2., 1.), Point { x: 1099., y: 499. });
        assert_eq!(place(screen, -1., 0.), Point { x: 100., y: 0. });
    }

    #[test]
    fn quick_clicks_count_as_double_clicks() {
        let mut device = Device {
            target: None,
            last: None,
        };
        let at = Point { x: 5., y: 5. };
        assert_eq!(device.count(BTN_LEFT, at), 1);
        assert_eq!(device.count(BTN_LEFT, at), 2);
        assert_eq!(device.count(BTN_RIGHT, at), 1);
        assert_eq!(device.count(BTN_RIGHT, Point { x: 50., y: 5. }), 1);
    }
}
