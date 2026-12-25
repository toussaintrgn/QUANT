//! Display colour through Core Graphics gamma tables. macOS puts the original
//! colours back by itself when the app exits.
use super::{Color, Output, ramp};
use quant::engine::Result;
use std::collections::BTreeMap;

#[repr(C)]
#[derive(Clone, Copy)]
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

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, list: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> Rect;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGDisplayVendorNumber(display: u32) -> u32;
    fn CGDisplayModelNumber(display: u32) -> u32;
    fn CGDisplaySerialNumber(display: u32) -> u32;
    fn CGDisplayGammaTableCapacity(display: u32) -> u32;
    fn CGGetDisplayTransferByTable(
        display: u32,
        capacity: u32,
        red: *mut f32,
        green: *mut f32,
        blue: *mut f32,
        count: *mut u32,
    ) -> i32;
    fn CGSetDisplayTransferByTable(
        display: u32,
        size: u32,
        red: *const f32,
        green: *const f32,
        blue: *const f32,
    ) -> i32;
}

type Table = [Vec<f32>; 3];

fn read(display: u32) -> Result<Table> {
    // SAFETY: every buffer holds as many values as the capacity says.
    unsafe {
        let size = CGDisplayGammaTableCapacity(display);
        let mut table: Table = std::array::from_fn(|_| vec![0.; size as usize]);
        let mut count = 0;
        let [r, g, b] = &mut table;
        let code = CGGetDisplayTransferByTable(
            display,
            size,
            r.as_mut_ptr(),
            g.as_mut_ptr(),
            b.as_mut_ptr(),
            &mut count,
        );
        if code != 0 || count < 2 {
            return Err(format!("macOS did not return the display colours ({code})"));
        }
        for channel in &mut table {
            channel.truncate(count as usize);
        }
        Ok(table)
    }
}

fn write(display: u32, table: &Table) -> Result<()> {
    let [r, g, b] = table;
    // SAFETY: the three channels have the same length.
    let code = unsafe {
        CGSetDisplayTransferByTable(display, r.len() as u32, r.as_ptr(), g.as_ptr(), b.as_ptr())
    };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("macOS refused the display colours ({code})"))
    }
}

/// Runs the curve through the original table, which keeps the calibration.
fn apply(original: &[f32], curve: &[u16]) -> Vec<f32> {
    let last = original.len() - 1;
    curve
        .iter()
        .map(|v| {
            let at = *v as f32 / 65535. * last as f32;
            let low = (at as usize).min(last);
            let high = (low + 1).min(last);
            original[low] + (original[high] - original[low]) * (at - low as f32)
        })
        .collect()
}

fn list() -> Vec<(u32, Output)> {
    let mut ids = [0; 16];
    let mut count = 0;
    // SAFETY: the list has room for the given number of displays.
    if unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    let mut found: Vec<(u32, Output)> = Vec::new();
    for &id in &ids[..count as usize] {
        // SAFETY: the display was just listed; these calls only read values.
        let (area, builtin, vendor, model, serial) = unsafe {
            (
                CGDisplayBounds(id),
                CGDisplayIsBuiltin(id) != 0,
                CGDisplayVendorNumber(id),
                CGDisplayModelNumber(id),
                CGDisplaySerialNumber(id),
            )
        };
        // Display ids can change, and saved colours need a lasting name.
        let base = if builtin {
            "Built-in display".to_owned()
        } else {
            format!("Display {vendor:x}-{model:x}-{serial:x}")
        };
        let same = found.iter().filter(|o| o.1.name.starts_with(&base)).count();
        let name = if same == 0 {
            base
        } else {
            format!("{base} ({})", same + 1)
        };
        found.push((
            id,
            Output {
                name,
                x: area.origin.x as i32,
                y: area.origin.y as i32,
                width: area.width as i32,
                height: area.height as i32,
            },
        ));
    }
    found
}

pub fn outputs() -> Vec<Output> {
    list().into_iter().map(|o| o.1).collect()
}

pub struct Display {
    outputs: Vec<(u32, Output)>,
    original: BTreeMap<u32, Table>,
}
impl Display {
    pub fn connect() -> Result<Self> {
        Ok(Self {
            outputs: list(),
            original: BTreeMap::new(),
        })
    }
    pub fn set(&mut self, name: &str, color: Option<&Color>) -> Result<()> {
        let id = self
            .outputs
            .iter()
            .find(|o| o.1.name == name)
            .ok_or("monitor")?
            .0;
        let Some(color) = color else {
            return match self.original.remove(&id) {
                Some(table) => write(id, &table),
                None => Ok(()),
            };
        };
        if !self.original.contains_key(&id) {
            self.original.insert(id, read(id)?);
        }
        let original = &self.original[&id];
        let table =
            std::array::from_fn(|ch| apply(&original[ch], &ramp(color, ch, original[ch].len())));
        write(id, &table)
    }
}
impl Drop for Display {
    /// A new connection must not take changed colours for the original ones.
    fn drop(&mut self) {
        for (id, table) in &self.original {
            let _ = write(*id, table);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_colours_keep_the_calibration() {
        let original: Vec<f32> = (0..256)
            .map(|i| (i as f32 / 255.).powf(1.2) * 0.9)
            .collect();
        let same = apply(&original, &ramp(&Color::default(), 0, 256));
        for (a, b) in original.iter().zip(same) {
            assert!((a - b).abs() < 0.001, "{a} vs {b}");
        }
    }

    #[test]
    #[ignore = "Makes the first monitor slightly warmer for a moment"]
    fn colours_change_and_come_back() {
        let mut d = Display::connect().unwrap();
        let (id, name) = (d.outputs[0].0, d.outputs[0].1.name.clone());
        let before = read(id).unwrap();
        let warm = Color {
            warmth: 40,
            ..Default::default()
        };
        d.set(&name, Some(&warm)).unwrap();
        let during = read(id).unwrap();
        d.set(&name, None).unwrap();
        let after = read(id).unwrap();
        let top = |t: &Table| *t[2].last().unwrap();
        assert!(top(&during) < top(&before) - 0.02);
        assert!((top(&after) - top(&before)).abs() < 0.01);
    }
}
