//! Display colour through gamma ramps: RandR on X11, wlr-gamma-control on
//! Hyprland, Sway and other wlroots-style compositors. GNOME and KDE do not let
//! apps set a ramp on Wayland. Also lists the connected monitors.
use super::{MUTED, RED, tr};
use eframe::egui::{Button, ComboBox, Slider, TextEdit, Ui};
#[cfg(not(target_os = "macos"))]
use quant::engine::{Result, err};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::mpsc, thread, time::Duration};
#[cfg(not(target_os = "macos"))]
use std::{
    io::{Seek, Write},
    os::fd::AsFd,
};
#[cfg(not(target_os = "macos"))]
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_output, wl_registry},
};
#[cfg(not(target_os = "macos"))]
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

#[cfg(target_os = "macos")]
#[path = "../macos/display.rs"]
mod display;
#[cfg(target_os = "macos")]
use display::Display;
#[cfg(target_os = "macos")]
pub use display::outputs;

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Channel {
    pub brightness: i32,
    pub contrast: i32,
    // Hundredths: 100 is a gamma of 1.00.
    pub gamma: i32,
}
impl Default for Channel {
    fn default() -> Self {
        Self {
            brightness: 50,
            contrast: 50,
            gamma: 100,
        }
    }
}
/// Same fields as on Windows, without the two that need a driver API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Color {
    pub rgb: [Channel; 3],
    pub shadows: i32,
    pub midtones: i32,
    pub blacks: i32,
    pub clarity: i32,
    pub highlights: i32,
    pub warmth: i32,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub monitors: BTreeMap<String, Color>,
    pub presets: Vec<(String, Color)>,
}

// The curve of the Windows app: monotone, with fixed black and white points.
fn tone(c: &Color, ch: usize, input: f64) -> f64 {
    let p = c.rgb[ch];
    let gamma = p.gamma.clamp(30, 280) as f64 / 100.;
    let contrast = 1. + (p.contrast.clamp(0, 100) - 50) as f64 / 100.;
    let brightness = (p.brightness.clamp(0, 100) - 50) as f64 / 200.;
    let x = input.powf(1. / gamma);
    let lift = c.shadows.clamp(-100, 100) as f64 * 0.009;
    let light = c.highlights.clamp(-100, 100) as f64 * 0.009;
    let x = x + x * (1. - x) * (lift * (1. - x).powi(2) + light * x * x);
    let x = x + c.blacks.clamp(0, 100) as f64 * 0.023 * x * (1. - x).powi(10);
    let x = x + c.midtones.clamp(-100, 100) as f64 * 0.005 * x * (1. - x);
    let mapped = x + c.clarity.clamp(-100, 100) as f64 * 0.008 * x * (1. - x) * (2. * x - 1.);
    let temp = c.warmth.clamp(-100, 100) as f64 / 500.;
    let gain = 1. - [-temp, 0., temp][ch].max(0.);
    ((mapped - 0.5) * contrast + 0.5 + brightness) * gain
}
fn ramp(c: &Color, ch: usize, size: usize) -> Vec<u16> {
    let last = (size.max(2) - 1) as f64;
    (0..size)
        .map(|i| (tone(c, ch, i as f64 / last).clamp(0., 1.) * 65535.).round() as u16)
        .collect()
}
fn preset(i: usize) -> Color {
    let (shadows, highlights, warmth, gamma) = match i {
        0 => (62, -24, -8, 109),
        1 => (12, -8, 0, 100),
        2 => (35, -20, 0, 103),
        3 => (10, -55, -6, 100),
        _ => (25, -35, 38, 103),
    };
    Color {
        shadows,
        highlights,
        warmth,
        blacks: if i == 2 { 50 } else { 0 },
        midtones: if i == 2 { 18 } else { 0 },
        clarity: if i == 3 { 64 } else { 0 },
        rgb: [Channel {
            gamma,
            ..Default::default()
        }; 3],
    }
}

// ---------------------------------------------------------------------------
// Wayland

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, Output)>,
    // Output index, control, ramp size (0 until known), refused.
    controls: BTreeMap<usize, (ZwlrGammaControlV1, u32, bool)>,
}
#[cfg(not(target_os = "macos"))]
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
#[cfg(not(target_os = "macos"))]
impl Dispatch<ZwlrGammaControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrGammaControlManagerV1,
        _: <ZwlrGammaControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
#[cfg(not(target_os = "macos"))]
impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, o)) = state.outputs.get_mut(*i) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => o.name = name,
            wl_output::Event::Geometry { x, y, .. } => (o.x, o.y) = (x, y),
            wl_output::Event::Mode {
                flags: WEnum::Value(f),
                width,
                height,
                ..
            } if f.contains(wl_output::Mode::Current) => (o.width, o.height) = (width, height),
            _ => {}
        }
    }
}
#[cfg(not(target_os = "macos"))]
impl Dispatch<ZwlrGammaControlV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(c) = state.controls.get_mut(i) {
            match event {
                zwlr_gamma_control_v1::Event::GammaSize { size } => c.1 = size,
                zwlr_gamma_control_v1::Event::Failed => c.2 = true,
                _ => {}
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct Wayland {
    queue: EventQueue<State>,
    state: State,
    manager: Option<ZwlrGammaControlManagerV1>,
}
#[cfg(not(target_os = "macos"))]
impl Wayland {
    fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env().map_err(err)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(err)?;
        let qh = queue.handle();
        let mut state = State::default();
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" {
                let i = state.outputs.len();
                let o = globals.registry().bind::<wl_output::WlOutput, _, _>(
                    g.name,
                    g.version.min(4),
                    &qh,
                    i,
                );
                state.outputs.push((o, Output::default()));
            }
        }
        let manager = globals.bind(&qh, 1..=1, ()).ok();
        queue.roundtrip(&mut state).map_err(err)?;
        Ok(Self {
            queue,
            state,
            manager,
        })
    }
    fn set(&mut self, name: &str, color: Option<&Color>) -> Result<()> {
        let i = self
            .state
            .outputs
            .iter()
            .position(|o| o.1.name == name)
            .ok_or("monitor")?;
        let Some(color) = color else {
            // Destroying the control restores the original colours.
            if let Some((c, ..)) = self.state.controls.remove(&i) {
                c.destroy();
                self.queue.roundtrip(&mut self.state).map_err(err)?;
            }
            return Ok(());
        };
        if !self.state.controls.contains_key(&i) {
            let manager = self.manager.as_ref().ok_or("unsupported")?;
            let c = manager.get_gamma_control(&self.state.outputs[i].0, &self.queue.handle(), i);
            self.state.controls.insert(i, (c, 0, false));
            self.queue.roundtrip(&mut self.state).map_err(err)?;
        }
        let (control, size, failed) = &self.state.controls[&i];
        if *failed || *size == 0 {
            control.destroy();
            self.state.controls.remove(&i);
            return Err("busy".into());
        }
        let mut file = tempfile::tempfile().map_err(err)?;
        let bytes: Vec<u8> = (0..3)
            .flat_map(|ch| ramp(color, ch, *size as usize))
            .flat_map(u16::to_ne_bytes)
            .collect();
        file.write_all(&bytes).map_err(err)?;
        file.rewind().map_err(err)?;
        control.set_gamma(file.as_fd());
        self.queue.roundtrip(&mut self.state).map_err(err)?;
        if self.state.controls[&i].2 {
            self.state.controls.remove(&i);
            return Err("busy".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// X11

#[cfg(not(target_os = "macos"))]
struct X11 {
    conn: x11rb::rust_connection::RustConnection,
    outputs: Vec<(u32, Output)>,
    original: BTreeMap<u32, [Vec<u16>; 3]>,
}
#[cfg(not(target_os = "macos"))]
impl X11 {
    fn connect() -> Result<Self> {
        use x11rb::{connection::Connection as _, protocol::randr::ConnectionExt as _};
        let (conn, screen) = x11rb::connect(None).map_err(err)?;
        let root = conn.setup().roots[screen].root;
        let res = conn
            .randr_get_screen_resources_current(root)
            .map_err(err)?
            .reply()
            .map_err(err)?;
        let mut outputs = Vec::new();
        for id in res.outputs {
            let info = conn
                .randr_get_output_info(id, res.config_timestamp)
                .map_err(err)?
                .reply()
                .map_err(err)?;
            if info.crtc == 0 {
                continue;
            }
            let c = conn
                .randr_get_crtc_info(info.crtc, res.config_timestamp)
                .map_err(err)?
                .reply()
                .map_err(err)?;
            outputs.push((
                info.crtc,
                Output {
                    name: String::from_utf8_lossy(&info.name).into_owned(),
                    x: c.x as i32,
                    y: c.y as i32,
                    width: c.width as i32,
                    height: c.height as i32,
                },
            ));
        }
        Ok(Self {
            conn,
            outputs,
            original: BTreeMap::new(),
        })
    }
    fn set(&mut self, name: &str, color: Option<&Color>) -> Result<()> {
        use x11rb::protocol::randr::ConnectionExt as _;
        let crtc = self
            .outputs
            .iter()
            .find(|o| o.1.name == name)
            .ok_or("monitor")?
            .0;
        let now = self
            .conn
            .randr_get_crtc_gamma(crtc)
            .map_err(err)?
            .reply()
            .map_err(err)?;
        if now.red.is_empty() {
            return Err("unsupported".into());
        }
        let size = now.red.len();
        let [r, g, b] = match color {
            Some(c) => {
                self.original
                    .entry(crtc)
                    .or_insert([now.red, now.green, now.blue]);
                [0, 1, 2].map(|ch| ramp(c, ch, size))
            }
            None => match self.original.remove(&crtc) {
                Some(o) => o,
                None => return Ok(()),
            },
        };
        self.conn
            .randr_set_crtc_gamma(crtc, &r, &g, &b)
            .map_err(err)?
            .check()
            .map_err(err)
    }
}

#[cfg(not(target_os = "macos"))]
enum Display {
    Wayland(Wayland),
    X11(X11),
}
#[cfg(not(target_os = "macos"))]
impl Display {
    fn connect() -> Result<Self> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            Wayland::connect().map(Self::Wayland)
        } else {
            X11::connect().map(Self::X11)
        }
    }
    fn set(&mut self, name: &str, color: Option<&Color>) -> Result<()> {
        match self {
            Self::Wayland(w) => w.set(name, color),
            Self::X11(x) => x.set(name, color),
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn outputs() -> Vec<Output> {
    match Display::connect() {
        Ok(Display::Wayland(w)) => w.state.outputs.into_iter().map(|o| o.1).collect(),
        Ok(Display::X11(x)) => x.outputs.into_iter().map(|o| o.1).collect(),
        Err(_) => Vec::new(),
    }
}

type Order = (String, Option<Color>);
/// Wayland drops the ramp with its connection, so one thread keeps it open.
struct Keeper {
    tx: mpsc::Sender<Order>,
    errors: mpsc::Receiver<String>,
}
impl Keeper {
    fn start() -> Self {
        let (tx, rx) = mpsc::channel::<Order>();
        let (fail, errors) = mpsc::channel();
        thread::spawn(move || {
            let mut display = Display::connect();
            while let Ok(first) = rx.recv() {
                let mut latest = BTreeMap::from([first]);
                // A dragged slider only needs its last position.
                thread::sleep(Duration::from_millis(15));
                latest.extend(rx.try_iter());
                for (name, color) in latest {
                    let mut result = match &mut display {
                        Ok(d) => d.set(&name, color.as_ref()),
                        Err(e) => Err(e.clone()),
                    };
                    // A monitor plugged in later needs a new connection.
                    if result
                        .as_ref()
                        .is_err_and(|e| e != "busy" && e != "unsupported")
                    {
                        display = Display::connect();
                        if let Ok(d) = &mut display {
                            result = d.set(&name, color.as_ref());
                        }
                    }
                    let _ = fail.send(result.err().unwrap_or_default());
                }
            }
        });
        Self { tx, errors }
    }
}

#[derive(Default)]
pub struct Panel {
    outputs: Option<Vec<Output>>,
    keeper: Option<Keeper>,
    monitor: usize,
    channel: usize,
    name: String,
    message: String,
}
impl Panel {
    /// Put saved colours back when the app starts.
    pub fn restore(&mut self, s: &Settings) {
        for (name, color) in &s.monitors {
            if *color != Color::default() {
                self.send(name, Some(*color));
            }
        }
    }
    fn send(&mut self, name: &str, color: Option<Color>) {
        if cfg!(test) {
            return;
        }
        let _ = self
            .keeper
            .get_or_insert_with(Keeper::start)
            .tx
            .send((name.to_owned(), color));
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, s: &mut Settings) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        if let Some(k) = &self.keeper
            && let Some(e) = k.errors.try_iter().last()
        {
            self.message = match e.as_str() {
                "unsupported" => t(
                    "Tento kompozitor nedovoluje aplikacím měnit barvy (GNOME a KDE na Waylandu). Použij relaci X11, Hyprland nebo Sway.",
                    "This compositor does not let apps change colours (GNOME and KDE on Wayland). Use an X11 session, Hyprland or Sway.",
                )
                .into(),
                "busy" => t(
                    "Barvy už řídí jiná aplikace, například hyprsunset nebo gammastep. Nejdřív ji ukonči.",
                    "Another app already controls the colours, such as hyprsunset or gammastep. Close it first.",
                )
                .into(),
                _ => e,
            };
        }
        let list = self
            .outputs
            .get_or_insert_with(|| if cfg!(test) { Vec::new() } else { outputs() })
            .clone();
        let Some(out) = list.get(self.monitor).or(list.first()).cloned() else {
            ui.colored_label(RED, t("Žádný monitor", "No monitor"));
            if ui.button(t("Obnovit", "Refresh")).clicked() {
                self.outputs = None;
            }
            return;
        };
        let label = |o: &Output| format!("{} · {}×{}", o.name, o.width, o.height);
        ui.horizontal(|ui| {
            ComboBox::from_id_salt("colour-monitor")
                .width(240.)
                .selected_text(label(&out))
                .show_ui(ui, |ui| {
                    for (i, o) in list.iter().enumerate() {
                        ui.selectable_value(&mut self.monitor, i, label(o));
                    }
                });
            if ui.button(t("Obnovit", "Refresh")).clicked() {
                self.outputs = None;
            }
        });
        let before = s.monitors.get(&out.name).copied().unwrap_or_default();
        let mut c = before;
        ui.horizontal_wrapped(|ui| {
            if ui.button(t("Výchozí", "Default")).clicked() {
                c = Color::default();
            }
            for (i, l) in [
                t("Stíny", "Shadows"),
                t("Živé", "Vivid"),
                t("Tmavé hry", "Dark games"),
                t("Jasné", "Bright scenes"),
                t("Teplé", "Warm"),
            ]
            .into_iter()
            .enumerate()
            {
                if ui.selectable_label(c == preset(i), l).clicked() {
                    c = preset(i);
                }
            }
            let mut remove = None;
            for (i, (name, saved)) in s.presets.iter().enumerate() {
                let r = ui
                    .selectable_label(c == *saved, name)
                    .on_hover_text(t("Pravým tlačítkem smažeš", "Right-click to delete"));
                if r.clicked() {
                    c = *saved;
                }
                if r.secondary_clicked() {
                    remove = Some(i);
                }
            }
            if let Some(i) = remove {
                s.presets.remove(i);
            }
        });
        ui.separator();
        for (v, l, low) in [
            (&mut c.shadows, t("Stíny", "Shadows"), -100),
            (&mut c.blacks, t("Nejtmavší místa", "Darkest areas"), 0),
            (&mut c.midtones, t("Střední tóny", "Midtones"), -100),
            (&mut c.highlights, t("Světla", "Highlights"), -100),
            (&mut c.clarity, t("Výraznost", "Clarity"), -100),
            (&mut c.warmth, t("Teplota", "Warmth"), -100),
        ] {
            ui.add(Slider::new(v, low..=100).text(l));
        }
        ui.separator();
        ui.horizontal(|ui| {
            for (i, l) in [t("Vše", "All"), "R", "G", "B"].into_iter().enumerate() {
                ui.selectable_value(&mut self.channel, i, l);
            }
        });
        let old = c.rgb[self.channel.saturating_sub(1)];
        let mut new = old;
        ui.add(Slider::new(&mut new.brightness, 0..=100).text(t("Jas", "Brightness")));
        ui.add(Slider::new(&mut new.contrast, 0..=100).text(t("Kontrast", "Contrast")));
        ui.add(
            Slider::new(&mut new.gamma, 30..=280)
                .text("Gamma")
                .custom_formatter(|v, _| format!("{:.2}", v / 100.)),
        );
        edit(&mut c, self.channel, old, new);
        if c != before {
            self.message.clear();
            let neutral = c == Color::default();
            if neutral {
                s.monitors.remove(&out.name);
            } else {
                s.monitors.insert(out.name.clone(), c);
            }
            self.send(&out.name, (!neutral).then_some(c));
        }
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.name)
                    .margin(eframe::egui::Margin::symmetric(9, 7))
                    .desired_width(160.)
                    .hint_text(t("Název profilu", "Profile name")),
            );
            let name = self.name.trim().to_owned();
            if ui
                .add_enabled(
                    !name.is_empty(),
                    Button::new(t("Uložit profil", "Save profile")),
                )
                .clicked()
            {
                s.presets.retain(|p| p.0 != name);
                s.presets.push((name, c));
                self.name.clear();
            }
        });
        if !self.message.is_empty() {
            ui.colored_label(RED, &self.message);
        }
        ui.colored_label(
            MUTED,
            t(
                "Barvy platí, dokud QUANT běží. Digitální živost potřebuje ovladač a na Linuxu tu není.",
                "Colours apply while QUANT is running. Digital vibrance needs a driver API and is not available on Linux.",
            ),
        );
    }
}

/// "All" links only the property that was moved and keeps the other channels.
fn edit(c: &mut Color, channel: usize, old: Channel, new: Channel) {
    for (i, p) in c.rgb.iter_mut().enumerate() {
        if channel != 0 && i + 1 != channel {
            continue;
        }
        if old.gamma != new.gamma {
            p.gamma = new.gamma;
        }
        if old.brightness != new.brightness {
            p.brightness = new.brightness;
        }
        if old.contrast != new.contrast {
            p.contrast = new.contrast;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramps_are_neutral_and_monotone() {
        let flat = ramp(&Color::default(), 0, 1024);
        assert_eq!((flat[0], flat[1023]), (0, 65535));
        assert!((flat[512] as i32 - 32800).abs() < 40);
        for i in 0..5 {
            for ch in 0..3 {
                let r = ramp(&preset(i), ch, 256);
                assert!(r.windows(2).all(|w| w[0] <= w[1]), "preset {i}");
            }
        }
    }

    #[test]
    fn all_channels_keep_their_differences() {
        let mut c = Color::default();
        c.rgb[1].contrast = 70;
        let old = c.rgb[0];
        edit(&mut c, 0, old, Channel { gamma: 150, ..old });
        assert_eq!(c.rgb.map(|p| p.gamma), [150; 3]);
        assert_eq!(c.rgb[1].contrast, 70);
        let old = c.rgb[2];
        edit(
            &mut c,
            3,
            old,
            Channel {
                brightness: 10,
                ..old
            },
        );
        assert_eq!(c.rgb.map(|p| p.brightness), [50, 50, 10]);
    }

    #[test]
    #[ignore = "Applies an unchanged colour ramp to the first monitor for a moment"]
    fn display_accepts_a_ramp() {
        let mut d = Display::connect().unwrap();
        let name = outputs()[0].name.clone();
        assert!(!name.is_empty());
        d.set(&name, Some(&Color::default())).unwrap();
        d.set(&name, None).unwrap();
    }
}
