//! Input on macOS. Virtual devices and global shortcuts are not ported yet, so
//! every entry point reports that instead of pretending to work. The interface
//! matches `linux/input.rs`.
#![allow(dead_code)]
use quant::engine::Result;
use serde_json::Value as V;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const SETUP: &str = "";

const MISSING: &str = "Input control is not available on macOS yet.";

pub struct Device(());
impl Device {
    pub fn touchpad() -> Result<Self> {
        Err(MISSING.into())
    }
    pub fn pointer() -> Result<Self> {
        Err(MISSING.into())
    }
    pub fn tap(&mut self, _code: u16) -> Result<()> {
        Err(MISSING.into())
    }
    pub fn jump(&mut self, _x: f32, _y: f32) -> Result<()> {
        Err(MISSING.into())
    }
}

pub fn remote(_device: &mut Device, _msg: &V) -> Result<()> {
    Err(MISSING.into())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combo(());
impl Combo {
    /// Accepts the same spelling as on Linux, so saved shortcuts stay valid.
    pub fn parse(text: &str) -> Option<Self> {
        let mut found = false;
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "alt" | "shift" | "super" | "win" | "meta" => {}
                name if !found && Self::known(name) => found = true,
                _ => return None,
            }
        }
        found.then_some(Self(()))
    }
    fn known(name: &str) -> bool {
        if name.len() == 1 {
            return name.bytes().all(|b| b.is_ascii_alphanumeric());
        }
        if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
            return (1..=24).contains(&n);
        }
        matches!(
            name,
            "esc"
                | "escape"
                | "print"
                | "printscreen"
                | "home"
                | "end"
                | "insert"
                | "delete"
                | "pageup"
                | "pagedown"
                | "pause"
        )
    }
}

pub struct Watcher(());
pub fn watch(
    _combos: Vec<(Combo, usize)>,
    _hit: impl Fn(usize) + Send + 'static,
) -> Result<Watcher> {
    Err(MISSING.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shortcuts() {
        for good in ["Ctrl+Alt+F9", "F12", "super + s", "Esc"] {
            assert!(Combo::parse(good).is_some(), "{good}");
        }
        for bad in ["", "Ctrl", "Ctrl+", "F99", "a+b"] {
            assert!(Combo::parse(bad).is_none(), "{bad}");
        }
    }
}
