//! Auto clicker. Points are chosen on a screenshot, because Wayland does not
//! tell apps where the cursor is. Escape or F6 always stops it.
use super::{ACCENT, MUTED, RED, input, tr, vision};
use eframe::egui::{
    Align2, Button, Color32, Context, DragValue, FontId, RichText, ScrollArea, Sense, Ui, vec2,
};
use quant::engine::Result;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Position as a fraction of the whole desktop.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct Point {
    pub x: f32,
    pub y: f32,
    pub delay: u32,
    /// Button for this step. `None` uses the plan button.
    #[serde(default)]
    pub button: Option<MouseButton>,
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}
impl MouseButton {
    fn tap(self) -> u16 {
        match self {
            Self::Left => input::BTN_LEFT,
            Self::Right => input::BTN_RIGHT,
            Self::Middle => input::BTN_MIDDLE,
        }
    }
    /// The next button when the user selects the step button again.
    pub fn toggle(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Middle,
            Self::Middle => Self::Left,
        }
    }
    pub fn label(self, en: bool) -> &'static str {
        match self {
            Self::Left => "L",
            Self::Right => if en { "R" } else { "P" },
            Self::Middle => "M",
        }
    }
}
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Plan {
    pub points: Vec<Point>,
    pub button: String,
    pub interval: u32,
    pub cycles: u32,
    pub countdown: u32,
    pub double: bool,
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            button: "left".into(),
            interval: 150,
            cycles: 0,
            countdown: 3,
            double: false,
        }
    }
}
impl Plan {
    /// The same limits as the Windows app, also for hand-edited preferences.
    fn validate(&self) -> bool {
        self.points.len() <= 100
            && (30..=60000).contains(&self.interval)
            && self.points.iter().all(|p| (30..=60000).contains(&p.delay))
            && self.cycles <= 10000
            && (1..=15).contains(&self.countdown)
    }
    /// Button for one step: the point button, else the plan button.
    fn button_for(&self, point: Option<Point>) -> MouseButton {
        point.and_then(|p| p.button).unwrap_or(match self.button.as_str() {
            "right" => MouseButton::Right,
            "middle" => MouseButton::Middle,
            _ => MouseButton::Left,
        })
    }
    fn step(&self, i: u64) -> (Option<Point>, u32) {
        let p = self
            .points
            .get((i % self.points.len().max(1) as u64) as usize)
            .copied();
        (p, p.map_or(self.interval, |p| p.delay))
    }
    fn total(&self) -> u64 {
        self.cycles as u64 * self.points.len().max(1) as u64
    }
}

#[derive(Default, Clone)]
struct Progress {
    countdown: u32,
    done: u64,
    ended: Option<Result<()>>,
}
struct Session {
    stop: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    _keys: input::Watcher,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

fn pause(ms: u32, stop: &AtomicBool) -> bool {
    let end = Instant::now() + Duration::from_millis(ms as u64);
    while !stop.load(SeqCst) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(Duration::from_millis(12)));
    }
    false
}

/// Clicks go to `click` so the order and limits can be tested without a mouse.
fn run(
    plan: &Plan,
    stop: &AtomicBool,
    progress: &Mutex<Progress>,
    mut click: impl FnMut(Option<Point>) -> Result<()>,
) -> Result<()> {
    for n in (1..=plan.countdown).rev() {
        progress.lock().unwrap().countdown = n;
        if !pause(1000, stop) {
            return Ok(());
        }
    }
    progress.lock().unwrap().countdown = 0;
    let total = plan.total();
    let mut i = 0;
    while !stop.load(SeqCst) && (total == 0 || i < total) {
        let (point, delay) = plan.step(i);
        click(point)?;
        if plan.double && pause(65, stop) {
            click(point)?;
        }
        i += 1;
        progress.lock().unwrap().done = i;
        if i != total && !pause(delay, stop) {
            break;
        }
    }
    Ok(())
}

impl Session {
    fn start(plan: Plan, ctx: Context) -> Result<Self> {
        if !plan.validate() {
            return Err("invalid".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        // Without a working stop key the clicker must not start at all.
        let keys = ["Esc", "F6"]
            .iter()
            .map(|k| (input::Combo::parse(k).unwrap(), 0))
            .collect();
        // Opened first because it asks for the permission on macOS.
        let mut device = input::Device::pointer()?;
        let keys = input::watch(keys, move |_| flag.store(true, SeqCst))?;
        let progress = Arc::new(Mutex::new(Progress::default()));
        let (flag, out) = (stop.clone(), progress.clone());
        thread::spawn(move || {
            let result = run(&plan, &flag, &out, |point| {
                if let Some(p) = point {
                    device.jump(p.x, p.y)?;
                    thread::sleep(Duration::from_millis(8));
                }
                ctx.request_repaint();
                device.tap(plan.button_for(point).tap())
            });
            out.lock().unwrap().ended = Some(result);
            ctx.request_repaint();
        });
        Ok(Self {
            stop,
            progress,
            _keys: keys,
        })
    }
}

#[derive(Default)]
pub struct Panel {
    session: Option<Session>,
    grabbing: Option<mpsc::Receiver<Result<image::DynamicImage>>>,
    picking: Option<vision::Still>,
    message: String,
}
impl Panel {
    pub fn active(&self) -> bool {
        self.session.is_some() || self.grabbing.is_some()
    }

    fn pick(&mut self, ui: &mut Ui, en: bool, plan: &mut Plan) {
        let Some(still) = &self.picking else { return };
        ui.label(tr(
            en,
            "Klikáním do snímku přidávej body v pořadí.",
            "Click the picture to add points in order.",
        ));
        let size = still.tex.size_vec2();
        let k = (ui.available_width() / size.x).min(400. / size.y);
        let r = ui.add(eframe::egui::Image::new((still.tex.id(), size * k)).sense(Sense::click()));
        for (i, p) in plan.points.iter().enumerate() {
            let at = r.rect.min + vec2(p.x, p.y) * r.rect.size();
            ui.painter().circle_filled(at, 9., ACCENT);
            ui.painter().text(
                at,
                Align2::CENTER_CENTER,
                (i + 1).to_string(),
                FontId::proportional(11.),
                Color32::BLACK,
            );
        }
        if r.clicked()
            && plan.points.len() < 100
            && let Some(at) = r.interact_pointer_pos()
        {
            let uv = (at - r.rect.min) / r.rect.size();
            plan.points.push(Point {
                x: uv.x.clamp(0., 1.),
                y: uv.y.clamp(0., 1.),
                delay: plan.interval,
                button: None,
            });
        }
        if ui.button(tr(en, "Hotovo", "Done")).clicked() {
            self.picking = None;
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, plan: &mut Plan) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        if let Some(rx) = &self.grabbing
            && let Ok(result) = rx.try_recv()
        {
            self.grabbing = None;
            match result {
                Ok(img) => {
                    self.picking = Some(vision::Still::new(
                        ui.ctx(),
                        img.thumbnail(2048, 2048).to_rgb8(),
                    ))
                }
                Err(e) => self.message = e,
            }
        }
        if let Some(s) = &self.session {
            let p = s.progress.lock().unwrap().clone();
            if let Some(end) = p.ended {
                self.session = None;
                self.message = end.err().unwrap_or_default();
            } else {
                ui.heading(if p.countdown > 0 {
                    format!("{} {}", t("Začínám za", "Starting in"), p.countdown)
                } else {
                    let total = plan.total();
                    if total == 0 {
                        format!("{} {}", t("Kliknutí:", "Clicks:"), p.done)
                    } else {
                        format!("{} {} / {total}", t("Kliknutí:", "Clicks:"), p.done)
                    }
                });
                ui.label(t(
                    "Esc nebo F6 zastaví klikání.",
                    "Esc or F6 stops clicking.",
                ));
                if ui
                    .horizontal(|ui| {
                        ui.add(Button::new(t("Zastavit", "Stop")).min_size(vec2(160., 38.)))
                    })
                    .inner
                    .clicked()
                {
                    self.session = None;
                }
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                return;
            }
        }
        if self.picking.is_some() {
            self.pick(ui, en, plan);
            return;
        }
        ui.horizontal(|ui| {
            for (id, cs, eng) in [
                ("left", "Levé", "Left"),
                ("right", "Pravé", "Right"),
                ("middle", "Prostřední", "Middle"),
            ] {
                ui.selectable_value(&mut plan.button, id.into(), tr(en, cs, eng));
            }
            ui.checkbox(&mut plan.double, t("Dvojklik", "Double click"));
        });
        eframe::egui::Grid::new("clicker")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label(t("Interval", "Interval"));
                ui.add(
                    DragValue::new(&mut plan.interval)
                        .range(30..=60000)
                        .suffix(" ms"),
                );
                ui.end_row();
                ui.label(t("Opakování (0 = bez konce)", "Repeats (0 = endless)"));
                ui.add(DragValue::new(&mut plan.cycles).range(0..=10000));
                ui.end_row();
                ui.label(t("Odpočet", "Countdown"));
                ui.add(
                    DragValue::new(&mut plan.countdown)
                        .range(1..=15)
                        .suffix(" s"),
                );
                ui.end_row();
            });
        ui.add_space(6.);
        if plan.points.is_empty() {
            ui.colored_label(
                MUTED,
                t(
                    "Bez bodů se kliká tam, kde je právě kurzor.",
                    "Without points it clicks wherever the cursor is.",
                ),
            );
        }
        let mut remove = None;
        let default_button = plan.button_for(None);
        ScrollArea::vertical().max_height(170.).show(ui, |ui| {
            for (i, p) in plan.points.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    let current = p.button.unwrap_or(default_button);
                    if ui
                        .small_button(current.label(en))
                        .on_hover_text(tr(
                            en,
                            "Tlačítko myši pro tento bod",
                            "Mouse button for this step",
                        ))
                        .clicked()
                    {
                        p.button = Some(current.toggle());
                    }
                    ui.label(format!(
                        "{}.  {:.1} %, {:.1} %",
                        i + 1,
                        p.x * 100.,
                        p.y * 100.
                    ));
                    ui.add(DragValue::new(&mut p.delay).range(30..=60000).suffix(" ms"));
                    if ui.small_button("×").clicked() {
                        remove = Some(i);
                    }
                });
            }
        });
        if let Some(i) = remove {
            plan.points.remove(i);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.grabbing.is_none(),
                    Button::new(t("Vybrat body na obrazovce", "Choose points on screen")),
                )
                .clicked()
            {
                let (tx, rx) = mpsc::channel();
                self.grabbing = Some(rx);
                self.message.clear();
                let ctx = ui.ctx().clone();
                thread::spawn(move || {
                    let _ = tx.send(vision::capture(false));
                    ctx.request_repaint();
                });
            }
            if !plan.points.is_empty() && ui.button(t("Smazat body", "Clear points")).clicked() {
                plan.points.clear();
            }
        });
        ui.add_space(8.);
        if ui
            .horizontal(|ui| {
                ui.add(
                    Button::new(
                        RichText::new(t("Spustit", "Start"))
                            .color(super::BG)
                            .family(super::bold_family()),
                    )
                    .fill(super::ACCENT)
                    .min_size(vec2(160., 38.)),
                )
            })
            .inner
            .clicked()
        {
            self.message.clear();
            match Session::start(plan.clone(), ui.ctx().clone()) {
                Ok(s) => self.session = Some(s),
                Err(e) => self.message = e,
            }
        }
        if !self.message.is_empty() {
            ui.colored_label(RED, &self.message);
            if self.message.contains("/dev/") || self.message.contains("Accessibility") {
                setup_hint(ui, en);
            }
        }
    }
}

/// Shown when the user cannot open uinput or the keyboards yet.
pub fn setup_hint(ui: &mut Ui, en: bool) {
    if cfg!(target_os = "macos") {
        if ui
            .button(tr(en, "Otevřít nastavení", "Open settings"))
            .clicked()
        {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(input::SETTINGS)
                .spawn();
        }
        return;
    }
    ui.label(tr(
        en,
        "QUANT potřebuje přístup k vstupním zařízením. Spusť tento příkaz a znovu se přihlas:",
        "QUANT needs access to input devices. Run this command, then sign out and back in:",
    ));
    ui.add(eframe::egui::Label::new(RichText::new(input::SETUP).monospace().size(11.)).wrap());
    if ui
        .button(tr(en, "Kopírovat příkaz", "Copy command"))
        .clicked()
    {
        ui.ctx().copy_text(input::SETUP.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_runs_in_order_and_stops() {
        let mut plan = Plan {
            cycles: 2,
            countdown: 1,
            interval: 30,
            ..Default::default()
        };
        plan.points = [0.1, 0.9]
            .map(|x| Point {
                x,
                y: 0.5,
                delay: 30,
                button: (x > 0.5).then_some(MouseButton::Right),
            })
            .to_vec();
        assert!(plan.validate());
        assert_eq!(plan.button_for(plan.points.first().copied()), MouseButton::Left);
        assert_eq!(plan.button_for(plan.points.last().copied()), MouseButton::Right);
        let (stop, progress) = (AtomicBool::new(false), Mutex::new(Progress::default()));
        let mut seen = Vec::new();
        run(&plan, &stop, &progress, |p| {
            seen.push(p.unwrap().x);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [0.1, 0.9, 0.1, 0.9]);
        assert_eq!(progress.lock().unwrap().done, 4);
        // Endless plan, stopped from the third click.
        plan.cycles = 0;
        let mut n = 0;
        run(&plan, &stop, &progress, |_| {
            n += 1;
            stop.store(n == 3, SeqCst);
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 3);
        plan.points[0].delay = 0;
        assert!(!plan.validate());
    }
}
