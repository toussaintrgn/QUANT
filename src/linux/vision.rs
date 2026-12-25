//! Live Translator and Live OCR: read text from screenshots or a selected
//! screen region, copy it to the clipboard, and optionally translate it.
//!
//! Screen capture uses the freedesktop Screenshot portal, OCR uses Tesseract,
//! and translation uses the same local Node helper as the Windows app.
use super::{ACCENT, BG, FIELD, LINE, MUTED, RED, TEXT, tr};
use eframe::egui::{
    self, Button, ColorImage, Context, CursorIcon, Label, RichText, Sense, Stroke, StrokeKind,
    TextEdit, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};
use quant::engine::{self, Result, err};
use serde::Deserialize;
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

// ---------------------------------------------------------------------------
// Languages and translation

#[derive(Clone, PartialEq, Debug)]
pub struct Languages {
    pub source: String,
    pub target: String,
}

impl Default for Languages {
    fn default() -> Self {
        Self {
            source: "auto".into(),
            target: "cs".into(),
        }
    }
}

#[derive(Deserialize, Default, Clone)]
pub struct Translation {
    pub text: String,
    pub lang: String,
}

impl Languages {
    pub fn reverse(&mut self) {
        if self.source == "auto" {
            self.source = if self.target == "en" { "cs" } else { "en" }.into();
        }
        std::mem::swap(&mut self.source, &mut self.target);
    }

    fn choices(en: bool) -> Vec<(String, String)> {
        [
            ("auto", "Rozpoznat", "Detect"),
            ("cs", "Čeština", "Czech"),
            ("en", "Angličtina", "English"),
            ("sk", "Slovenština", "Slovak"),
            ("de", "Němčina", "German"),
            ("pl", "Polština", "Polish"),
            ("uk", "Ukrajinština", "Ukrainian"),
            ("ru", "Ruština", "Russian"),
            ("fr", "Francouzština", "French"),
            ("es", "Španělština", "Spanish"),
            ("it", "Italština", "Italian"),
            ("pt", "Portugalština", "Portuguese"),
            ("tr", "Turečtina", "Turkish"),
            ("hu", "Maďarština", "Hungarian"),
            ("ro", "Rumunština", "Romanian"),
            ("nl", "Nizozemština", "Dutch"),
            ("sv", "Švédština", "Swedish"),
            ("da", "Dánština", "Danish"),
            ("fi", "Finština", "Finnish"),
            ("no", "Norština", "Norwegian"),
            ("ja", "Japonština", "Japanese"),
            ("ko", "Korejština", "Korean"),
            ("zh-CN", "Čínština", "Chinese"),
            ("ar", "Arabština", "Arabic"),
            ("vi", "Vietnamština", "Vietnamese"),
        ]
        .into_iter()
        .map(|(id, cs, eng)| (id.to_string(), tr(en, cs, eng).to_string()))
        .collect()
    }

    pub fn reply(&self, detected: &str) -> Self {
        let mut pair = self.clone();
        let lang = if detected.starts_with("zh") {
            "zh-CN"
        } else {
            detected
        };
        if pair.source == "auto"
            && lang != pair.target
            && Self::choices(false).iter().any(|(id, _)| id == lang)
        {
            pair.source = lang.to_owned();
        }
        pair.reverse();
        pair
    }

    pub fn translate(
        &self,
        text: &str,
        active: &AtomicBool,
        en: bool,
        chat: bool,
    ) -> Result<Translation> {
        if self.source == self.target || text.is_empty() {
            return Ok(Translation {
                text: text.to_owned(),
                lang: self.source.clone(),
            });
        }
        let mut child = engine::hidden(Command::new(engine::tool("node.exe")))
            .env_remove("NODE_OPTIONS")
            .args(["-e", include_str!("../../ui/translate.cjs")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(err)?;
        let payload = json!({"text":text,"from":self.source,"to":self.target,"chat":chat});
        if let Err(e) = write!(child.stdin.take().unwrap(), "{payload}") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err(e));
        }
        let mut out = child.stdout.take().unwrap();
        let data = thread::spawn(move || {
            let mut result = String::new();
            let _ = std::io::Read::read_to_string(&mut out, &mut result);
            result
        });
        let start = Instant::now();
        while child.try_wait().map_err(err)?.is_none() {
            if !active.load(SeqCst) || start.elapsed() > Duration::from_secs(9) {
                let _ = child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(32));
        }
        let status = child.wait_with_output().map_err(err)?;
        let result = data.join().unwrap_or_default();
        if status.status.success() && !result.is_empty() {
            serde_json::from_str(&result).map_err(err)
        } else {
            let why = String::from_utf8_lossy(&status.stderr);
            Err(format!(
                "{} · {}",
                tr(
                    en,
                    "Překlad selhal. Zkus to později",
                    "Translation failed. Try again later"
                ),
                if why.starts_with("HTTP ") {
                    why.trim()
                } else {
                    "Google"
                }
            ))
        }
    }
}

fn language_combo(
    ui: &mut Ui,
    id: &str,
    selected: &mut String,
    choices: &[(String, String)],
    width: f32,
) {
    let label = choices
        .iter()
        .find(|(code, _)| code == selected)
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| selected.clone());
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(label)
        .show_ui(ui, |ui| {
            for (code, name) in choices {
                ui.selectable_value(selected, code.clone(), name);
            }
        });
}

fn languages_ui(ui: &mut Ui, en: bool, lang: &mut Languages, key: &str) {
    let choices = Languages::choices(en);
    let before = lang.clone();
    let width = ui.available_width();
    let side = ((width - 44.) / 2.).max(80.);
    ui.horizontal(|ui| {
        language_combo(ui, &format!("{key}-from"), &mut lang.source, &choices, side);
        if ui
            .button("⇄")
            .on_hover_text(tr(en, "Prohodit jazyky", "Swap languages"))
            .clicked()
        {
            lang.reverse();
        }
        language_combo(
            ui,
            &format!("{key}-to"),
            &mut lang.target,
            &choices[1..],
            side,
        );
    });
    if lang.source == lang.target {
        if before.source == lang.source {
            lang.source = before.target;
        } else {
            lang.target = before.reply("").target;
        }
    }
}

struct Writer {
    pair: Languages,
    input: String,
    value: String,
    pending: Option<(Arc<AtomicBool>, mpsc::Receiver<Result<String>>)>,
    error: String,
}

impl Default for Writer {
    fn default() -> Self {
        Self {
            pair: Languages {
                source: "cs".into(),
                target: "en".into(),
            },
            input: String::new(),
            value: String::new(),
            pending: None,
            error: String::new(),
        }
    }
}

impl Writer {
    fn set_reply(&mut self, pair: Languages) {
        if self.pair != pair {
            self.cancel();
            self.pair = pair;
            self.value.clear();
            self.error.clear();
        }
    }

    fn cancel(&mut self) {
        if let Some((flag, _)) = self.pending.take() {
            flag.store(false, SeqCst);
        }
    }

    fn ui(&mut self, ui: &mut Ui, en: bool, agreed: bool) {
        let old = self.pair.clone();
        languages_ui(ui, en, &mut self.pair, "reply");
        let width = ui.available_width();
        let edit = ui.add(
            TextEdit::multiline(&mut self.input)
                .desired_width(width)
                .desired_rows(2)
                .char_limit(1200)
                .hint_text(tr(
                    en,
                    "Napiš větu nebo vlož zprávu…",
                    "Type a reply or paste a message…",
                )),
        );
        if edit.changed() || old != self.pair {
            self.cancel();
            self.value.clear();
            self.error.clear();
        }
        if let Some((_, rx)) = &self.pending
            && let Ok(value) = rx.try_recv()
        {
            self.pending = None;
            match value {
                Ok(v) => self.value = v,
                Err(e) => self.error = e,
            }
        }
        let run = agreed && self.pending.is_none() && !self.input.trim().is_empty();
        let enter =
            edit.has_focus() && ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Enter));
        if ui.horizontal(|ui| ui
            .add_enabled(
                run,
                Button::new(
                    RichText::new(if self.pending.is_some() {
                        "…"
                    } else {
                        tr(en, "Přeložit", "Translate")
                    })
                    .color(super::BG).family(super::bold_family()),
                ).fill(super::ACCENT)
                .min_size(vec2(width, 34.)),
            )).inner
            .clicked()
            || (run && enter)
        {
            if run {
                self.error.clear();
                let text = self.input.trim().to_owned();
                let pair = self.pair.clone();
                let ctx = ui.ctx().clone();
                let (tx, rx) = mpsc::channel();
                let flag = Arc::new(AtomicBool::new(true));
                self.pending = Some((flag.clone(), rx));
                thread::spawn(move || {
                    let _ = tx.send(pair.translate(&text, &flag, en, false).map(|r| r.text));
                    ctx.request_repaint();
                });
            }
        }
        if !self.error.is_empty() {
            ui.colored_label(RED, &self.error);
        }
        if !self.value.is_empty() {
            ui.add(Label::new(RichText::new(&self.value).color(ACCENT)).wrap());
            if ui.horizontal(|ui| ui
                .add(
                    Button::new(tr(en, "Kopírovat překlad", "Copy translation"))
                        .min_size(vec2(width, 34.)),
                )).inner
                .clicked()
            {
                ui.ctx().copy_text(self.value.clone());
            }
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.cancel();
    }
}

// ---------------------------------------------------------------------------
// Screen capture through xdg-desktop-portal Screenshot

#[cfg(not(target_os = "macos"))]
static REQUEST_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(not(target_os = "macos"))]
fn portal_screenshot(interactive: bool) -> Result<image::DynamicImage> {
    use std::collections::HashMap;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    let connection = Connection::session().map_err(err)?;
    let unique = connection
        .unique_name()
        .ok_or("D-Bus session unavailable")?
        .to_string();
    let sender = unique.trim_start_matches(':').replace('.', "_");
    let token = format!(
        "quant{}",
        REQUEST_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let request = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(err)?;
    let signals = request.receive_signal("Response").map_err(err)?;
    let portal = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Screenshot",
    )
    .map_err(err)?;
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("interactive", Value::from(interactive));
    let returned: OwnedObjectPath = portal.call("Screenshot", &("", options)).map_err(err)?;
    let message = if returned.as_str() == path {
        signals.into_iter().next()
    } else {
        let other = Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            returned.as_str(),
            "org.freedesktop.portal.Request",
        )
        .map_err(err)?;
        other
            .receive_signal("Response")
            .map_err(err)?
            .into_iter()
            .next()
    }
    .ok_or("Screenshot request failed")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) =
        message.body().deserialize().map_err(err)?;
    if code != 0 {
        return Err(format!("Screenshot denied ({code})"));
    }
    let uri: &str = results
        .get("uri")
        .ok_or("Screenshot returned no file")?
        .try_into()
        .map_err(err)?;
    let url = url::Url::parse(uri).map_err(err)?;
    let file = url.to_file_path().map_err(|_| "Invalid screenshot path")?;
    let loaded = image::ImageReader::open(&file)
        .map_err(err)?
        .with_guessed_format()
        .map_err(err)?
        .decode()
        .map_err(err)?;
    let _ = fs::remove_file(&file);
    Ok(loaded)
}

/// wlroots compositors without a portal backend still offer screencopy.
#[cfg(not(target_os = "macos"))]
fn grim() -> Result<image::DynamicImage> {
    let out = engine::hidden(Command::new("grim"))
        .arg("-")
        .output()
        .map_err(err)?;
    image::load_from_memory(&out.stdout).map_err(err)
}

/// Whole desktop at full size. Interactive lets the desktop offer a window or
/// an area in its own dialog, which can take a while.
#[cfg(not(target_os = "macos"))]
pub fn capture(interactive: bool) -> Result<image::DynamicImage> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(portal_screenshot(interactive));
    });
    let limit = Duration::from_secs(if interactive { 180 } else { 15 });
    let result = rx
        .recv_timeout(limit)
        .unwrap_or_else(|_| Err("Screenshot timed out".into()));
    if interactive {
        return result;
    }
    result.or_else(|e| grim().map_err(|_| e))
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

/// Without this permission macOS only captures the wallpaper.
#[cfg(target_os = "macos")]
pub fn screen_access() -> Result<()> {
    // SAFETY: both functions take no arguments.
    if unsafe { !CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess() } {
        return Err("Allow QUANT in System Settings > Privacy & Security > Screen Recording, then reopen it".into());
    }
    Ok(())
}

/// The main display. Interactive lets the user pick a window or an area.
#[cfg(target_os = "macos")]
pub fn capture(interactive: bool) -> Result<image::DynamicImage> {
    screen_access()?;
    let dir = tempfile::tempdir().map_err(err)?;
    let file = dir.path().join("screen.png");
    let mut cmd = engine::hidden(Command::new("/usr/sbin/screencapture"));
    cmd.arg("-x");
    if interactive {
        cmd.arg("-i");
    }
    cmd.arg(&file).output().map_err(err)?;
    if !file.is_file() {
        return Err("No screenshot was taken".into());
    }
    image::open(&file).map_err(err)
}

fn grab_screen() -> Result<image::RgbImage> {
    let loaded = capture(false)?;
    let img = if loaded.width().max(loaded.height()) > 4096 {
        loaded.thumbnail(4096, 4096)
    } else {
        loaded
    };
    Ok(img.to_rgb8())
}

// ---------------------------------------------------------------------------
// OCR through Tesseract

fn tesseract_code(code: &str) -> &'static str {
    match code {
        "cs" => "ces",
        "en" => "eng",
        "sk" => "slk",
        "de" => "deu",
        "pl" => "pol",
        "uk" => "ukr",
        "ru" => "rus",
        "fr" => "fra",
        "es" => "spa",
        "it" => "ita",
        "pt" => "por",
        "tr" => "tur",
        "hu" => "hun",
        "ro" => "ron",
        "nl" => "nld",
        "sv" => "swe",
        "da" => "dan",
        "fi" => "fin",
        "no" => "nor",
        "ja" => "jpn",
        "ko" => "kor",
        "zh-CN" => "chi_sim",
        "ar" => "ara",
        "vi" => "vie",
        _ => "eng",
    }
}

fn installed_tesseract_langs(binary: &Path) -> Vec<String> {
    static CACHE: OnceLock<Vec<String>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let Ok(output) = Command::new(binary).arg("--list-langs").output() else {
                return Vec::new();
            };
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| {
                    !line.is_empty()
                        && !line.starts_with("List of available")
                        && !line.contains(' ')
                })
                .map(str::to_owned)
                .collect()
        })
        .clone()
}

fn tesseract_language(binary: &Path, source: &str, en: bool) -> String {
    if source != "auto" {
        return tesseract_code(source).to_owned();
    }
    let available = installed_tesseract_langs(binary);
    if available.is_empty() {
        return "eng".into();
    }
    let mut picked = Vec::new();
    for preferred in if en { ["eng", "ces"] } else { ["ces", "eng"] } {
        if available.iter().any(|l| l == preferred) {
            picked.push(preferred);
        }
    }
    if picked.is_empty() {
        available[0].clone()
    } else {
        picked.join("+")
    }
}

fn recognize_with(binary: &Path, img: &image::RgbImage, lang: &str) -> Result<String> {
    let temp = tempfile::Builder::new()
        .suffix(".png")
        .tempfile()
        .map_err(err)?;
    img.save(temp.path()).map_err(err)?;
    let output = Command::new(binary)
        .arg(temp.path())
        .arg("stdout")
        .args(["-l", lang, "--psm", "6"])
        // More threads fight over a busy processor: 13 s instead of 1 s.
        .env("OMP_THREAD_LIMIT", "1")
        .output()
        .map_err(err)?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(why.trim().to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout).replace('\r', "");
    Ok(text
        .trim_matches(|c: char| c.is_whitespace() || c == '\x0c')
        .to_owned())
}

/// Tesseract reads large dark letters on a light page best, screens are often
/// the opposite.
fn readable(img: &image::RgbImage) -> image::RgbImage {
    let mut gray = image::imageops::grayscale(img);
    let light: u64 = gray.pixels().map(|p| p[0] as u64).sum();
    if light < 110 * gray.pixels().len() as u64 {
        image::imageops::invert(&mut gray);
    }
    let (w, h) = gray.dimensions();
    if w.max(h) < 2000 {
        gray = image::imageops::resize(&gray, w * 2, h * 2, image::imageops::FilterType::CatmullRom);
    }
    image::DynamicImage::ImageLuma8(gray).to_rgb8()
}

fn recognize(img: &image::RgbImage, source: &str, en: bool) -> Result<String> {
    let binary = engine::tool("tesseract.exe");
    let lang = tesseract_language(&binary, source, en);
    recognize_with(&binary, &readable(img), &lang).map_err(|e| {
        format!(
            "{}{}",
            tr(en, "OCR selhalo: ", "OCR failed: "),
            if e.trim().is_empty() {
                "Tesseract"
            } else {
                e.trim()
            }
        )
    })
}

// ---------------------------------------------------------------------------
// Image helpers and selection view

fn load_file(path: &Path) -> Result<image::RgbImage> {
    let mut reader = image::ImageReader::open(path)
        .map_err(err)?
        .with_guessed_format()
        .map_err(err)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(160 << 20);
    reader.limits(limits);
    let img = reader.decode().map_err(err)?;
    Ok(if img.width().max(img.height()) > 4096 {
        img.thumbnail(4096, 4096)
    } else {
        img
    }
    .to_rgb8())
}

fn from_clipboard() -> Option<image::RgbImage> {
    let data = arboard::Clipboard::new().ok()?.get_image().ok()?;
    if data.width == 0 || data.height == 0 || data.bytes.len() > 160 << 20 {
        return None;
    }
    let rgba = image::RgbaImage::from_raw(
        data.width as u32,
        data.height as u32,
        data.bytes.into_owned(),
    )?;
    let img = image::DynamicImage::ImageRgba8(rgba);
    Some(
        if img.width().max(img.height()) > 4096 {
            img.thumbnail(4096, 4096)
        } else {
            img
        }
        .to_rgb8(),
    )
}

pub fn crop_uv<P: image::Pixel + 'static>(
    img: &image::ImageBuffer<P, Vec<P::Subpixel>>,
    uv: egui::Rect,
) -> image::ImageBuffer<P, Vec<P::Subpixel>> {
    let (w, h) = img.dimensions();
    let x1 = ((uv.min.x.clamp(0., 1.)) * w as f32).round() as u32;
    let y1 = ((uv.min.y.clamp(0., 1.)) * h as f32).round() as u32;
    let x2 = ((uv.max.x.clamp(0., 1.)) * w as f32).round() as u32;
    let y2 = ((uv.max.y.clamp(0., 1.)) * h as f32).round() as u32;
    let x = x1.min(w.saturating_sub(1));
    let y = y1.min(h.saturating_sub(1));
    let cw = x2.saturating_sub(x).max(1).min(w - x);
    let ch = y2.saturating_sub(y).max(1).min(h - y);
    image::imageops::crop_imm(img, x, y, cw, ch).to_image()
}

fn scaled_preview(ui: &mut Ui, tex: &TextureHandle) {
    let size = tex.size_vec2();
    let s = (ui.available_width() / size.x).min(190. / size.y).min(1.);
    ui.image((tex.id(), size * s));
}

pub struct Still {
    img: image::RgbImage,
    pub tex: TextureHandle,
    pub uv: egui::Rect,
    view: View,
}

impl Still {
    pub fn new(ctx: &Context, img: image::RgbImage) -> Self {
        let tex = ctx.load_texture(
            "vision-area",
            ColorImage::from_rgb([img.width() as _, img.height() as _], &img),
            TextureOptions::LINEAR,
        );
        Self {
            img,
            tex,
            uv: egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            view: View::default(),
        }
    }

    fn crop(&self) -> image::RgbImage {
        crop_uv(&self.img, self.uv)
    }
}

#[derive(Clone, Copy)]
enum Drag {
    Pan(Vec2),
    Move(egui::Rect),
    Corner(egui::Pos2),
}

#[derive(Default)]
struct View {
    zoom: f32,
    offset: Vec2,
    drag: Option<(egui::Pos2, Drag)>,
}

impl View {
    fn zoom_to(&mut self, anchor: Vec2, factor: f32, max: f32) {
        let old = self.zoom.max(1.);
        self.zoom = (old * factor).clamp(1., max.max(1.));
        self.offset = anchor - (anchor - self.offset) * (self.zoom / old);
    }

    fn rect(&mut self, area: egui::Rect, base: Vec2) -> egui::Rect {
        self.zoom = self.zoom.max(1.);
        let size = base * self.zoom;
        let edge = ((size - area.size()) * 0.5).max(Vec2::ZERO);
        self.offset = self.offset.clamp(-edge, edge);
        egui::Rect::from_center_size(area.center() + self.offset, size)
    }
}

fn pixels(uv: egui::Rect, size: Vec2) -> egui::Rect {
    let at = |p: egui::Pos2| (p.to_vec2() * size).round().to_pos2();
    egui::Rect::from_min_max(at(uv.min), at(uv.max))
}

fn normalized(r: egui::Rect, size: Vec2) -> egui::Rect {
    egui::Rect::from_min_max(
        (r.min.to_vec2() / size).to_pos2(),
        (r.max.to_vec2() / size).to_pos2(),
    )
}

fn moved(r: egui::Rect, d: Vec2, size: Vec2) -> egui::Rect {
    let xy = (r.min.to_vec2() + d.round()).clamp(Vec2::ZERO, size - r.size());
    egui::Rect::from_min_size(xy.to_pos2(), r.size())
}

fn resized(anchor: egui::Pos2, b: egui::Pos2, size: Vec2) -> egui::Rect {
    let b = b.to_vec2().round().clamp(Vec2::ZERO, size).to_pos2();
    let mut r = egui::Rect::from_two_pos(anchor, b);
    for i in 0..2 {
        if r.min[i] == r.max[i] {
            if r.max[i] < size[i] {
                r.max[i] += 1.;
            } else {
                r.min[i] -= 1.;
            }
        }
    }
    r
}

fn toolbar_button(ui: &mut Ui, rect: egui::Rect, label: &str, active: bool) -> bool {
    let button = Button::new(RichText::new(label).color(if active { BG } else { TEXT }))
        .fill(if active { ACCENT } else { FIELD })
        .stroke(Stroke::new(1.0_f32, if active { ACCENT } else { LINE }));
    ui.put(rect, button).clicked()
}

impl Still {
    pub fn select(&mut self, ui: &mut Ui, en: bool) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        let full = egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.));
        let size = self.tex.size_vec2();
        let width = ui.available_width();
        let height = (ui.ctx().screen_rect().height() * 0.46).clamp(140., 360.);
        let area = ui.allocate_space(vec2(width, height.max(80.))).1;
        let response = ui.interact(area, ui.id().with("vision-region"), Sense::drag());
        let bar = ui.allocate_space(vec2(width, 29.)).1;
        let view = &mut self.view;
        let fit = (area.width() / size.x).min(area.height() / size.y);
        let base = size * fit;
        let max = (12. / fit).max(1.);
        view.zoom = view.zoom.clamp(1., max);
        let current = view.rect(area, base);
        let cell = |x: f32, w: f32| {
            egui::Rect::from_min_size(bar.min + vec2(x, 0.), vec2(w, bar.height()))
        };
        let minus = toolbar_button(ui, cell(0., 32.), "−", false);
        let fit_all = toolbar_button(
            ui,
            cell(37., 73.),
            &format!("{:.0}%", view.zoom * 100.),
            false,
        );
        let plus = toolbar_button(ui, cell(115., 32.), "+", false);
        let reset = toolbar_button(ui, cell(153., 90.), t("Celý", "All"), false);
        let _ = (fit_all, t("Zobrazit celý obrázek", "Fit image"));
        if reset {
            *view = View::default();
            self.uv = full;
        } else if plus || minus {
            let target = current.min + self.uv.center().to_vec2() * current.size();
            if plus && self.uv != full && view.zoom <= 1.001 {
                view.offset -= target - area.center();
            }
            view.zoom_to(Vec2::ZERO, if plus { 1.6 } else { 0.625 }, max);
        } else {
            let scroll = if response.hovered() {
                ui.input_mut(|i| std::mem::take(&mut i.smooth_scroll_delta.y))
            } else {
                0.
            };
            if scroll != 0. && view.drag.is_none() {
                view.zoom_to(
                    response.hover_pos().unwrap_or(area.center()) - area.center(),
                    (scroll * 0.006).exp(),
                    max,
                );
            }
        }
        let mut image = view.rect(area, base);
        let to_screen = |rect: egui::Rect| {
            egui::emath::RectTransform::from_to(full, image).transform_rect(rect)
        };
        let selected = to_screen(self.uv);
        let corners = [
            selected.left_top(),
            selected.right_top(),
            selected.right_bottom(),
            selected.left_bottom(),
        ];
        let hit = |pos: egui::Pos2| {
            corners
                .iter()
                .enumerate()
                .filter(|(_, c)| self.uv != full && c.distance(pos) <= 8.)
                .min_by(|(_, a), (_, b)| a.distance(pos).total_cmp(&b.distance(pos)))
                .map(|(i, _)| i)
        };
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if let Some(pos) = response.hover_pos() {
            let cursor = if matches!(view.drag, Some((_, Drag::Pan(_)))) {
                CursorIcon::Grabbing
            } else if let Some(i) = hit(pos) {
                if i % 2 == 0 {
                    CursorIcon::ResizeNwSe
                } else {
                    CursorIcon::ResizeNeSw
                }
            } else if self.uv != full && selected.contains(pos) {
                CursorIcon::Move
            } else {
                CursorIcon::Crosshair
            };
            ui.ctx().set_cursor_icon(cursor);
        }
        let pix = |p: egui::Pos2| {
            ((p - image.min) / image.size() * size)
                .clamp(Vec2::ZERO, size)
                .round()
                .to_pos2()
        };
        if response.drag_started()
            && let Some(a) = ui.input(|i| i.pointer.press_origin())
        {
            let pan = ui.input(|i| {
                i.pointer.secondary_down()
                    || i.pointer.middle_down()
                    || i.key_down(egui::Key::Space)
            });
            let original = pixels(self.uv, size);
            let mode = if pan {
                Drag::Pan(view.offset)
            } else if let Some(i) = hit(a) {
                Drag::Corner(pix(corners[(i + 2) % 4]))
            } else if self.uv != full && selected.contains(a) && !ui.input(|i| i.modifiers.shift) {
                Drag::Move(original)
            } else {
                Drag::Corner(pix(a))
            };
            view.drag = Some((a, mode));
        }
        if let Some((origin, drag)) = view.drag
            && let Some(p) = pointer
        {
            match drag {
                Drag::Pan(start) => view.offset = start + (p - origin),
                Drag::Move(r) => {
                    self.uv = normalized(moved(r, (p - origin) / image.size() * size, size), size)
                }
                Drag::Corner(anchor) => self.uv = normalized(resized(anchor, pix(p), size), size),
            }
        }
        if !ui.input(|i| i.pointer.any_down()) {
            view.drag = None;
        }
        image = view.rect(area, base);
        let p = ui.painter_at(area);
        p.rect_filled(area, 6, egui::Color32::from_rgb(6, 7, 9));
        let visible = image.intersect(area);
        let uv = egui::emath::RectTransform::from_to(image, full).transform_rect(visible);
        p.image(self.tex.id(), visible, uv, egui::Color32::WHITE);
        if self.uv != full {
            let s = egui::emath::RectTransform::from_to(full, image).transform_rect(self.uv);
            let mask = egui::Color32::from_black_alpha(135);
            for part in [
                image.with_max_y(s.top()),
                image.with_min_y(s.bottom()),
                egui::Rect::from_min_max(pos2(image.left(), s.top()), s.left_bottom()),
                egui::Rect::from_min_max(s.right_top(), pos2(image.right(), s.bottom())),
            ] {
                if part.is_positive() {
                    p.rect_filled(part, 0, mask);
                }
            }
            p.rect_stroke(s, 1, Stroke::new(1.5_f32, ACCENT), StrokeKind::Inside);
            for c in [
                s.left_top(),
                s.right_top(),
                s.left_bottom(),
                s.right_bottom(),
            ] {
                p.circle(c, 3.5, ACCENT, Stroke::new(1.0_f32, BG));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Background OCR/translation reader

pub struct Reading {
    pub frame: ColorImage,
    pub source: String,
    pub result: String,
    pub detected: String,
    pub count: usize,
    pub shortened: bool,
    pub copied: bool,
}

struct Reader {
    live: bool,
    active: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Result<Reading>>>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.active.store(false, SeqCst);
    }
}

fn tail(value: &str, limit: usize) -> (&str, bool) {
    if value.chars().count() <= limit {
        return (value, false);
    }
    let start = value.char_indices().rev().nth(limit - 1).unwrap().0;
    (&value[start..], true)
}

impl Reader {
    fn poll(&self) -> Option<Result<Reading>> {
        self.latest.lock().unwrap().take()
    }

    fn start(
        ctx: Context,
        img: image::RgbImage,
        uv: egui::Rect,
        live: bool,
        pair: Option<Languages>,
        ocr_lang: String,
        en: bool,
    ) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let latest = Arc::new(Mutex::new(None));
        let flag = active.clone();
        let slot = latest.clone();
        thread::spawn(move || {
            let mut previous = String::new();
            let mut copied = false;
            let mut result = translator_result();
            let mut last_source = String::new();
            let mut last_translation = Instant::now() - Duration::from_secs(2);
            let mut last_image: Option<image::RgbImage> = None;
            let mut initial = (!live).then(|| crop_uv(&img, uv));
            let mut counter = 0;
            while flag.load(SeqCst) {
                counter += 1;
                let start = Instant::now();
                let update = (|| -> Result<Reading> {
                    let img = if let Some(img) = initial.take() {
                        img
                    } else {
                        let full = grab_screen().map_err(|e| {
                            format!(
                                "{} · {e}",
                                tr(
                                    en,
                                    "Snímek obrazovky se nezdařil.",
                                    "Screen capture failed."
                                )
                            )
                        })?;
                        crop_uv(&full, uv)
                    };
                    if last_image.as_ref() != Some(&img) {
                        let source_lang = pair
                            .as_ref()
                            .map(|p| p.source.as_str())
                            .unwrap_or(ocr_lang.as_str());
                        last_source = recognize(&img, source_lang, en)?;
                    }
                    let (source, shortened) = if pair.is_some() {
                        tail(last_source.trim(), 1200)
                    } else {
                        (last_source.trim(), false)
                    };
                    if !flag.load(SeqCst) {
                        return Err("Stopped".into());
                    }
                    if source != previous || (pair.is_none() && !copied && !source.is_empty()) {
                        if let Some(pair) = &pair {
                            if !live
                                || last_translation.elapsed() >= Duration::from_millis(1100)
                                || source.is_empty()
                            {
                                result = pair.translate(source, &flag, en, live)?;
                                last_translation = Instant::now();
                                previous = source.into();
                            }
                        } else {
                            copied = !source.is_empty()
                                && arboard::Clipboard::new()
                                    .and_then(|mut c| c.set_text(source.to_owned()))
                                    .is_ok();
                            previous = source.into();
                        }
                    }
                    let scale = (680. / img.width() as f64)
                        .min(320. / img.height() as f64)
                        .min(1.);
                    let thumb = image::imageops::thumbnail(
                        &img,
                        ((img.width() as f64 * scale) as u32).max(1),
                        ((img.height() as f64 * scale) as u32).max(1),
                    );
                    let frame =
                        ColorImage::from_rgb([thumb.width() as _, thumb.height() as _], &thumb);
                    last_image = Some(img);
                    Ok(Reading {
                        frame,
                        source: if pair.is_some() {
                            previous.clone()
                        } else {
                            source.into()
                        },
                        result: result.text.clone(),
                        detected: result.lang.clone(),
                        count: counter,
                        shortened,
                        copied,
                    })
                })();
                if !flag.load(SeqCst) {
                    break;
                }
                let stop = update.is_err() || !live;
                *slot.lock().unwrap() = Some(update);
                ctx.request_repaint();
                if stop {
                    break;
                }
                let period = Duration::from_millis(if pair.is_some() { 650 } else { 480 });
                while flag.load(SeqCst) && start.elapsed() < period {
                    thread::sleep(Duration::from_millis(40));
                }
            }
        });
        Self {
            live,
            active,
            latest,
        }
    }
}

fn translator_result() -> Translation {
    Translation::default()
}

// ---------------------------------------------------------------------------
// Panel

#[derive(Default)]
pub struct Panel {
    mode: usize,
    agreed: bool,
    pair: Languages,
    detected: String,
    last_reply: Option<Languages>,
    writer: Writer,
    job: Option<Reader>,
    still: Option<Still>,
    file: Option<Still>,
    delay: bool,
    due: Option<Instant>,
    message: String,
    failed: bool,
    source: String,
    result: String,
    preview: Option<TextureHandle>,
    shown: bool,
    ocr_lang: String,
}

impl Panel {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn idle(&mut self) {
        if !self.shown {
            self.pause();
        }
        self.shown = false;
    }

    pub fn pause(&mut self) {
        self.job = None;
        self.writer.cancel();
        self.due = None;
    }

    fn clear(&mut self) {
        self.detected.clear();
        self.source.clear();
        self.result.clear();
        self.message.clear();
        self.preview = None;
        self.failed = false;
    }

    fn live(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.live)
    }

    fn receive(&mut self, ctx: &Context, en: bool, translate: bool) {
        let t = |a: &'static str, b: &'static str| tr(en, a, b);
        let Some(job) = self.job.as_ref() else { return };
        let Some(result) = job.poll() else { return };
        let live = job.live;
        if !live || result.is_err() {
            self.job = None;
        }
        match result {
            Err(e) => {
                self.failed = true;
                self.message = e;
                self.result.clear();
            }
            Ok(data) => {
                if live {
                    if let Some(texture) = &mut self.preview {
                        texture.set(data.frame, TextureOptions::LINEAR);
                    } else {
                        self.preview = Some(ctx.load_texture(
                            "vision-live-frame",
                            data.frame,
                            TextureOptions::LINEAR,
                        ));
                    }
                }
                if !data.detected.is_empty() {
                    self.detected = data.detected;
                }
                self.source = data.source;
                self.result = data.result;
                self.failed = false;
                let label = if self.source.is_empty() {
                    t("Bez textu", "No text detected")
                } else if data.shortened {
                    t("Posledních 1 200 znaků", "Last 1,200 characters")
                } else if translate {
                    t("Překlad", "Translation")
                } else if data.copied {
                    t("Zkopírováno", "Copied")
                } else {
                    t("Schránka je obsazená", "Clipboard busy")
                };
                self.message = if live {
                    format!("{}  ·  #{}  ·  {label}", t("Živě", "Live"), data.count)
                } else {
                    label.into()
                };
            }
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, folder: &Path, translate: bool) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        let ctx = ui.ctx().clone();
        let width = ui.available_width();
        self.shown = true;
        if self.ocr_lang.is_empty() {
            self.ocr_lang = "auto".into();
        }
        if !translate && self.mode == 1 {
            self.mode = 0;
            self.job = None;
            self.clear();
        }
        self.receive(&ctx, en, translate);

        let before_mode = self.mode;
        if translate {
            ui.horizontal(|ui| {
                for (i, label) in [
                    t("Obrazovka", "Screen"),
                    t("Odpověď", "Reply"),
                    t("Snímek", "Image"),
                ]
                .into_iter()
                .enumerate()
                {
                    if ui.selectable_label(self.mode == i, label).clicked() {
                        self.mode = i;
                    }
                }
            });
        } else {
            ui.horizontal(|ui| {
                for (i, label) in [(0, t("Obrazovka", "Screen")), (2, t("Snímek", "Image"))] {
                    if ui.selectable_label(self.mode == i, label).clicked() {
                        self.mode = i;
                    }
                }
            });
        }
        if before_mode != self.mode {
            if translate && self.mode == 1 {
                let reply = self.pair.reply(&self.detected);
                if self.last_reply.as_ref() != Some(&reply) {
                    self.writer.set_reply(reply.clone());
                    self.last_reply = Some(reply);
                }
            }
            if self.mode == 2 || before_mode == 2 {
                self.job = None;
                self.clear();
            }
            self.due = None;
        }

        let file_mode = self.mode == 2;
        if self.live() {
            ui.horizontal(|ui| {
                if ui.button(t("Zastavit", "Stop")).clicked() {
                    self.job = None;
                    self.message = t("Zastaveno", "Stopped").into();
                    return;
                }
                let info = if self.message.is_empty() {
                    "Live …".to_owned()
                } else {
                    self.message.clone()
                };
                ui.colored_label(ACCENT, info);
            });
        }

        let selected = if file_mode {
            self.file.is_some()
        } else {
            self.still.is_some()
        };
        if translate
            && (!self.agreed
                || (!self.live() && self.job.is_none() && (!selected || self.mode == 1)))
        {
            if ui
                .checkbox(
                    &mut self.agreed,
                    t(
                        "Povolit překlad textu přes Google",
                        "Allow Google to translate text",
                    ),
                )
                .changed()
                && !self.agreed
            {
                self.pause();
                self.clear();
            }
            if !self.agreed {
                ui.colored_label(
                    MUTED,
                    t(
                        "Snímek zůstane na PC. Při živém překladu se odesílá jen změněný text.",
                        "Images stay on your PC. Live sends text changes automatically.",
                    ),
                );
            }
        }

        if translate && self.mode == 1 {
            self.writer.ui(ui, en, self.agreed);
            if self.live() && !self.result.is_empty() {
                ui.separator();
                ui.add(Label::new(&self.result).wrap());
            }
            return;
        }

        if !self.live() {
            if translate {
                let old_pair = self.pair.clone();
                languages_ui(ui, en, &mut self.pair, "translator");
                if old_pair != self.pair {
                    self.clear();
                    self.job = None;
                }
            } else {
                let old_lang = self.ocr_lang.clone();
                let choices = Languages::choices(en);
                ui.horizontal(|ui| {
                    ui.label(t("Jazyk OCR", "OCR language"));
                    language_combo(
                        ui,
                        "ocr-lang",
                        &mut self.ocr_lang,
                        &choices,
                        (width - 130.).max(120.),
                    );
                });
                if old_lang != self.ocr_lang {
                    self.clear();
                    self.job = None;
                }
            }

            if file_mode && self.job.is_none() {
                let dropped = ui.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
                let clicked = if self.file.is_none() {
                    ui.horizontal(|ui| ui.add(
                        Button::new(t(
                            "Vyber nebo přetáhni snímek",
                            "Choose or drop a screenshot",
                        ))
                        .min_size(vec2(width, 48.)),
                    )).inner
                    .clicked()
                } else {
                    false
                };
                if self.file.is_none()
                    && ui.horizontal(|ui| ui
                        .add(
                            Button::new(t(
                                "Vložit snímek ze schránky",
                                "Paste screenshot from clipboard",
                            ))
                            .min_size(vec2(width, 34.)),
                        )).inner
                        .clicked()
                {
                    self.clear();
                    if let Some(img) = from_clipboard() {
                        self.file = Some(Still::new(&ctx, img));
                    } else {
                        self.message = t(
                            "Ve schránce není použitelný obrázek.",
                            "No usable image in the clipboard.",
                        )
                        .into();
                        self.failed = true;
                    }
                }
                if let Some(path) = dropped.or_else(|| {
                    if clicked {
                        rfd::FileDialog::new()
                            .add_filter("Image", &["jpg", "jpeg", "png", "bmp", "webp", "gif"])
                            .pick_file()
                    } else {
                        None
                    }
                }) {
                    self.clear();
                    self.file = None;
                    match load_file(&path) {
                        Ok(img) => self.file = Some(Still::new(&ctx, img)),
                        Err(e) => {
                            self.failed = true;
                            self.message = e;
                        }
                    }
                }
            }

            if !file_mode && self.still.is_none() {
                ui.horizontal(|ui| {
                    ui.checkbox(
                        &mut self.delay,
                        t(
                            "Odpočet 3 s pro přepnutí okna",
                            "3 second delay to switch windows",
                        ),
                    );
                });
                if let Some(due) = self.due {
                    ctx.request_repaint_after(Duration::from_millis(60));
                    if ui.button(t("Zrušit", "Cancel")).clicked() {
                        self.due = None;
                    } else if Instant::now() >= due {
                        self.due = None;
                        ctx.request_repaint();
                        match grab_screen() {
                            Ok(img) => {
                                self.still = Some(Still::new(&ctx, img));
                                self.clear();
                            }
                            Err(e) => {
                                self.failed = true;
                                self.message = format!(
                                    "{} · {e}",
                                    t("Snímek obrazovky se nezdařil.", "Screen capture failed.")
                                );
                            }
                        }
                    }
                } else if ui.horizontal(|ui| ui
                    .add(
                        Button::new(
                            RichText::new(t("Vyfotit obrazovku", "Capture screen")).color(super::BG).family(super::bold_family()),
                        ).fill(super::ACCENT)
                        .min_size(vec2(width, 38.)),
                    )).inner
                    .clicked()
                {
                    self.due =
                        Some(Instant::now() + Duration::from_secs(if self.delay { 3 } else { 0 }));
                    ctx.request_repaint();
                }
                ui.colored_label(
                    MUTED,
                    if translate {
                        t(
                            "Tažením označ text. Živý překlad běží, dokud ho nezastavíš.",
                            "Drag over text in the preview. Live translation runs until you stop it.",
                        )
                    } else {
                        t(
                            "Tažením označ text. Živé OCR průběžně kopíruje změny do schránky.",
                            "Drag over text in the preview. Live OCR copies changes to the clipboard.",
                        )
                    },
                );
            }

            let still = if file_mode {
                &mut self.file
            } else {
                &mut self.still
            };
            if let Some(still) = still {
                let old = still.uv;
                still.select(ui, en);
                if old != still.uv {
                    self.job = None;
                    self.detected.clear();
                    self.source.clear();
                    self.result.clear();
                    self.message.clear();
                }
                let r = ui.allocate_space(vec2(width, 34.)).1;
                let third = (width + 6.) / 3.;
                let cell = |i: f32, n: f32| {
                    egui::Rect::from_min_size(
                        r.min + vec2(i * third, 0.),
                        vec2(third * n - 6., 34.),
                    )
                };
                if toolbar_button(ui, cell(0., 1.), t("Nový", "New"), false) {
                    self.job = None;
                    self.clear();
                    if file_mode {
                        self.file = None;
                    } else {
                        self.still = None;
                    }
                    return;
                }
                let allowed = (!translate || self.agreed) && self.job.is_none();
                let (single, live) = ui
                    .add_enabled_ui(allowed, |ui| {
                        let live = !file_mode
                            && toolbar_button(ui, cell(1., 1.), t("Živě", "Live"), false);
                        let single = toolbar_button(
                            ui,
                            if file_mode {
                                cell(1., 2.)
                            } else {
                                cell(2., 1.)
                            },
                            if self.job.is_some() {
                                "…"
                            } else if translate {
                                t("Přeložit", "Translate")
                            } else {
                                "OCR"
                            },
                            true,
                        );
                        (single, live)
                    })
                    .inner;
                if allowed && (live || single) {
                    let pair = translate.then(|| self.pair.clone());
                    self.job = Some(Reader::start(
                        ctx.clone(),
                        still.img.clone(),
                        still.uv,
                        live,
                        pair,
                        self.ocr_lang.clone(),
                        en,
                    ));
                    self.clear();
                    ctx.request_repaint();
                    return;
                }
                if !translate
                    && ui
                        .button(t("Uložit výřez PNG", "Save crop as PNG"))
                        .clicked()
                {
                    let images = folder.join("Images");
                    let target = images.join(format!(
                        "QUANT OCR {}.png",
                        chrono::Local::now().format("%Y-%m-%d %H-%M-%S-%f")
                    ));
                    let saved = fs::create_dir_all(&images)
                        .map_err(err)
                        .and_then(|_| still.crop().save(&target).map_err(err));
                    match saved {
                        Ok(()) => {
                            self.failed = false;
                            self.message = t("Uloženo do knihovny", "Saved to library").into();
                        }
                        Err(e) => {
                            self.failed = true;
                            self.message = e;
                        }
                    }
                }
                if self.source.is_empty() {
                    ui.colored_label(
                        MUTED,
                        t(
                            "Kolečkem přibliž, pravým tlačítkem posuň náhled. Tažením nebo za rohy uprav výběr.",
                            "Scroll to zoom, right-drag to pan. Drag or use the corners to resize the selection.",
                        ),
                    );
                }
            }
        } else if let Some(tex) = &self.preview {
            scaled_preview(ui, tex);
        }

        if !self.live() && !self.message.is_empty() {
            ui.colored_label(if self.failed { RED } else { ACCENT }, &self.message);
        }
        let output = if translate {
            &self.result
        } else {
            &self.source
        };
        if !output.is_empty() {
            if ui
                .add(Button::new(t("Kopírovat výsledek", "Copy result")))
                .clicked()
            {
                ctx.copy_text(output.clone());
            }
            ui.add(Label::new(output).wrap().selectable(true));
        }
        if translate && !self.source.is_empty() {
            ui.collapsing(t("Původní text", "Original text"), |ui| {
                ui.add(Label::new(&self.source).wrap().selectable(true));
            });
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn unicode_tail() {
        assert_eq!(tail("čéřŽ 😀", 3), ("Ž 😀", true));
        assert_eq!(tail("123", 3), ("123", false));
    }

    #[test]
    fn swap_never_targets_auto() {
        let mut l = Languages::default();
        l.reverse();
        assert_eq!((&*l.source, &*l.target), ("cs", "en"));
    }

    #[test]
    fn detected_reply_language() {
        let l = Languages::default();
        assert_eq!(l.reply("de").target, "de");
        assert_eq!(l.reply("cs").target, "en");
        assert_eq!(l.reply("xyz").target, "en");
        assert_eq!(l.reply("zh-TW").target, "zh-CN");
        assert_eq!(l.reply("pl").source, "cs");
    }

    #[test]
    fn crop_and_language_mapping() {
        let img = image::RgbImage::from_fn(100, 50, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 0])
        });
        let crop = crop_uv(
            &img,
            egui::Rect::from_min_max(pos2(0.1, 0.2), pos2(0.6, 0.8)),
        );
        assert_eq!(crop.dimensions(), (50, 30));
        assert_eq!(tesseract_code("cs"), "ces");
        assert_eq!(tesseract_code("zh-CN"), "chi_sim");
        assert_eq!(tesseract_code("unknown"), "eng");
    }

    #[test]
    fn tesseract_wrapper_reads_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-tesseract");
        fs::write(&script, "#!/bin/sh\necho 'hello world'\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let img = image::RgbImage::new(20, 10);
        assert_eq!(recognize_with(&script, &img, "eng").unwrap(), "hello world");
    }

    #[test]
    fn tesseract_reads_screenshot_when_available() {
        let binary = engine::tool("tesseract.exe");
        if Command::new(&binary)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/tools/ytvideo.png");
        let img = load_file(&path).unwrap();
        let text = recognize(&img, "en", true).unwrap();
        assert!(text.contains("QUANT") || text.contains("YouTube"), "{text}");
    }

    #[test]
    fn ocr_reader_extracts_text_when_tesseract_available() {
        let binary = engine::tool("tesseract.exe");
        if Command::new(&binary)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/tools/ytvideo.png");
        let img = load_file(&path).unwrap();
        let ctx = Context::default();
        let reader = Reader::start(
            ctx,
            img,
            egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            false,
            None,
            "en".into(),
            true,
        );
        let start = Instant::now();
        loop {
            if let Some(result) = reader.poll() {
                let reading = result.unwrap();
                assert!(
                    reading.source.contains("QUANT") || reading.source.contains("YouTube"),
                    "{}",
                    reading.source
                );
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    #[ignore = "Requires a running xdg-desktop-portal Screenshot backend"]
    fn portal_screenshot_works() {
        let img = grab_screen().unwrap();
        assert!(img.width() > 100 && img.height() > 100);
    }
}
