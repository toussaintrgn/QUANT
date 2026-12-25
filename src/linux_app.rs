//! Native Linux front-end for QUANT.
//!
//! Shares the tool catalog, icons, conversion engine and library with the
//! Windows application. Tools that depend on Windows-only APIs (screen
//! capture, WASAPI audio, phone bridge, OCR, registry cleanup…) stay listed
//! in the catalog with their description, but are marked as unavailable.

use eframe::egui::{
    self, Align2, Button, Color32, ColorImage, ComboBox, Context, CursorIcon, DragValue, FontId,
    Frame, Margin, Mesh, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, TextureHandle,
    TextureOptions, Ui, Vec2, pos2, vec2,
};
use quant::engine::{self, Job, Result};
use quant::system;
use quant::workshop;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

#[path = "linux/apps.rs"]
mod apps;
#[path = "linux/audio.rs"]
mod audio;
#[path = "linux/clicker.rs"]
mod clicker;
#[cfg_attr(target_os = "macos", path = "macos/colour.rs")]
#[cfg_attr(not(target_os = "macos"), path = "linux/colour.rs")]
mod colour;
#[path = "linux/connect.rs"]
mod connect;
#[path = "linux/disk.rs"]
mod disk;
#[cfg_attr(target_os = "macos", path = "macos/input.rs")]
#[cfg_attr(not(target_os = "macos"), path = "linux/input.rs")]
mod input;
#[path = "linux/limiter.rs"]
mod limiter;
#[path = "linux/narration.rs"]
mod narration;
#[path = "linux/phone.rs"]
mod phone;
#[path = "linux/restore.rs"]
mod restore;
#[path = "linux/screen.rs"]
mod screen;
#[path = "linux/share.rs"]
mod share;
#[path = "linux/sorter.rs"]
mod sorter;
#[path = "linux/vision.rs"]
mod vision;

const OS: &str = if cfg!(target_os = "macos") {
    "macOS"
} else {
    "Linux"
};
const BG: Color32 = Color32::from_rgb(11, 11, 14);
const PANEL: Color32 = Color32::from_rgb(19, 19, 22);
const FIELD: Color32 = Color32::from_rgb(25, 25, 29);
const LINE: Color32 = Color32::from_rgb(40, 40, 46);
const TEXT: Color32 = Color32::from_rgb(247, 247, 250);
const MUTED: Color32 = Color32::from_rgb(182, 182, 191);
const ACCENT: Color32 = Color32::from_rgb(96, 229, 160);
const RED: Color32 = Color32::from_rgb(255, 116, 126);

fn tr(en: bool, cs: &'static str, en_s: &'static str) -> &'static str {
    if en { en_s } else { cs }
}

fn config_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Application Support/QUANT");
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("QUANT")
}

fn cache_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Caches/QUANT");
    }
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("QUANT")
}

/// X11 clipboards vanish with their owner, so one stays open with the app.
fn clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard) -> std::result::Result<T, arboard::Error>,
) -> Result<T> {
    static OPEN: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
    let mut slot = OPEN.lock().unwrap();
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new().map_err(engine::err)?);
    }
    f(slot.as_mut().unwrap()).map_err(engine::err)
}
fn copy_text(text: &str) -> Result<()> {
    clipboard(|c| c.set_text(text))
}
fn copy_image(img: &image::RgbaImage) -> Result<()> {
    clipboard(|c| {
        c.set_image(arboard::ImageData {
            width: img.width() as _,
            height: img.height() as _,
            bytes: img.as_raw().into(),
        })
    })
}

fn default_folder() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("QUANT")
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
struct Prefs {
    en: bool,
    folder: PathBuf,
    options: HashMap<String, String>,
    favs: HashSet<String>,
    /// Selected online platform, matching the Windows `group` preference.
    group: usize,
    phone_ip: String,
    mobile: connect::Settings,
    narration: narration::Settings,
    sorter: sorter::Config,
    audio: audio::Settings,
    clicker: clicker::Plan,
    colour: colour::Settings,
    limiter: limiter::Settings,
    screen: screen::Settings,
}

/// Czech and Slovak systems start in Czech, all others in English.
fn english(lang: &str) -> bool {
    !(lang.starts_with("cs") || lang.starts_with("sk"))
}
impl Default for Prefs {
    fn default() -> Self {
        let lang = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
        Self {
            en: english(&lang.unwrap_or_default()),
            folder: default_folder(),
            options: HashMap::new(),
            favs: HashSet::new(),
            group: 0,
            phone_ip: String::new(),
            mobile: connect::Settings::default(),
            narration: narration::Settings::default(),
            sorter: sorter::Config::default(),
            audio: audio::Settings::default(),
            clicker: clicker::Plan::default(),
            colour: colour::Settings::default(),
            limiter: limiter::Settings::default(),
            screen: screen::Settings::default(),
        }
    }
}

fn load_prefs() -> Prefs {
    fs::read(config_dir().join("preferences.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_prefs(p: &Prefs) -> Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(engine::err)?;
    let tmp = dir.join("preferences.new");
    fs::write(&tmp, serde_json::to_vec_pretty(p).map_err(engine::err)?).map_err(engine::err)?;
    fs::rename(tmp, dir.join("preferences.json")).map_err(engine::err)
}

#[derive(Deserialize, Clone)]
struct Tool {
    id: String,
    title: String,
    sub: String,
    #[serde(rename = "type")]
    kind: String,
    category: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    options: Option<BTreeMap<String, String>>,
    #[serde(default)]
    opt: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    hint: Option<String>,
    #[serde(default)]
    formats: Option<String>,
    #[serde(default)]
    placeholder: Option<String>,
    #[serde(default)]
    number: Option<Vec<f64>>,
    #[serde(default)]
    disabled: bool,
}

fn catalog(en: bool) -> Vec<Tool> {
    let raw = if en {
        include_str!("../ui/en.json")
    } else {
        include_str!("../ui/cs.json")
    };
    serde_json::from_str::<Vec<Tool>>(raw)
        .unwrap()
        .into_iter()
        .filter(|t| !t.disabled)
        .collect()
}

/// Every tool in the shared catalog has a Linux implementation. A new kind
/// added on Windows stays visible here and says that it is not ported yet.
/// The desktop's own sans-serif font, regular and bold, with egui's built-in
/// fonts behind it. Hack is last because it has the arrows the others lack.
fn fonts(ctx: &Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut names = fonts.families[&egui::FontFamily::Proportional].clone();
    names.push("Hack".into());
    // Helvetica and egui's fonts have no check mark.
    #[cfg(target_os = "macos")]
    if let Some(data) = font_file("/System/Library/Fonts/Menlo.ttc", 0) {
        fonts.font_data.insert("symbols".into(), data.into());
        names.push("symbols".into());
    }
    for (family, name, style) in [
        (egui::FontFamily::Proportional, "regular", "regular"),
        (egui::FontFamily::Name("bold".into()), "bold", "semibold"),
    ] {
        let mut names = names.clone();
        if let Some(data) = system_font(style) {
            fonts.font_data.insert(name.into(), data.into());
            names.insert(0, name.into());
        }
        fonts.families.insert(family, names);
    }
    ctx.set_fonts(fonts);
}

#[cfg(target_os = "macos")]
fn system_font(style: &str) -> Option<egui::FontData> {
    font_file(
        "/System/Library/Fonts/Helvetica.ttc",
        u32::from(style == "semibold"),
    )
}
#[cfg(target_os = "macos")]
fn font_file(path: &str, index: u32) -> Option<egui::FontData> {
    let bytes = fs::read(path).ok()?;
    // egui panics on fonts it cannot parse.
    ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    let mut data = egui::FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

#[cfg(not(target_os = "macos"))]
fn system_font(style: &str) -> Option<egui::FontData> {
    let out = engine::hidden(Command::new("fc-match"))
        .args(["-f", "%{index}\n%{file}"])
        .arg(format!("Inter,Noto Sans,DejaVu Sans,sans-serif:{style}"))
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let (index, file) = text.split_once('\n')?;
    // The high bits name an instance of a variable font.
    let index = index.parse::<u32>().ok()? & 0xffff;
    let bytes = fs::read(file).ok()?;
    // egui panics on fonts it cannot parse.
    ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    let mut data = egui::FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

/// These still depend on Linux programs or devices.
const NOT_ON_MACOS: [&str; 15] = [
    "capture", "clipping", "mixer", "microphone", "voice", "clicker", "display", "uninstall",
    "limiter", "restore", "cover", "wifimic", "touchpad", "second", "speaker",
];

fn supported(t: &Tool) -> bool {
    if cfg!(target_os = "macos") && NOT_ON_MACOS.contains(&t.kind.as_str()) {
        return false;
    }
    matches!(
        t.kind.as_str(),
        "file" | "url" | "quick" | "studio" | "finder" | "text" | "duplicate" | "phone" | "share"
            | "sorter" | "disk" | "narration" | "wificam" | "clipboard" | "restore" | "translate"
            | "ocr" | "capture" | "clipping" | "screenshot" | "mixer" | "microphone" | "voice"
            | "wifimic" | "touchpad" | "second" | "speaker" | "clicker" | "display" | "uninstall"
            | "limiter" | "netcheck" | "symbols" | "cover"
    )
}

// ---------------------------------------------------------------------------
// Shared helpers (port of the pure parts of tools.rs)

fn fold(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'č' => 'c',
            'ď' => 'd',
            'é' | 'ě' => 'e',
            'í' => 'i',
            'ň' => 'n',
            'ó' => 'o',
            'ř' => 'r',
            'š' => 's',
            'ť' => 't',
            'ú' | 'ů' => 'u',
            'ý' => 'y',
            'ž' => 'z',
            _ => c,
        })
        .collect()
}

fn matches_query(t: &Tool, q: &str) -> bool {
    if q.trim().is_empty() {
        return true;
    }
    let text = fold(&format!("{} {} {}", t.title, t.tags, t.sub));
    q.split_whitespace().all(|w| text.contains(&fold(w)))
}

/// Same category colours as the Windows app.
fn group_tint(group: &str) -> Color32 {
    match group {
        "audio" => Color32::from_rgb(240, 185, 119),
        "video" => Color32::from_rgb(133, 188, 255),
        "utils" => ACCENT,
        _ => Color32::from_rgb(190, 170, 255),
    }
}

/// Main tools first, in the same order as the Windows app.
fn rank(id: &str) -> u8 {
    match id {
        "capture" | "clipping" | "narration" => 0,
        "voice" | "wifimic" | "wificam" | "touchpad" | "clipboard" | "second" | "ocr"
        | "speaker" | "translate" => 1,
        "disk" | "uninstall" | "sorter" | "filelink" | "clicker" | "screenshot" | "mixer"
        | "microphone" | "phone" | "display" => 2,
        _ => 3,
    }
}

/// One line of text that ends in "…" when it does not fit.
fn line(ui: &Ui, left_center: egui::Pos2, width: f32, text: &str, font: FontId, col: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, col);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.));
    let galley = ui.painter().layout_job(job);
    let pos = left_center - vec2(0., galley.size().y / 2.);
    ui.painter().galley(pos, galley, col);
}

fn bold_family() -> egui::FontFamily {
    egui::FontFamily::Name("bold".into())
}

fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, egui::FontFamily::Name("bold".into())))
        .color(TEXT)
}

fn paint([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() == 6 && s.is_ascii() {
        let x = u32::from_str_radix(s, 16).ok()?;
        Some([(x >> 16) as _, (x >> 8) as _, x as _])
    } else {
        s.trim_start_matches("rgb(")
            .trim_end_matches(')')
            .split(',')
            .map(|x| x.trim().parse::<u8>())
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?
            .try_into()
            .ok()
    }
}

fn format_color([r, g, b]: [u8; 3]) -> String {
    format!("{} · rgb({r}, {g}, {b})", hex([r, g, b]))
}

fn lum(col: [u8; 3]) -> f32 {
    col.iter()
        .zip([0.2126, 0.7152, 0.0722])
        .map(|(x, w)| {
            let y = *x as f32 / 255.;
            w * if y <= 0.04045 {
                y / 12.92
            } else {
                ((y + 0.055) / 1.055).powf(2.4)
            }
        })
        .sum()
}

const URL_CHARS: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'~')
    .remove(b'_')
    .remove(b'!')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'\'');

fn transform(id: &str, s: &str, m: &str, n: f64, en: bool) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use rand::{Rng, rngs::OsRng, seq::SliceRandom};
    let mut lines: Vec<_> = s.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
    let value = || {
        s.trim()
            .replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    };
    Some(match id {
        "count" => format!(
            "{} {} · {} {} · {} {}",
            s.chars().count(),
            tr(en, "znaků", "characters"),
            s.split_whitespace().count(),
            tr(en, "slov", "words"),
            if s.is_empty() {
                0
            } else {
                1 + s.matches('\n').count()
            },
            tr(
                en,
                "řádků",
                if !s.is_empty() && !s.contains('\n') {
                    "line"
                } else {
                    "lines"
                }
            )
        ),
        "case" => match m {
            "ABC" => s.to_uppercase(),
            "abc" => s.to_lowercase(),
            _ => {
                let mut start = true;
                s.to_lowercase()
                    .chars()
                    .map(|c| {
                        let a = if start {
                            c.to_uppercase().collect::<String>()
                        } else {
                            c.to_string()
                        };
                        start = !c.is_alphanumeric();
                        a
                    })
                    .collect()
            }
        },
        "lines" => {
            if m == "Unique" {
                let mut seen = HashSet::new();
                lines.retain(|v| seen.insert(*v))
            } else if m == "Sort" {
                lines.sort()
            }
            lines.join("\n")
        }
        "json" => {
            let data = serde_json::from_str::<serde_json::Value>(s).ok()?;
            if m == "Minify" {
                data.to_string()
            } else {
                serde_json::to_string_pretty(&data).ok()?
            }
        }
        "b64" => {
            if m == "Decode" {
                String::from_utf8(STANDARD.decode(s.trim()).ok()?).ok()?
            } else {
                STANDARD.encode(s.as_bytes())
            }
        }
        "urlencode" => {
            if m == "Decode" {
                percent_encoding::percent_decode_str(s)
                    .decode_utf8()
                    .ok()?
                    .into_owned()
            } else {
                percent_encoding::utf8_percent_encode(s, URL_CHARS).to_string()
            }
        }
        "password" => {
            let dict = if m == "ABC123" {
                "abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789"
            } else {
                "abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789!@#$%&*-_+=?"
            };
            (0..n as usize)
                .map(|_| dict.as_bytes()[OsRng.gen_range(0..dict.len())] as char)
                .collect()
        }
        "uuid" => (0..n as usize)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        "color" => format_color(rgb(s)?),
        "epoch" => {
            let d = if let Ok(z) = s.parse::<i64>() {
                chrono::DateTime::from_timestamp_millis(if s.trim_start_matches('-').len() > 10 {
                    z
                } else {
                    z * 1000
                })?
            } else {
                chrono::DateTime::parse_from_rfc3339(s).ok()?.to_utc()
            };
            format!(
                "{} · {} s\n{}",
                d.with_timezone(&chrono::Local).format("%d.%m.%Y %T"),
                d.timestamp(),
                d.to_rfc3339()
            )
        }
        "units" => {
            let units = ["B", "KB", "MB", "GB", "TB"];
            let x = value()? * 1000_f64.powi(units.iter().position(|u| *u == m)? as i32);
            if x < 0. {
                return None;
            }
            units
                .iter()
                .enumerate()
                .map(|(i, u)| format!("{} {u}", x / 1000_f64.powi(i as i32)))
                .collect::<Vec<_>>()
                .join("\n")
        }
        "percent" => {
            let x = value()?;
            let y = x * n / 100.;
            format!(
                "{n} % → {y}\n{} → {}\n{} → {}",
                tr(en, "Po slevě", "Discounted"),
                x - y,
                tr(en, "Po zvýšení", "Increased"),
                x + y
            )
        }
        "draw" => {
            lines.shuffle(&mut OsRng);
            lines.truncate(n as usize);
            lines.join("\n")
        }
        _ => return None,
    })
}

fn human_error(en: bool, e: &str) -> String {
    match e {
        "Zrušeno" => tr(en, "Zrušeno", "Cancelled").into(),
        "fit-limit" => tr(
            en,
            "Na tak dlouhé video je limit příliš nízký. Zvyš počet MB.",
            "This video needs a higher size limit. Increase the MB value.",
        )
        .into(),
        "exists" => tr(en, "Cíl už existuje.", "The destination already exists.").into(),
        "missing" => tr(en, "Soubor neexistuje.", "The file does not exist.").into(),
        _ => match quant::document::explain(en, e) {
            Some(text) => text.into(),
            None if en => engine::english(e),
            None => e.into(),
        },
    }
}

fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000. && i < UNITS.len() - 1 {
        v /= 1000.;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn date_label(millis: u64) -> String {
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%d.%m.%Y %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Application state

#[derive(Default)]
struct FormState {
    started: bool,
    files: Vec<PathBuf>,
    input: String,
    mode: String,
    output: String,
    n: f64,
    quality: String,
    angle: i32,
    col: Option<[[u8; 3]; 2]>,
    copied: Option<Instant>,
    photo: Option<PhotoState>,
    preview_frame: Option<TextureHandle>,
}

struct PhotoState {
    pixels: image::RgbaImage,
    texture: TextureHandle,
    colors: Vec<[u8; 3]>,
    xy: (u32, u32),
}

#[derive(Default)]
struct Clock {
    since: Option<Instant>,
    elapsed: Duration,
    laps: Vec<String>,
    mins: u64,
}

#[derive(Default)]
struct DupState {
    folder: Option<PathBuf>,
    near: bool,
    scan: Option<workshop::Scan>,
    busy: bool,
    cancel: Arc<AtomicBool>,
    error: Option<String>,
}

enum Msg {
    Process(Vec<PathBuf>, String),
    Scan(Result<workshop::Scan>),
    DupTrash(std::result::Result<PathBuf, String>),
    LibTrash(std::result::Result<(), String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Tools,
    Library,
    Settings,
}

#[derive(Clone, Copy, PartialEq)]
enum Category {
    All,
    Online,
    Media,
    Images,
    Other,
    Favorites,
}

/// Online platform sub-tabs, in the same order as the Windows app.
const PLATFORMS: [(&str, &str); 8] = [
    ("yt", "YouTube"),
    ("tiktok", "TikTok"),
    ("twitch", "Twitch"),
    ("kick", "Kick"),
    ("instagram", "Instagram"),
    ("streamable", "Streamable"),
    ("dailymotion", "Dailymotion"),
    ("twitter", "X (Twitter)"),
];

fn platform_tint(key: &str) -> Color32 {
    match key {
        "yt" => Color32::from_rgb(255, 97, 103),
        "tiktok" => Color32::from_rgb(88, 230, 226),
        "twitch" => Color32::from_rgb(179, 135, 255),
        "kick" => Color32::from_rgb(111, 231, 76),
        "instagram" => Color32::from_rgb(255, 129, 178),
        "streamable" => Color32::from_rgb(73, 201, 245),
        "dailymotion" => Color32::from_rgb(122, 164, 255),
        _ => TEXT,
    }
}

fn load_photo(ctx: &Context, path: &Path) -> Result<PhotoState> {
    let mut data = engine::finder_pixels(path)?;
    if data.len() < 8 {
        return Err("Invalid image".into());
    }
    let dims = data.split_off(data.len() - 8);
    let w = u32::from_le_bytes(dims[..4].try_into().unwrap());
    let h = u32::from_le_bytes(dims[4..].try_into().unwrap());
    let pixels = image::RgbaImage::from_raw(w, h, data).ok_or("Pixels")?;
    let preview = image::imageops::thumbnail(
        &pixels,
        1200.min(w)
            .min((900u64 * w as u64 / h.max(1) as u64).max(1) as u32),
        900.min(h)
            .min((1200u64 * h as u64 / w.max(1) as u64).max(1) as u32),
    );
    let texture = ctx.load_texture(
        "finder-preview",
        ColorImage::from_rgba_unmultiplied(
            [preview.width() as _, preview.height() as _],
            preview.as_raw(),
        ),
        TextureOptions::LINEAR,
    );
    let mut hist = HashMap::<[u8; 3], (usize, [u8; 3])>::new();
    for p in preview.pixels().filter(|p| p[3] > 15) {
        let col = [p[0], p[1], p[2]];
        hist.entry(col.map(|v| v / 32)).or_insert((0, col)).0 += 1;
    }
    let mut colors: Vec<_> = hist.into_values().collect();
    colors.sort_by_key(|v| std::cmp::Reverse(v.0));
    Ok(PhotoState {
        texture,
        pixels,
        colors: colors.iter().take(12).map(|v| v.1).collect(),
        xy: (w / 2, h / 2),
    })
}

fn logo() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../tray.png"))
        .unwrap()
        .into_rgba8();
    egui::IconData {
        width: img.width(),
        height: img.height(),
        rgba: img.into_raw(),
    }
}

fn setup(ctx: &Context) {
    let mut style = egui::Style::default();
    let v = &mut style.visuals;
    *v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.interact_cursor = Some(CursorIcon::PointingHand);
    v.window_fill = PANEL;
    v.panel_fill = BG;
    v.extreme_bg_color = FIELD;
    v.faint_bg_color = FIELD;
    v.selection.bg_fill = Color32::from_rgb(31, 74, 55);
    v.selection.stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.inactive.weak_bg_fill = FIELD;
    v.widgets.inactive.bg_fill = FIELD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(41, 41, 46);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(74, 74, 84));
    v.widgets.active.weak_bg_fill = Color32::from_rgb(51, 51, 59);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(95, 95, 107));
    v.widgets.open.weak_bg_fill = Color32::from_rgb(37, 37, 43);
    v.widgets.open.bg_stroke = v.widgets.hovered.bg_stroke;
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = egui::CornerRadius::same(9);
        w.expansion = 0.;
    }
    // Slider rails and check boxes have to stand out from the panel.
    v.slider_trailing_fill = true;
    v.widgets.inactive.bg_fill = Color32::from_rgb(52, 52, 61);
    v.widgets.hovered.bg_fill = Color32::from_rgb(66, 66, 77);
    v.hyperlink_color = TEXT;
    style.text_styles.insert(
        egui::TextStyle::Body,
        FontId::proportional(14.),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::proportional(14.),
    );
    style.spacing.item_spacing = vec2(8., 8.);
    style.spacing.button_padding = vec2(10., 6.);
    style.spacing.interact_size.y = 32.;
    style.animation_time = 0.13;
    // Reserve a gutter for scroll bars so they never slide over tool rows,
    // result buttons or the Windows badge when hovered.
    let scroll = &mut style.spacing.scroll;
    scroll.floating = true;
    scroll.floating_allocated_width = 12.0;
    scroll.bar_width = 8.0;
    scroll.floating_width = 5.0;
    scroll.handle_min_length = 28.0;
    scroll.foreground_color = true;
    scroll.dormant_background_opacity = 0.0;
    scroll.active_background_opacity = 0.0;
    scroll.interact_background_opacity = 0.0;
    scroll.dormant_handle_opacity = 0.45;
    scroll.active_handle_opacity = 0.65;
    scroll.interact_handle_opacity = 1.0;
    ctx.set_style(style);
    fonts(ctx);
}

fn icons(ctx: &Context) -> HashMap<String, TextureHandle> {
    let mut raw: HashMap<String, String> =
        serde_json::from_str(include_str!("../ui/icons.json")).unwrap();
    raw.insert(
        "starred".into(),
        raw["favorites"].replace("<path ", r#"<path fill="currentColor" "#),
    );
    let mut map = HashMap::new();
    for (id, parts) in raw {
        let xml = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="#fff" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">{}</svg>"##,
            parts.replace("currentColor", "#fff")
        );
        let Ok(tree) = resvg::usvg::Tree::from_str(&xml, &Default::default()) else {
            continue;
        };
        let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(48, 48) else {
            continue;
        };
        resvg::render(&tree, Default::default(), &mut pixmap.as_mut());
        map.insert(
            id.clone(),
            ctx.load_texture(
                id,
                ColorImage::from_rgba_premultiplied([48, 48], pixmap.data()),
                TextureOptions::LINEAR,
            ),
        );
    }
    let img = image::load_from_memory(include_bytes!("../tray.png"))
        .unwrap()
        .into_rgba8();
    map.insert(
        "brand".into(),
        ctx.load_texture(
            "brand",
            ColorImage::from_rgba_unmultiplied([img.width() as _, img.height() as _], img.as_raw()),
            TextureOptions::LINEAR,
        ),
    );
    map
}

struct LinuxApp {
    items: Vec<Tool>,
    icons: HashMap<String, TextureHandle>,
    p: Prefs,
    last: Prefs,
    page: Page,
    selected: Option<usize>,
    selected_id: String,
    search: String,
    category: Category,
    form: FormState,
    clocks: [Clock; 2],
    busy: bool,
    cancel: Arc<AtomicBool>,
    tx: std::sync::mpsc::Sender<Msg>,
    rx: std::sync::mpsc::Receiver<Msg>,
    notice: String,
    paths: Vec<PathBuf>,
    deps: BTreeMap<&'static str, Vec<&'static str>>,
    lib: Vec<engine::Entry>,
    lib_loaded: bool,
    lib_busy: bool,
    dup: DupState,
    folder_edit: String,
    phone: phone::Panel,
    connect: connect::Panel,
    restore: restore::Panel,
    share: share::Panel,
    narration: narration::Panel,
    sorter: sorter::Panel,
    disk: disk::Panel,
    vision: vision::Panel,
    apps: apps::Panel,
    audio: audio::Panel,
    clicker: clicker::Panel,
    colour: colour::Panel,
    limiter: limiter::Panel,
    netcheck: quant::netcheck::Test,
    symbols: crate::symbols::Panel,
    hub: screen::Hub,
    shot: screen::Shot,
}

impl LinuxApp {
    fn new(cc: &eframe::CreationContext) -> Self {
        Self::create(&cc.egui_ctx)
    }

    fn create(ctx: &Context) -> Self {
        setup(ctx);
        let p = load_prefs();
        let items = catalog(p.en);
        let (tx, rx) = std::sync::mpsc::channel();
        let deps = engine::dependencies();
        let hub = screen::Hub::new(ctx, &p.screen, &p.folder, p.en);
        let mut colour = colour::Panel::default();
        colour.restore(&p.colour);
        Self {
            items,
            icons: icons(ctx),
            last: p.clone(),
            p,
            page: Page::Tools,
            selected: None,
            selected_id: String::new(),
            search: String::new(),
            category: Category::All,
            form: FormState::default(),
            clocks: Default::default(),
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            notice: String::new(),
            paths: Vec::new(),
            deps,
            lib: Vec::new(),
            lib_loaded: false,
            lib_busy: false,
            dup: DupState::default(),
            folder_edit: String::new(),
            phone: phone::Panel::default(),
            connect: connect::Panel::default(),
            restore: restore::Panel::default(),
            share: share::Panel::default(),
            narration: narration::Panel::default(),
            sorter: sorter::Panel::default(),
            disk: disk::Panel::default(),
            vision: vision::Panel::default(),
            apps: apps::Panel::default(),
            audio: audio::Panel::default(),
            clicker: clicker::Panel::default(),
            colour,
            limiter: limiter::Panel::default(),
            netcheck: Default::default(),
            symbols: Default::default(),
            hub,
            shot: screen::Shot::default(),
        }
    }

    fn set_language(&mut self, en: bool) {
        if self.p.en != en {
            self.p.en = en;
            self.reload_catalog();
        }
    }

    fn reload_catalog(&mut self) {
        self.items = catalog(self.p.en);
        self.deps = engine::dependencies();
        self.selected = self.items.iter().position(|t| t.id == self.selected_id);
    }

    fn select_tool(&mut self, i: usize) {
        let Some(t) = self.items.get(i).cloned() else {
            return;
        };
        if self.selected_id != t.id {
            self.vision.reset();
        }
        self.selected = Some(i);
        self.selected_id = t.id.clone();
        self.note_option(&t);
        self.form = FormState::default();
        self.paths.clear();
        self.notice.clear();
        self.page = Page::Tools;
    }

    fn note_option(&mut self, t: &Tool) {
        if !self.p.options.contains_key(&t.id) {
            self.p
                .options
                .insert(t.id.clone(), t.opt.clone().unwrap_or_default());
        }
    }

    fn refresh_library(&mut self) {
        self.lib = engine::library(&self.p.folder);
        self.lib_loaded = true;
    }

    fn start_job(&mut self, kind: String, option: String, sources: Vec<String>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.cancel.store(false, SeqCst);
        self.paths.clear();
        self.notice.clear();
        let tx = self.tx.clone();
        let cancel = self.cancel.clone();
        let output = self.p.folder.clone();
        let en = self.p.en;
        thread::spawn(move || {
            let mut paths = Vec::new();
            let mut error = String::new();
            for source in sources {
                if cancel.load(SeqCst) {
                    error = tr(en, "Zrušeno", "Cancelled").into();
                    break;
                }
                let result = if kind == "voicesplit" {
                    workshop::separate(
                        Path::new(&source),
                        &output,
                        &config_dir().join("Models"),
                        option == "three",
                        &cancel,
                    )
                } else {
                    engine::process_many(
                        Job {
                            kind: kind.clone(),
                            option: option.clone(),
                            source,
                        },
                        &output,
                        &cancel,
                    )
                };
                match result {
                    Ok(mut found) => paths.append(&mut found),
                    Err(e) => error = human_error(en, &e),
                }
            }
            let _ = tx.send(Msg::Process(paths, error));
        });
    }

    fn poll_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Process(paths, error) => {
                    self.busy = false;
                    self.paths = paths;
                    if !error.is_empty() {
                        self.notice = error;
                    } else if !self.paths.is_empty() {
                        self.notice = tr(self.p.en, "Hotovo", "Done").into();
                    }
                    self.lib_loaded = false;
                }
                Msg::Scan(result) => {
                    self.dup.busy = false;
                    match result {
                        Ok(scan) => {
                            self.dup.scan = Some(scan);
                            self.dup.error = None;
                        }
                        Err(e) => self.dup.error = Some(human_error(self.p.en, &e)),
                    }
                }
                Msg::DupTrash(result) => match result {
                    Ok(path) => {
                        if let Some(scan) = &mut self.dup.scan {
                            for (_, group) in &mut scan.groups {
                                group.retain(|p| p != &path);
                            }
                            scan.groups.retain(|(_, g)| !g.is_empty());
                        }
                        self.notice = tr(self.p.en, "Přesunuto do koše", "Moved to trash").into();
                    }
                    Err(e) => self.notice = human_error(self.p.en, &e),
                },
                Msg::LibTrash(result) => {
                    self.lib_busy = false;
                    match result {
                        Ok(()) => {
                            self.lib_loaded = false;
                            self.notice =
                                tr(self.p.en, "Přesunuto do koše", "Moved to trash").into();
                        }
                        Err(e) => self.notice = human_error(self.p.en, &e),
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Chrome

    fn navigation(&mut self, ctx: &Context) {
        let en = self.p.en;
        let narrow = ctx.screen_rect().width() < 760.;
        egui::SidePanel::left("navigation")
            // Tiling desktops often give the window half a screen or less.
            .exact_width(if narrow { 66. } else { 190. })
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(if narrow { 10 } else { 13 }, 16)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(if narrow { 0. } else { 8. });
                    if let Some(tex) = self.icons.get("brand") {
                        ui.add(egui::Image::new((tex.id(), vec2(28., 28.))));
                    }
                    if !narrow {
                        ui.label(bold("QUANT", 21.));
                    }
                });
                ui.add_space(14.);
                ui.spacing_mut().item_spacing.y = 5.;
                let tools = self.page == Page::Tools;
                let favorites = self.category == Category::Favorites;
                if self.nav(ui, "tools", tr(en, "Nástroje", "Tools"), tools && !favorites) {
                    self.browse(if favorites { Category::All } else { self.category });
                }
                if self.nav(ui, "favorites", tr(en, "Oblíbené", "Favorites"), tools && favorites) {
                    self.browse(Category::Favorites);
                }
                if self.nav(
                    ui,
                    "library",
                    tr(en, "Knihovna", "Library"),
                    self.page == Page::Library,
                ) {
                    self.page = Page::Library;
                    self.refresh_library();
                }
                if self.nav(ui, "folder", tr(en, "Výstup", "Output"), false) {
                    let _ = fs::create_dir_all(&self.p.folder);
                    if let Err(e) = system::explore(&self.p.folder, false) {
                        self.notice = human_error(en, &e);
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    if self.nav(ui, "language", if en { "Čeština" } else { "English" }, false) {
                        self.set_language(!en);
                    }
                    if self.nav(
                        ui,
                        "settings",
                        tr(en, "Nastavení", "Settings"),
                        self.page == Page::Settings,
                    ) {
                        self.page = Page::Settings;
                        self.folder_edit = self.p.folder.to_string_lossy().into_owned();
                    }
                    let (recording, clips) = self.hub.running();
                    for (on, id, label, tint) in [
                        (clips, "clipping", tr(en, "Klipy běží", "Clips on"), ACCENT),
                        (recording, "capture", tr(en, "Nahrává se", "Recording"), RED),
                    ] {
                        if on && self.status(ui, label, tint) {
                            self.open(id);
                        }
                    }
                });
            });
    }

    fn nav(&self, ui: &mut Ui, icon: &str, label: &str, active: bool) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.), Sense::click());
        let hover = ui.ctx().animate_bool(resp.id, resp.hovered());
        let (fill, col) = if active {
            (TEXT, BG)
        } else {
            (PANEL.lerp_to_gamma(LINE, hover), MUTED.lerp_to_gamma(TEXT, hover))
        };
        ui.painter().rect_filled(rect, 9, fill);
        self.icon(ui, icon, rect.left_center() + vec2(23., 0.), 18., col);
        if rect.width() < 60. {
            return resp.on_hover_text(label).clicked();
        }
        ui.painter().text(
            rect.left_center() + vec2(44., 0.),
            Align2::LEFT_CENTER,
            label,
            if active {
                FontId::new(14., egui::FontFamily::Name("bold".into()))
            } else {
                FontId::proportional(14.)
            },
            col,
        );
        resp.clicked()
    }

    fn status(&self, ui: &mut Ui, label: &str, tint: Color32) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.), Sense::click());
        let p = ui.painter();
        p.rect_filled(rect, 8, PANEL.lerp_to_gamma(tint, 0.15));
        p.circle_filled(rect.left_center() + vec2(23., 0.), 3.5, tint);
        if rect.width() < 60. {
            return resp.on_hover_text(label).clicked();
        }
        p.text(
            rect.left_center() + vec2(44., 0.),
            Align2::LEFT_CENTER,
            label,
            FontId::new(13., egui::FontFamily::Name("bold".into())),
            tint,
        );
        resp.clicked()
    }

    /// Shows the tool grid.
    fn browse(&mut self, category: Category) {
        self.category = category;
        self.page = Page::Tools;
        self.close_tool();
    }

    fn close_tool(&mut self) {
        self.selected = None;
        self.selected_id.clear();
        self.vision.reset();
        self.notice.clear();
    }

    fn open(&mut self, id: &str) {
        if let Some(i) = self.items.iter().position(|t| t.id == id) {
            self.select_tool(i);
        }
    }

    fn tool_grid(&mut self, ui: &mut Ui) {
        let en = self.p.en;
        ui.horizontal(|ui| {
            ui.label(bold(
                if self.category == Category::Favorites {
                    tr(en, "Oblíbené", "Favorites")
                } else {
                    tr(en, "Nástroje", "Tools")
                },
                24.,
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let search = ui.add(
                    TextEdit::singleline(&mut self.search)
                        .hint_text(tr(en, "Hledat… (Ctrl K)", "Search… (Ctrl K)"))
                        .margin(Margin::symmetric(12, 8))
                        .desired_width(230.),
                );
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)) {
                    search.request_focus();
                }
            });
        });
        ui.add_space(6.);
        let searching = !self.search.trim().is_empty();
        if self.category != Category::Favorites && !searching {
            self.category_tabs(ui, en);
            if self.category == Category::Online {
                self.platform_tabs(ui);
            }
            ui.add_space(4.);
        }
        if !self.notice.is_empty() {
            ui.colored_label(RED, &self.notice);
        }
        let mut shown: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                let t = &self.items[i];
                if searching {
                    // Search covers every category, not only the open tab.
                    (self.category != Category::Favorites || self.category_matches(t))
                        && matches_query(t, &self.search)
                } else {
                    self.grid_visible(t)
                }
            })
            .collect();
        shown.sort_by_key(|&i| rank(&self.items[i].id));
        if shown.is_empty() {
            ui.add_space(70.);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(if searching {
                        tr(en, "Nic takového tu není.", "No tool matches that.")
                    } else {
                        tr(
                            en,
                            "Hvězdičkou u nástroje si ho uložíš sem.",
                            "Star a tool to keep it here.",
                        )
                    })
                    .size(15.)
                    .color(MUTED),
                );
            });
            return;
        }
        let mut chosen = None;
        ScrollArea::vertical()
            .id_salt("tool-grid")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let gap = 8.;
                let width = ui.available_width();
                let columns = ((width / 310.) as usize).clamp(1, 4);
                let w = (width - gap * (columns - 1) as f32) / columns as f32;
                for row in shown.chunks(columns) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &i in row {
                            if self.card(ui, i, w) {
                                chosen = Some(i);
                            }
                        }
                    });
                }
            });
        if let Some(i) = chosen {
            self.select_tool(i);
        }
    }

    fn category_tabs(&mut self, ui: &mut Ui, en: bool) {
        let tabs = [
            (Category::All, "Vše", "All"),
            (Category::Online, "Online", "Online"),
            (Category::Media, "Média", "Media"),
            (Category::Images, "Obrázky", "Images"),
            (Category::Other, "Další", "Other"),
        ];
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.), Sense::hover());
        ui.painter().rect_filled(rect, 10, FIELD);
        let inner = rect.shrink(4.);
        let w = inner.width() / tabs.len() as f32;
        let active = tabs.iter().position(|t| t.0 == self.category).unwrap_or(0);
        // The white pill slides to the chosen tab.
        let slide = ui
            .ctx()
            .animate_value_with_time(ui.id().with("tab"), active as f32, 0.16);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(inner.min + vec2(slide * w, 0.), vec2(w, inner.height())),
            8,
            TEXT,
        );
        for (i, (category, cs, es)) in tabs.into_iter().enumerate() {
            let tab = egui::Rect::from_min_size(
                inner.min + vec2(i as f32 * w, 0.),
                vec2(w, inner.height()),
            );
            let resp = ui.interact(tab, ui.id().with(("tab", i)), Sense::click());
            let col = if i == active {
                BG
            } else if resp.hovered() {
                TEXT
            } else {
                MUTED
            };
            ui.painter().text(
                tab.center(),
                Align2::CENTER_CENTER,
                tr(en, cs, es),
                FontId::new(14., egui::FontFamily::Name("bold".into())),
                col,
            );
            if resp.clicked() {
                self.category = category;
            }
        }
    }

    fn category_matches(&self, t: &Tool) -> bool {
        match self.category {
            Category::All => true,
            Category::Media => t.category == "media",
            Category::Online => t.category == "online",
            Category::Images => t.category == "images",
            Category::Other => t.category == "other",
            Category::Favorites => self.p.favs.contains(&t.id),
        }
    }

    fn grid_visible(&self, t: &Tool) -> bool {
        if !self.category_matches(t) {
            return false;
        }
        if self.category == Category::Online {
            let group = self.p.group.min(PLATFORMS.len() - 1);
            return t.id.starts_with(PLATFORMS[group].0);
        }
        true
    }

    fn platform_tabs(&mut self, ui: &mut Ui) {
        if self.p.group >= PLATFORMS.len() {
            self.p.group = 0;
        }
        let selected = self.p.group;
        let icons = &self.icons;
        let gap = 6.;
        let w = (ui.available_width() - gap * 3.) / 4.;
        let mut chosen = None;
        for (row, pair) in PLATFORMS.chunks(4).enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (col, &(key, name)) in pair.iter().enumerate() {
                    let idx = row * 4 + col;
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.), Sense::click());
                    let tint = platform_tint(key);
                    let active = selected == idx;
                    let hover = resp.hovered();
                    let bg = if active {
                        PANEL.lerp_to_gamma(tint, 0.16)
                    } else if hover {
                        PANEL.lerp_to_gamma(tint, 0.08)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let border = if active {
                        tint
                    } else if hover {
                        LINE.lerp_to_gamma(tint, 0.5)
                    } else {
                        LINE
                    };
                    let p = ui.painter();
                    p.rect(
                        rect,
                        7,
                        bg,
                        Stroke::new(1.0_f32, border),
                        StrokeKind::Inside,
                    );
                    let key_icon = format!("{key}video");
                    if let Some(tex) = icons.get(&key_icon) {
                        p.image(
                            tex.id(),
                            egui::Rect::from_center_size(
                                rect.left_center() + vec2(19., 0.),
                                Vec2::splat(16.),
                            ),
                            egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                            tint,
                        );
                    }
                    p.text(
                        rect.left_center() + vec2(32., 0.),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.),
                        if active { tint } else { TEXT },
                    );
                    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        chosen = Some(idx);
                    }
                }
            });
        }
        if let Some(i) = chosen {
            self.p.group = i;
        }
    }

    /// One tool in the grid. Returns true when it was opened.
    fn card(&mut self, ui: &mut Ui, i: usize, w: f32) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 68.), Sense::click());
        if !ui.is_rect_visible(rect) {
            return false;
        }
        let t = &self.items[i];
        let online = PLATFORMS.iter().find(|p| t.id.starts_with(p.0));
        let tint = match online {
            Some((key, _)) if t.category == "online" => platform_tint(key),
            _ => group_tint(&t.group),
        };
        let star = egui::Rect::from_center_size(rect.right_center() - vec2(23., 0.), Vec2::splat(30.));
        let star_resp = ui.interact(star, resp.id.with("star"), Sense::click());
        let hot = ui
            .ctx()
            .animate_bool(resp.id, resp.hovered() || star_resp.hovered());
        let p = ui.painter();
        p.rect(
            rect,
            11,
            PANEL.lerp_to_gamma(tint, 0.07 * hot),
            Stroke::new(1.0_f32, LINE.lerp_to_gamma(tint, 0.6 * hot)),
            StrokeKind::Inside,
        );
        let tile = egui::Rect::from_center_size(rect.left_center() + vec2(30., 0.), Vec2::splat(36.));
        p.rect_filled(tile, 9, PANEL.lerp_to_gamma(tint, 0.16 + 0.1 * hot));
        self.icon(ui, &t.id, tile.center(), 21. + 2. * hot, tint);
        let left = rect.left_center() + vec2(60., 0.);
        let width = star.left() - 2. - left.x;
        let title = FontId::new(15., egui::FontFamily::Name("bold".into()));
        line(ui, left - vec2(0., 10.), width, &t.title, title, TEXT);
        line(ui, left + vec2(0., 11.), width, &t.sub, FontId::proportional(13.), MUTED);
        let fav = self.p.favs.contains(&t.id);
        self.icon(
            ui,
            if fav { "starred" } else { "favorites" },
            star.center(),
            17.,
            if fav || star_resp.hovered() { tint } else { MUTED },
        );
        let id = t.id.clone();
        if star_resp.clicked() {
            self.toggle_favorite(&id);
        }
        resp.clicked()
    }

    fn toggle_favorite(&mut self, id: &str) {
        if !self.p.favs.remove(id) {
            self.p.favs.insert(id.to_owned());
        }
    }

    fn icon(&self, ui: &Ui, key: &str, pos: egui::Pos2, d: f32, col: Color32) {
        if let Some(tex) = self.icons.get(key) {
            ui.painter().image(
                tex.id(),
                egui::Rect::from_center_size(pos, Vec2::splat(d)),
                egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                col,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Tool screen

    fn tool_screen(&mut self, ui: &mut Ui) {
        let en = self.p.en;
        let Some(i) = self.selected else {
            self.tool_grid(ui);
            return;
        };
        let Some(t) = self.items.get(i).cloned() else {
            self.selected = None;
            return;
        };
        let ok = supported(&t);
        let tint = match PLATFORMS.iter().find(|p| t.id.starts_with(p.0)) {
            Some((key, _)) if t.category == "online" => platform_tint(key),
            _ => group_tint(&t.group),
        };
        let mut back = ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Extra1));
        ui.horizontal(|ui| {
            let (r, resp) = ui.allocate_exact_size(Vec2::splat(40.), Sense::click());
            let fill = if resp.hovered() { LINE } else { FIELD };
            ui.painter().rect_filled(r, 10, fill);
            self.icon(ui, "back", r.center(), 18., TEXT);
            back |= resp.on_hover_text(tr(en, "Zpět", "Back")).clicked();
            let (r, _) = ui.allocate_exact_size(Vec2::splat(40.), Sense::hover());
            ui.painter()
                .rect_filled(r, 10, BG.lerp_to_gamma(tint, 0.18));
            self.icon(ui, &t.id, r.center(), 23., tint);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.;
                ui.label(bold(&t.title, 19.));
                ui.label(RichText::new(&t.sub).size(13.).color(MUTED));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let fav = self.p.favs.contains(&t.id);
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(36.), Sense::click());
                let icon = if fav { "starred" } else { "favorites" };
                let col = if fav || resp.hovered() { tint } else { MUTED };
                self.icon(ui, icon, r.center(), 20., col);
                if resp
                    .on_hover_text(tr(en, "Oblíbené", "Favorite"))
                    .clicked()
                {
                    self.toggle_favorite(&t.id);
                }
            });
        });
        if back {
            self.close_tool();
            return;
        }
        if !self.notice.is_empty() {
            ui.add_space(4.);
            let color = if self.paths.is_empty() { RED } else { ACCENT };
            ui.colored_label(color, &self.notice);
        }
        if !ok {
            ui.add_space(10.);
            ui.colored_label(RED, tr(
                    en,
                    if cfg!(target_os = "macos") {
                        "Tento nástroj zatím není na macOS dostupný."
                    } else {
                        "Tento nástroj zatím není v linuxové verzi dostupný."
                    },
                    if cfg!(target_os = "macos") {
                        "This tool is not available on macOS yet."
                    } else {
                        "This tool is not available in the Linux build yet."
                    },
                ));
            return;
        }
        if let Some(missing) = self.deps.get(t.id.as_str()).filter(|v| !v.is_empty()) {
            ui.add_space(4.);
            ui.colored_label(
                RED,
                format!("{} {}", tr(en, "Chybí:", "Missing:"), missing.join(", ")),
            );
        }
        ui.add_space(8.);
        Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .corner_radius(14)
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                self.tool_body(ui, &t);
            });
        self.results(ui);
    }

    fn tool_body(&mut self, ui: &mut Ui, t: &Tool) {
        let en = self.p.en;
        match t.kind.as_str() {
            "file" => self.file_tool(ui, t),
            "url" => self.url_tool(ui, t),
            "text" => self.text_tool(ui, t),
            "quick" => {
                if t.id == "watch" || t.id == "countdown" {
                    let n = usize::from(t.id == "countdown");
                    clock_ui(ui, &mut self.clocks[n], n == 1, en);
                } else {
                    self.quick_ui(ui, &t.id);
                }
            }
            "studio" => {
                let f = &mut self.form;
                studio_ui(ui, &t.id, f, en);
            }
            "finder" => self.finder_tool(ui, t),
            "duplicate" => self.duplicate_tool(ui),
            "phone" => {
                let folder = self.p.folder.join("Phone");
                self.phone
                    .ui(ui, en, &folder, &mut self.p.phone_ip, &mut self.notice);
            }
            "share" => self.share.ui(ui, en, &mut self.notice),
            "capture" | "clipping" => {
                self.hub
                    .ui(ui, en, t.kind == "clipping", &mut self.p.screen);
            }
            "screenshot" => {
                self.shot
                    .ui(ui, en, &self.p.folder, &mut self.hub, &mut self.p.screen);
            }
            "mixer" => self.audio.mixer(ui, en),
            "microphone" => self.audio.microphone(ui, en, &mut self.p.audio),
            "voice" => self.audio.voice(ui, en, &mut self.p.audio),
            "clicker" => self.clicker.ui(ui, en, &mut self.p.clicker),
            "symbols" => crate::symbols::ui(ui, en, &mut self.symbols),
            "cover" => {
                ui.colored_label(
                    MUTED,
                    tr(
                        en,
                        "Krytí obrazovky používá rozhraní Windows. V Linuxu není dostupné.",
                        "The screen cover uses a Windows API and is not available on Linux.",
                    ),
                );
            }
            "display" => self.colour.ui(ui, en, &mut self.p.colour),
            "uninstall" => self.apps.ui(ui, en),
            "limiter" => self.limiter.ui(ui, en, &mut self.p.limiter),
            "netcheck" => self.netcheck.ui(ui, en, ACCENT, |ui, label| {
                let text = RichText::new(label).color(BG).family(bold_family());
                ui.add(Button::new(text).fill(ACCENT)).clicked()
            }),
            "wificam" | "clipboard" | "wifimic" | "touchpad" | "second" | "speaker" => {
                self.connect.ui(ui, en, &t.kind, &mut self.p.mobile);
            }
            "restore" => self.restore.ui(ui, en, &self.p.folder),
            "narration" => {
                // Never open a real microphone in headless UI tests.
                self.narration
                    .ui(ui, en, &mut self.p.narration, &self.p.folder, !cfg!(test));
            }
            "sorter" => {
                self.sorter.ui(ui, en, &mut self.p.sorter);
            }
            "disk" => self.disk.ui(ui, en),
            "ocr" | "translate" => {
                self.vision
                    .ui(ui, en, &self.p.folder, t.kind == "translate");
            }
            _ => {}
        }
    }

    fn results(&mut self, ui: &mut Ui) {
        if self.paths.is_empty() {
            return;
        }
        let en = self.p.en;
        ui.add_space(8.);
        ui.colored_label(
            ACCENT,
            tr(
                en,
                "Výsledek · kliknutím zobrazíš ve složce",
                "Result · click to show in folder",
            ),
        );
        let paths = self.paths.clone();
        for p in paths {
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if ui.horizontal(|ui| ui
                .add(
                    Button::new(RichText::new(format!("✓  {name}")).color(TEXT).size(14.))
                        .frame(true)
                        .min_size(vec2(ui.available_width(), 40.)),
                )).inner
                .on_hover_text(p.to_string_lossy())
                .clicked()
                && let Err(e) = system::explore(&p, true)
            {
                self.notice = human_error(en, &e);
            }
        }
    }

    fn option_combo(ui: &mut Ui, t: &Tool, v: &mut String) {
        if v.is_empty() {
            *v = t.opt.clone().unwrap_or_default();
        }
        let Some(opts) = &t.options else {
            return;
        };
        let mut list: Vec<(String, String)> = opts
            .iter()
            .map(|(k, label)| (k.clone(), label.clone()))
            .collect();
        if list.iter().all(|(k, _)| k.parse::<u32>().is_ok()) {
            list.sort_by_key(|(k, _)| k.parse::<u32>().unwrap_or(0));
        }
        if !list.iter().any(|(k, _)| k == v) {
            *v = t.opt.clone().unwrap_or_else(|| list[0].0.clone());
        }
        if let Some(label) = &t.label
            && !label.is_empty()
        {
            ui.label(RichText::new(label).size(14.).strong());
        }
        let selected = list
            .iter()
            .find(|(k, _)| k == v)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| v.clone());
        ComboBox::from_id_salt((&t.id, "option"))
            .width(220.)
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for (key, label) in &list {
                    ui.selectable_value(v, key.clone(), label);
                }
            });
    }

    fn option_number(ui: &mut Ui, t: &Tool, v: &mut String) {
        let Some(range) = &t.number else { return };
        let min = range.first().copied().unwrap_or(0.);
        let max = range.get(1).copied().unwrap_or(1000.);
        let step = range.get(2).copied().unwrap_or(1.);
        if let Some(label) = &t.label
            && !label.is_empty()
        {
            ui.label(RichText::new(label).size(14.).strong());
        }
        let mut n = v.parse::<f64>().unwrap_or(min);
        let resp = ui.add(
            DragValue::new(&mut n)
                .range(min..=max)
                .speed(step.max(0.01))
                .max_decimals(if step < 0.1 {
                    2
                } else if step < 1. {
                    1
                } else {
                    0
                }),
        );
        if resp.changed() || v.is_empty() {
            if step >= 1. {
                *v = format!("{}", n.round() as i64);
            } else {
                *v = format!("{n}");
            }
        }
    }

    fn hint(ui: &mut Ui, t: &Tool) {
        if let Some(hint) = &t.hint {
            ui.add_space(4.);
            ui.label(RichText::new(hint).size(12.).color(MUTED));
        }
    }

    fn busy_row(&mut self, ui: &mut Ui, en: bool, online: bool) {
        if !self.busy {
            return;
        }
        ui.add_space(8.);
        ui.horizontal(|ui| {
            ui.spinner();
            let mut label = tr(en, "Zpracovávám…", "Processing…").to_owned();
            if online && let Some(p) = engine::download_percent() {
                label = format!("{label} {p} %");
            }
            ui.label(RichText::new(label).color(MUTED));
            if ui.button(tr(en, "Zrušit", "Cancel")).clicked() {
                self.cancel.store(true, SeqCst);
            }
        });
    }

    fn file_tool(&mut self, ui: &mut Ui, t: &Tool) {
        let en = self.p.en;
        let multi = matches!(t.id.as_str(), "mega" | "paper");
        let mut dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|x| x.path.clone())
                .collect()
        });
        if multi && !self.form.files.is_empty() && !dropped.is_empty() {
            dropped.extend(self.form.files.clone());
        }
        if !dropped.is_empty() {
            if !multi {
                dropped.truncate(1);
            }
            self.form.files = dropped;
            self.form.preview_frame = None;
            self.paths.clear();
            self.notice.clear();
        }
        if let Some(first) = self.form.files.first().cloned() {
            ui.horizontal(|ui| {
                let name = if multi {
                    format!(
                        "{} · {}",
                        self.form.files.len(),
                        first.file_name().unwrap_or_default().to_string_lossy()
                    )
                } else {
                    first
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                };
                ui.label(RichText::new(name).strong().color(TEXT));
                if ui.button(tr(en, "Vyměnit", "Replace")).clicked() {
                    self.pick_files(t, ui.ctx());
                }
                if ui
                    .button("×")
                    .on_hover_text(tr(en, "Odebrat", "Remove"))
                    .clicked()
                {
                    self.form.files.clear();
                    self.form.preview_frame = None;
                    self.paths.clear();
                    self.notice.clear();
                }
            });
        } else {
            let (rect, resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), 128.), Sense::click());
            let hover = resp.hovered();
            ui.painter().rect(
                rect,
                11,
                if hover {
                    Color32::from_rgb(29, 34, 34)
                } else {
                    FIELD
                },
                Stroke::new(1.0_f32, if hover { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            self.icon(ui, "upload", rect.center() - vec2(0., 24.), 30., TEXT);
            ui.painter().text(
                rect.center() + vec2(0., 10.),
                Align2::CENTER_CENTER,
                if multi {
                    tr(en, "Vybrat nebo přetáhnout soubory", "Select or drop files")
                } else {
                    tr(en, "Vybrat nebo přetáhnout soubor", "Select or drop a file")
                },
                FontId::proportional(16.),
                TEXT,
            );
            ui.painter().text(
                rect.center() + vec2(0., 32.),
                Align2::CENTER_CENTER,
                t.formats.as_deref().unwrap_or("PNG, JPG, WebP, BMP, GIF"),
                FontId::proportional(12.),
                MUTED,
            );
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                self.pick_files(t, ui.ctx());
            }
        }

        let mut option = self
            .p
            .options
            .get(&t.id)
            .cloned()
            .unwrap_or_else(|| t.opt.clone().unwrap_or_default());
        if t.id == "paper" {
            let ext = self.form.files.first().and_then(|p| p.extension());
            let ext = ext.unwrap_or_default().to_string_lossy().to_lowercase();
            let options = quant::document::options(&ext, en);
            if !options.iter().any(|(key, _)| *key == option) {
                option = options[0].0.clone();
            }
            let name = options.iter().find(|(key, _)| *key == option).map(|(_, name)| name.as_str());
            ui.label(RichText::new(tr(en, "Akce", "Action")).size(14.).strong());
            ComboBox::from_id_salt("paper")
                .width(220.)
                .selected_text(name.unwrap_or_default())
                .show_ui(ui, |ui| {
                    for (key, name) in &options {
                        ui.selectable_value(&mut option, key.clone(), name);
                    }
                });
        } else if multi {
            let ext = self
                .form
                .files
                .first()
                .and_then(|p| p.extension())
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let fmts = mega_formats(&ext);
            if !fmts.split_whitespace().any(|f| f == option) {
                option = fmts.split_whitespace().next().unwrap_or("mp4").to_owned();
            }
            ui.label(RichText::new(tr(en, "Formát", "Format")).size(14.).strong());
            ComboBox::from_id_salt("mega-format")
                .width(220.)
                .selected_text(option.clone())
                .show_ui(ui, |ui| {
                    for f in fmts.split_whitespace() {
                        ui.selectable_value(&mut option, f.to_owned(), f);
                    }
                });
            if self.form.quality.is_empty() {
                self.form.quality = "normal".into();
            }
            ui.label(
                RichText::new(tr(en, "Kvalita", "Quality"))
                    .size(14.)
                    .strong(),
            );
            ComboBox::from_id_salt("mega-quality")
                .width(220.)
                .selected_text(match self.form.quality.as_str() {
                    "small" => tr(en, "Malý soubor", "Small file"),
                    "high" => tr(en, "Vysoká", "High"),
                    _ => tr(en, "Běžná", "Normal"),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.form.quality,
                        "normal".into(),
                        tr(en, "Běžná", "Normal"),
                    );
                    ui.selectable_value(
                        &mut self.form.quality,
                        "small".into(),
                        tr(en, "Malý soubor", "Small file"),
                    );
                    ui.selectable_value(
                        &mut self.form.quality,
                        "high".into(),
                        tr(en, "Vysoká", "High"),
                    );
                });
        } else if t.options.is_some() {
            Self::option_combo(ui, t, &mut option);
        } else if t.number.is_some() {
            Self::option_number(ui, t, &mut option);
        }
        self.p.options.insert(t.id.clone(), option.clone());
        Self::hint(ui, t);
        ui.add_space(10.);
        let ready = !self.busy && !self.form.files.is_empty();
        let action = t.action.as_deref().unwrap_or(tr(en, "Převést", "Convert"));
        if ui.horizontal(|ui| ui
            .add_enabled(ready, Button::new(RichText::new(action).color(BG).family(bold_family())).fill(ACCENT))).inner
            .clicked()
        {
            let sources: Vec<String> = self
                .form
                .files
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            let option = if t.id == "mega" {
                format!("{}:{}", option, self.form.quality)
            } else {
                option.clone()
            };
            self.start_job(t.id.clone(), option, sources);
        }
        self.busy_row(ui, en, false);
    }

    fn pick_files(&mut self, t: &Tool, _ctx: &Context) {
        let dialog = rfd::FileDialog::new();
        let files = if matches!(t.id.as_str(), "mega" | "paper") {
            dialog.pick_files().unwrap_or_default()
        } else {
            dialog.pick_file().into_iter().collect()
        };
        if !files.is_empty() {
            self.form.files = files;
            self.form.preview_frame = None;
            self.paths.clear();
            self.notice.clear();
        }
    }

    fn url_tool(&mut self, ui: &mut Ui, t: &Tool) {
        let en = self.p.en;
        let row = ui.horizontal(|ui| {
            let clear = if self.form.input.trim().is_empty() {
                tr(en, "Vložit", "Paste")
            } else {
                tr(en, "Smazat", "Clear")
            };
            ui.add(
                TextEdit::singleline(&mut self.form.input)
                    .hint_text(t.placeholder.as_deref().unwrap_or(tr(
                        en,
                        "Vlož odkaz na video…",
                        "Paste a video link…",
                    )))
                    .margin(Margin::symmetric(10, 10))
                    .desired_width(ui.available_width() - 86.),
            );
            if ui.button(clear).clicked() {
                if self.form.input.trim().is_empty() {
                    if let Ok(mut cb) = arboard::Clipboard::new()
                        && let Ok(text) = cb.get_text()
                    {
                        self.form.input = text;
                    }
                } else {
                    self.form.input.clear();
                }
                self.paths.clear();
                self.notice.clear();
            }
        });
        let _ = row;
        let invalid = !self.form.input.trim().is_empty()
            && engine::media_url(&Job {
                kind: t.id.clone(),
                option: String::new(),
                source: self.form.input.clone(),
            })
            .is_err();
        let mut option = self
            .p
            .options
            .get(&t.id)
            .cloned()
            .unwrap_or_else(|| t.opt.clone().unwrap_or_default());
        if t.options.is_some() {
            Self::option_combo(ui, t, &mut option);
        }
        self.p.options.insert(t.id.clone(), option.clone());
        Self::hint(ui, t);
        if invalid {
            ui.colored_label(
                RED,
                tr(
                    en,
                    "Zkontroluj odkaz a vybranou službu.",
                    "Check the link and selected platform.",
                ),
            );
        }
        ui.add_space(10.);
        let ready = !self.busy && !self.form.input.trim().is_empty() && !invalid;
        let action = t
            .action
            .as_deref()
            .unwrap_or(tr(en, "Stáhnout", "Download"));
        if ui.horizontal(|ui| ui
            .add_enabled(ready, Button::new(RichText::new(action).color(BG).family(bold_family())).fill(ACCENT))).inner
            .clicked()
        {
            let source = self.form.input.trim().to_owned();
            self.start_job(t.id.clone(), option, vec![source]);
        }
        self.busy_row(ui, en, true);
    }

    fn text_tool(&mut self, ui: &mut Ui, t: &Tool) {
        let en = self.p.en;
        ui.add(
            TextEdit::multiline(&mut self.form.input)
                .hint_text(tr(en, "Text nebo odkaz", "Text or URL"))
                .desired_rows(4)
                .margin(Margin::symmetric(8, 6))
                .desired_width(f32::INFINITY),
        );
        Self::hint(ui, t);
        ui.add_space(10.);
        let ready = !self.busy && !self.form.input.trim().is_empty();
        let action = t.action.as_deref().unwrap_or(tr(en, "Vytvořit", "Create"));
        if ui.horizontal(|ui| ui
            .add_enabled(ready, Button::new(RichText::new(action).color(BG).family(bold_family())).fill(ACCENT))).inner
            .clicked()
        {
            self.start_job(t.id.clone(), String::new(), vec![self.form.input.clone()]);
        }
        self.busy_row(ui, en, false);
    }

    fn quick_ui(&mut self, ui: &mut Ui, id: &str) {
        let en = self.p.en;
        let f = &mut self.form;
        if !f.started {
            f.started = true;
            f.n = match id {
                "password" => 20.,
                "percent" => 10.,
                _ => 1.,
            };
            f.input = match id {
                "epoch" => chrono::Utc::now().timestamp().to_string(),
                "percent" => "200".into(),
                "color" => "#88CCFF".into(),
                "units" => "1024".into(),
                _ => String::new(),
            };
        }
        let generate = matches!(id, "password" | "uuid" | "draw");
        let modes = match id {
            "case" => "ABC abc Abc",
            "json" => "Pretty Minify",
            "lines" => "Unique Trim Sort",
            "units" => "MB B KB GB TB",
            "b64" | "urlencode" => "Encode Decode",
            "password" => "ABC123! ABC123",
            _ => "",
        };
        let mut edited = false;
        if !modes.is_empty() {
            let options: Vec<(String, String)> = modes
                .split_whitespace()
                .map(|key| {
                    let label = match key {
                        "Pretty" => tr(en, "Odsadit", "Format"),
                        "Minify" => tr(en, "Zhustit", "Minify"),
                        "Unique" => tr(en, "Bez duplicit", "Unique"),
                        "Trim" => tr(en, "Oříznout", "Trim"),
                        "Sort" => tr(en, "Seřadit", "Sort"),
                        "Encode" => tr(en, "Zakódovat", "Encode"),
                        "Decode" => tr(en, "Dekódovat", "Decode"),
                        "ABC123!" => tr(en, "Se symboly", "With symbols"),
                        "ABC123" => tr(en, "Bez symbolů", "No symbols"),
                        _ => key,
                    };
                    (key.to_owned(), label.to_owned())
                })
                .collect();
            if f.mode.is_empty() {
                f.mode = options[0].0.clone();
            }
            let before = f.mode.clone();
            let selected = options
                .iter()
                .find(|(k, _)| k == &f.mode)
                .map(|(_, l)| l.clone())
                .unwrap_or_else(|| f.mode.clone());
            ComboBox::from_id_salt((id, "mode"))
                .width(220.)
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for (key, label) in &options {
                        ui.selectable_value(&mut f.mode, key.clone(), label);
                    }
                });
            edited = before != f.mode;
        }
        if !matches!(id, "password" | "uuid") {
            let hint = match id {
                "draw" => tr(
                    en,
                    "Každou možnost dej na nový řádek",
                    "Enter one choice per line",
                ),
                "json" => tr(en, "Vlož JSON…", "Paste JSON…"),
                "color" => "#88CCFF / rgb(136, 204, 255)",
                "percent" => tr(en, "Výchozí hodnota", "Base value"),
                "epoch" => tr(
                    en,
                    "Unixový čas nebo ISO 8601",
                    "Unix timestamp or ISO 8601",
                ),
                "units" => tr(en, "Velikost dat", "Data size"),
                _ => tr(en, "Sem vlož text…", "Paste text here…"),
            };
            let single = matches!(id, "color" | "percent" | "epoch" | "units");
            if single {
                edited |= ui
                    .add(
                        TextEdit::singleline(&mut f.input)
                            .hint_text(hint)
                            .margin(Margin::symmetric(8, 6))
                            .desired_width(f32::INFINITY),
                    )
                    .changed();
            } else {
                ScrollArea::vertical()
                    .id_salt("quick-input")
                    .max_height(150.)
                    .show(ui, |ui| {
                        edited |= ui
                            .add(
                                TextEdit::multiline(&mut f.input)
                                    .hint_text(hint)
                                    .desired_rows(5)
                                    .margin(Margin::symmetric(8, 6))
                                    .desired_width(f32::INFINITY),
                            )
                            .changed();
                    });
            }
        }
        let old_number = f.n;
        if id == "color" {
            let mut c = rgb(&f.input).unwrap_or_default();
            if ui.color_edit_button_srgb(&mut c).changed() {
                edited = true;
                f.input = hex(c);
            }
        }
        if id == "password" {
            let mut n = f.n as i32;
            ui.horizontal(|ui| {
                ui.label(tr(en, "Délka", "Length"));
                if ui.add(DragValue::new(&mut n).range(8..=256)).changed() {
                    f.n = n as f64;
                }
            });
        } else if id == "uuid" || (id == "draw") {
            let mut n = f.n as i32;
            ui.horizontal(|ui| {
                ui.label(if id == "draw" {
                    tr(en, "Počet", "Count")
                } else {
                    tr(en, "Počet", "Count")
                });
                if ui.add(DragValue::new(&mut n).range(1..=100)).changed() {
                    f.n = n as f64;
                }
            });
        } else if id == "percent" {
            ui.horizontal(|ui| {
                ui.label(tr(en, "Procenta", "Percentage"));
                ui.add(
                    DragValue::new(&mut f.n)
                        .range(-10000.0..=10000.0)
                        .speed(0.1)
                        .suffix(" %"),
                );
            });
        }
        if edited || old_number != f.n {
            f.copied = None;
            if generate {
                f.output.clear();
            }
        }
        let mut changed = !generate;
        if generate {
            let enabled = id != "draw" || !f.input.trim().is_empty();
            changed |= ui
                .add_enabled_ui(enabled, |ui| {
                    ui.horizontal(|ui| ui.add(Button::new(
                        RichText::new(if id == "draw" {
                            tr(en, "Vylosovat", "Draw")
                        } else {
                            tr(en, "Vygenerovat", "Generate")
                        })
                        .color(BG).family(bold_family()),
                    ).fill(ACCENT))).inner
                    .clicked()
                })
                .inner;
        }
        if changed {
            f.copied = None;
            if !generate && f.input.is_empty() && id != "count" {
                f.output.clear();
            } else if let Some(result) = transform(id, &f.input, &f.mode, f.n, en) {
                f.output = result;
            } else {
                f.output.clear();
                ui.colored_label(
                    RED,
                    match id {
                        "json" => tr(
                            en,
                            "Neplatný JSON. Zkontroluj uvozovky a čárky.",
                            "Invalid JSON. Check quotes and commas.",
                        ),
                        "color" => tr(en, "Zadej HEX nebo RGB.", "Enter HEX or RGB."),
                        "units" | "percent" => {
                            tr(en, "Zkontroluj číselnou hodnotu.", "Check the number.")
                        }
                        "draw" => tr(en, "Zkontroluj vstup.", "Check the input."),
                        _ => tr(en, "Zkontroluj vstup.", "Check the input."),
                    },
                );
            }
        }
        if !f.output.is_empty() {
            ui.add_space(6.);
            output_text(ui, &f.output);
            let copied = f
                .copied
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !f.output.is_empty(),
                        Button::new(if copied {
                            tr(en, "Zkopírováno", "Copied")
                        } else {
                            tr(en, "Kopírovat", "Copy")
                        }),
                    )
                    .clicked()
                {
                    ui.ctx().copy_text(f.output.clone());
                    f.copied = Some(Instant::now());
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
                if ui
                    .add_enabled(
                        !f.input.is_empty() || !f.output.is_empty(),
                        Button::new(tr(en, "Vymazat", "Clear")),
                    )
                    .clicked()
                {
                    f.input.clear();
                    f.output.clear();
                    f.copied = None;
                }
            });
        }
    }

    fn finder_tool(&mut self, ui: &mut Ui, t: &Tool) {
        let en = self.p.en;
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|x| x.path.clone())
                .collect()
        });
        if let Some(path) = dropped.first().cloned() {
            self.form.files = vec![path.clone()];
            self.form.photo = None;
            self.notice.clear();
            match load_photo(ui.ctx(), &path) {
                Ok(ph) => self.form.photo = Some(ph),
                Err(e) => self.notice = human_error(en, &e),
            }
        }
        if self.form.photo.is_none() {
            let (rect, resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), 230.), Sense::click());
            let hover = resp.hovered();
            ui.painter().rect(
                rect,
                11,
                if hover {
                    Color32::from_rgb(29, 34, 34)
                } else {
                    FIELD
                },
                Stroke::new(1.0_f32, if hover { ACCENT } else { LINE }),
                StrokeKind::Inside,
            );
            self.icon(ui, "upload", rect.center() - vec2(0., 40.), 32., TEXT);
            ui.painter().text(
                rect.center() + vec2(0., 4.),
                Align2::CENTER_CENTER,
                tr(
                    en,
                    "Vybrat nebo přetáhnout obrázek",
                    "Select or drop an image",
                ),
                FontId::proportional(16.),
                TEXT,
            );
            ui.painter().text(
                rect.center() + vec2(0., 28.),
                Align2::CENTER_CENTER,
                "PNG, JPG, WebP, BMP, GIF",
                FontId::proportional(12.),
                MUTED,
            );
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
                && let Some(path) = rfd::FileDialog::new().pick_file()
            {
                self.form.files = vec![path.clone()];
                self.notice.clear();
                match load_photo(ui.ctx(), &path) {
                    Ok(ph) => self.form.photo = Some(ph),
                    Err(e) => self.notice = human_error(en, &e),
                }
            }
            return;
        }
        let path = self.form.files.first().cloned();
        ui.horizontal(|ui| {
            if let Some(p) = &path {
                ui.label(
                    RichText::new(p.file_name().unwrap_or_default().to_string_lossy())
                        .strong()
                        .color(TEXT),
                );
            }
            if ui.button(tr(en, "Vyměnit", "Replace")).clicked()
                && let Some(p) = rfd::FileDialog::new().pick_file()
            {
                self.form.files = vec![p.clone()];
                self.notice.clear();
                match load_photo(ui.ctx(), &p) {
                    Ok(ph) => self.form.photo = Some(ph),
                    Err(e) => self.notice = human_error(en, &e),
                }
            }
            if ui.button("×").clicked() {
                self.form.files.clear();
                self.form.photo = None;
            }
        });
        if self.form.photo.is_none() {
            return;
        }
        let ph = self.form.photo.as_mut().unwrap();
        let (w, h) = (ph.pixels.width(), ph.pixels.height());
        let finder = t.id == "finder";
        let tex_size = ph.texture.size_vec2();
        let avail = ui.available_width();
        let preview_h = if finder {
            (ui.available_height() - 140.).clamp(160., 380.)
        } else {
            (ui.available_height() - 170.).clamp(150., 340.)
        };
        let area = ui.allocate_exact_size(
            vec2(avail, preview_h),
            if finder {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let (rect, resp) = area;
        ui.painter()
            .rect(rect, 9, BG, Stroke::new(1.0_f32, LINE), StrokeKind::Inside);
        let scale = ((rect.width() - 8.) / tex_size.x).min((rect.height() - 8.) / tex_size.y);
        let size = tex_size * scale.max(0.001);
        let img_rect = egui::Rect::from_center_size(rect.center(), size);
        ui.painter().image(
            ph.texture.id(),
            img_rect,
            egui::Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            Color32::WHITE,
        );
        if finder {
            if let Some(p) = resp.interact_pointer_pos()
                && resp.clicked()
                && img_rect.contains(p)
            {
                let nx = ((p.x - img_rect.left()) / img_rect.width()).clamp(0., 0.999);
                let ny = ((p.y - img_rect.top()) / img_rect.height()).clamp(0., 0.999);
                ph.xy = ((nx * w as f32) as u32, (ny * h as f32) as u32);
            }
            let center = pos2(
                img_rect.left() + (ph.xy.0 as f32 + 0.5) / w as f32 * img_rect.width(),
                img_rect.top() + (ph.xy.1 as f32 + 0.5) / h as f32 * img_rect.height(),
            );
            for (r, col) in [(7., Color32::BLACK), (5., Color32::WHITE)] {
                ui.painter()
                    .circle_stroke(center, r, Stroke::new(1.5_f32, col));
            }
        }
        if finder {
            let px = ph.pixels.get_pixel(ph.xy.0, ph.xy.1).0;
            let col = [px[0], px[1], px[2]];
            let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 62.), Sense::hover());
            ui.painter().rect(
                row,
                9,
                FIELD,
                Stroke::new(1.0_f32, LINE),
                StrokeKind::Inside,
            );
            let chip = egui::Rect::from_min_size(row.left_top() + vec2(8., 8.), vec2(46., 46.));
            ui.painter().rect(
                chip,
                6,
                paint(col),
                Stroke::new(1.0_f32, MUTED),
                StrokeKind::Inside,
            );
            ui.painter().text(
                row.left_center() + vec2(66., -10.),
                Align2::LEFT_CENTER,
                hex(col),
                FontId::proportional(17.),
                TEXT,
            );
            ui.painter().text(
                row.left_center() + vec2(66., 11.),
                Align2::LEFT_CENTER,
                format!(
                    "rgb({}, {}, {}) · {:.0}% · {} × {}, X {} Y {}",
                    px[0],
                    px[1],
                    px[2],
                    px[3] as f32 / 2.55,
                    w,
                    h,
                    ph.xy.0,
                    ph.xy.1
                ),
                FontId::proportional(11.),
                MUTED,
            );
            if ui
                .put(
                    egui::Rect::from_center_size(
                        row.right_center() - vec2(34., 0.),
                        vec2(52., 28.),
                    ),
                    Button::new("HEX"),
                )
                .clicked()
            {
                ui.ctx().copy_text(hex(col));
            }
            if ui
                .put(
                    egui::Rect::from_center_size(
                        row.right_center() - vec2(92., 0.),
                        vec2(52., 28.),
                    ),
                    Button::new("RGB"),
                )
                .clicked()
            {
                ui.ctx()
                    .copy_text(format!("rgb({}, {}, {})", px[0], px[1], px[2]));
            }
        } else if t.id == "palette" {
            ui.label(format!(
                "{w} × {h} px · {:.2} MP",
                w as f32 * h as f32 / 1e6
            ));
            ui.horizontal_wrapped(|ui| {
                let colors = ph.colors.clone();
                for c in colors {
                    let label = RichText::new(hex(c)).color(if lum(c) > 0.18 { BG } else { TEXT });
                    if ui.add(Button::new(label).fill(paint(c))).clicked() {
                        ui.ctx().copy_text(hex(c));
                        self.notice = format!("{} {}", tr(en, "Zkopírováno", "Copied"), hex(c));
                    }
                }
            });
        } else {
            let ratio = w as f64 / h.max(1) as f64;
            ui.label(format!(
                "{w} × {h} px · {:.2} MP · {ratio:.3} : 1",
                w as f32 * h as f32 / 1e6
            ));
            let text = format!("{w} × {h} px · {ratio:.3} : 1");
            if ui
                .button(tr(
                    en,
                    "Kopírovat rozměry a poměr",
                    "Copy size and aspect ratio",
                ))
                .clicked()
            {
                ui.ctx().copy_text(text);
            }
        }
    }

    fn duplicate_tool(&mut self, ui: &mut Ui) {
        let en = self.p.en;
        ui.label(
            RichText::new(tr(
                en,
                "Najdi stejné soubory a podobné fotky. Nic se neposílá přes internet.",
                "Find identical files and similar photos. Nothing is sent over the internet.",
            ))
            .color(MUTED),
        );
        ui.add_space(6.);
        ui.horizontal(|ui| {
            let label = self
                .dup
                .folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| tr(en, "Vybrat složku…", "Choose folder…").into());
            let text = RichText::new(label.clone());
            let response =
                ui.horizontal(|ui| ui.add(Button::new(text).min_size(vec2(ui.available_width() - 90., 34.)))).inner;
            if response.clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                self.dup.folder = Some(dir);
                self.dup.scan = None;
                self.dup.error = None;
            }
            if ui.button("×").clicked() {
                self.dup.folder = None;
                self.dup.scan = None;
            }
        });
        ui.checkbox(
            &mut self.dup.near,
            tr(
                en,
                "Hledat i podobné fotky (pomalejší)",
                "Also find similar photos (slower)",
            ),
        );
        ui.add_space(8.);
        let ready = self.dup.folder.is_some() && !self.dup.busy && !self.busy;
        ui.horizontal(|ui| {
            if ui.horizontal(|ui| ui
                .add_enabled(
                    ready,
                    Button::new(RichText::new(tr(en, "Prohledat", "Scan")).color(BG).family(bold_family())).fill(ACCENT),
                )).inner
                .clicked()
            {
                let folder = self.dup.folder.clone().unwrap();
                let near = self.dup.near;
                self.dup.scan = None;
                self.dup.error = None;
                self.dup.busy = true;
                self.dup.cancel.store(false, SeqCst);
                let tx = self.tx.clone();
                let cancel = self.dup.cancel.clone();
                thread::spawn(move || {
                    let result = workshop::duplicates(&folder, near, &cancel);
                    let _ = tx.send(Msg::Scan(result));
                });
            }
            if self.dup.busy {
                ui.spinner();
                if ui.button(tr(en, "Zrušit", "Cancel")).clicked() {
                    self.dup.cancel.store(true, SeqCst);
                }
            }
        });
        if let Some(e) = &self.dup.error {
            ui.colored_label(RED, e);
        }
        if let Some(scan) = &self.dup.scan {
            ui.separator();
            ui.label(format!(
                "{} {} · {} {} · {} {}",
                scan.checked,
                tr(en, "souborů zkontrolováno", "files checked"),
                scan.skipped,
                tr(en, "přeskočeno", "skipped"),
                scan.groups.len(),
                tr(en, "skupin", "groups"),
            ));
            if scan.groups.is_empty() {
                ui.label(
                    RichText::new(tr(en, "Žádné duplicity.", "No duplicates found.")).color(MUTED),
                );
            }
            ScrollArea::vertical()
                .id_salt("dup-results")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let groups = scan.groups.clone();
                    for (exact, group) in groups {
                        ui.add_space(8.);
                        ui.label(
                            RichText::new(if exact {
                                tr(en, "Přesné kopie", "Exact copies")
                            } else {
                                tr(en, "Podobné fotky", "Similar photos")
                            })
                            .strong()
                            .color(ACCENT),
                        );
                        for path in group {
                            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{}  ({})",
                                        path.file_name().unwrap_or_default().to_string_lossy(),
                                        size_label(size)
                                    ))
                                    .color(TEXT),
                                )
                                .on_hover_text(path.to_string_lossy());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button(tr(en, "Koš", "Trash")).clicked() {
                                            let p = path.clone();
                                            let tx = self.tx.clone();
                                            thread::spawn(move || {
                                                let r = system::trash(&p).map(|_| p);
                                                let _ = tx.send(Msg::DupTrash(r));
                                            });
                                        }
                                        if ui.button(tr(en, "Ukázat", "Show")).clicked()
                                            && let Err(e) = system::explore(&path, true)
                                        {
                                            self.notice = human_error(en, &e);
                                        }
                                    },
                                );
                            });
                        }
                    }
                });
        }
    }

    // -----------------------------------------------------------------------
    // Library

    fn library_ui(&mut self, ui: &mut Ui) {
        let en = self.p.en;
        if !self.lib_loaded {
            self.refresh_library();
        }
        ui.horizontal(|ui| {
            ui.label(
                bold(tr(en, "Knihovna", "Library"), 24.),
            );
            ui.label(
                RichText::new(self.p.folder.to_string_lossy())
                    .size(12.)
                    .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tr(en, "Obnovit", "Refresh")).clicked() {
                    self.refresh_library();
                    self.notice.clear();
                }
                if ui.button(tr(en, "Otevřít složku", "Open folder")).clicked() {
                    let _ = fs::create_dir_all(&self.p.folder);
                    if let Err(e) = system::explore(&self.p.folder, false) {
                        self.notice = human_error(en, &e);
                    }
                }
            });
        });
        if !self.notice.is_empty() {
            ui.colored_label(MUTED, &self.notice);
        }
        ui.separator();
        if self.lib.is_empty() {
            ui.add_space(20.);
            ui.label(
                RichText::new(tr(
                    en,
                    "Zatím tu nejsou žádné výsledky. Převody se ukládají do této složky.",
                    "No results yet. Converted files are saved to this folder.",
                ))
                .color(MUTED),
            );
            return;
        }
        let folder = self.p.folder.clone();
        let entries = self.lib.clone();
        let mut trash: Option<engine::Entry> = None;
        let mut open: Option<PathBuf> = None;
        ScrollArea::vertical()
            .id_salt("library-list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for e in &entries {
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 46.), Sense::hover());
                    ui.painter().rect(
                        rect,
                        8,
                        FIELD,
                        Stroke::new(1.0_f32, LINE),
                        StrokeKind::Inside,
                    );
                    let icon_key = match e.kind {
                        "video" => "mega",
                        "clip" => "clipping",
                        "recording" => "capture",
                        "voice" => "narration",
                        "audio" => "volume",
                        "image" => "convert",
                        _ => "folder",
                    };
                    self.icon(ui, icon_key, rect.left_center() + vec2(20., 0.), 17., MUTED);
                    let trash_rect = egui::Rect::from_center_size(
                        rect.right_center() - vec2(42., 0.),
                        vec2(68., 28.),
                    );
                    let open_rect = trash_rect.translate(vec2(-74., 0.));
                    let text_painter = ui.painter().with_clip_rect(egui::Rect::from_min_max(
                        rect.min,
                        pos2(open_rect.left() - 8., rect.max.y),
                    ));
                    text_painter.text(
                        rect.left_center() + vec2(38., -8.),
                        Align2::LEFT_CENTER,
                        &e.name,
                        FontId::proportional(13.),
                        TEXT,
                    );
                    text_painter.text(
                        rect.left_center() + vec2(38., 9.),
                        Align2::LEFT_CENTER,
                        format!(
                            "{} · {} · {}",
                            e.kind,
                            size_label(e.size),
                            date_label(e.modified)
                        ),
                        FontId::proportional(11.),
                        MUTED,
                    );
                    if ui
                        .put(open_rect, Button::new(tr(en, "Ukázat", "Show")))
                        .clicked()
                    {
                        open = Some(e.path.clone());
                    }
                    if ui
                        .put(trash_rect, Button::new(tr(en, "Koš", "Trash")))
                        .clicked()
                    {
                        trash = Some(e.clone());
                    }
                    let _ = resp;
                }
            });
        if let Some(p) = open
            && let Err(e) = system::explore(&p, true)
        {
            self.notice = human_error(en, &e);
        }
        if let Some(e) = trash
            && !self.lib_busy
        {
            self.lib_busy = true;
            let tx = self.tx.clone();
            let cache = cache_dir().join("thumbs");
            thread::spawn(move || {
                let r = engine::trash_entry(&folder, &e.path, e.size, e.modified, &cache);
                let _ = tx.send(Msg::LibTrash(r));
            });
        }
    }

    // -----------------------------------------------------------------------
    // Settings

    fn settings_ui(&mut self, ui: &mut Ui) {
        let en = self.p.en;
        ui.label(
            bold(tr(en, "Nastavení", "Settings"), 24.),
        );
        ui.separator();
        ui.add_space(6.);
        ui.label(RichText::new(tr(en, "Jazyk", "Language")).strong());
        ui.horizontal(|ui| {
            let mut chosen = self.p.en;
            let switched = ui.selectable_value(&mut chosen, false, "Čeština").changed()
                | ui.selectable_value(&mut chosen, true, "English").changed();
            if switched && chosen != self.p.en {
                self.set_language(chosen);
            }
        });
        ui.add_space(12.);
        ui.label(RichText::new(tr(en, "Výstupní složka", "Output folder")).strong());
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.folder_edit)
                    .margin(Margin::symmetric(8, 6))
                    .desired_width(ui.available_width() - 150.),
            );
            if ui.button(tr(en, "Vybrat…", "Choose…")).clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                self.folder_edit = dir.to_string_lossy().into_owned();
            }
            if ui.button(tr(en, "Použít", "Apply")).clicked() {
                let path = PathBuf::from(self.folder_edit.trim());
                if !self.folder_edit.trim().is_empty() {
                    if let Err(e) = fs::create_dir_all(&path) {
                        self.notice = engine::err(e);
                    } else {
                        self.p.folder = path;
                        self.lib_loaded = false;
                        self.notice = tr(en, "Složka změněna", "Folder updated").into();
                    }
                }
            }
        });
        ui.label(
            RichText::new(self.p.folder.to_string_lossy())
                .size(12.)
                .color(MUTED),
        );
        ui.add_space(12.);
        ui.label(RichText::new(tr(en, "Runtime nástroje", "Runtime tools")).strong());
        for (name, label) in [
            ("ffmpeg.exe", "FFmpeg"),
            ("ffprobe.exe", "ffprobe"),
            ("yt-dlp.exe", "yt-dlp"),
            ("node.exe", "Node.js"),
            ("onnxruntime.dll", "ONNX Runtime"),
        ] {
            let path = engine::tool(name);
            let ok = path.is_absolute()
                || std::env::var_os("PATH")
                    .map(|p| {
                        std::env::split_paths(&p)
                            .any(|d| d.join(path.file_name().unwrap()).is_file())
                    })
                    .unwrap_or(false);
            ui.horizontal(|ui| {
                ui.colored_label(if ok { ACCENT } else { RED }, if ok { "●" } else { "○" });
                ui.label(format!("{label}: "));
                ui.label(
                    RichText::new(if path.is_absolute() {
                        path.display().to_string()
                    } else if ok {
                        format!("{} ({})", path.display(), tr(en, "v PATH", "on PATH"))
                    } else {
                        tr(en, "nenalezeno", "not found").into()
                    })
                    .color(MUTED),
                );
            });
        }
        let model = engine::tools().join("u2netp.onnx");
        ui.horizontal(|ui| {
            ui.colored_label(
                if model.is_file() { ACCENT } else { RED },
                if model.is_file() { "●" } else { "○" },
            );
            ui.label("u2netp.onnx: ");
            ui.label(
                RichText::new(if model.is_file() {
                    model.display().to_string()
                } else {
                    tr(
                        en,
                        "nenalezeno (Remove background)",
                        "not found (Remove background)",
                    )
                    .into()
                })
                .color(MUTED),
            );
        });
        ui.label(
            RichText::new(format!(
                "{}: {}",
                tr(en, "Složka nástrojů", "Tools folder"),
                engine::tools().display()
            ))
            .size(12.)
            .color(MUTED),
        );
        ui.add_space(12.);
        ui.label(RichText::new(tr(en, "O aplikaci", "About")).strong());
        ui.label(
            RichText::new(format!(
                "QUANT {} · {OS} build\n{}",
                env!("CARGO_PKG_VERSION"),
                tr(
                    en,
                    "Sdílí katalog, převodní engine a knihovnu s Windows verzí.",
                    "Shares the catalog, conversion engine and library with the Windows version.",
                )
            ))
            .size(12.)
            .color(MUTED),
        );
    }
}

fn output_text(ui: &mut Ui, s: &str) {
    if s.is_empty() {
        return;
    }
    Frame::new()
        .fill(FIELD)
        .inner_margin(9)
        .corner_radius(6)
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.).max(40.));
            ScrollArea::vertical()
                .id_salt("output-scroll")
                .max_height(210.)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(s).wrap().selectable(true));
                });
        });
}

fn mega_formats(ext: &str) -> &'static str {
    let has = |list: &str| list.split_whitespace().any(|x| x == ext);
    if has("png jpg jpeg webp bmp tiff tif ico avif tga ppm pgm pbm jfif jpe apng") {
        "png jpg webp bmp tiff ico avif tga ppm pdf"
    } else if has("mp3 wav flac m4a aac opus ogg aiff aif wma ac3 caf mp2 oga amr ape alac mka") {
        "mp3 wav flac m4a aac opus ogg aiff wma ac3 caf"
    } else if has("srt vtt ass ssa") {
        "srt vtt ass"
    } else {
        "mp4 mkv mov webm avi m4v ts flv ogv gif mp3 wav flac m4a aac opus ogg aiff wma ac3 caf png jpg webp bmp tiff ico avif tga ppm pdf srt vtt ass"
    }
}

fn clock_ui(ui: &mut Ui, c: &mut Clock, count: bool, en: bool) {
    let running = c.since.is_some();
    if c.mins == 0 {
        c.mins = 5;
    }
    if count {
        ui.add_enabled_ui(!running, |ui| {
            ui.horizontal(|ui| {
                for m in [1u64, 5, 10, 25] {
                    if ui
                        .selectable_label(c.mins == m, format!("{m} min"))
                        .clicked()
                    {
                        c.mins = m;
                        c.elapsed = Duration::ZERO;
                    }
                }
            });
            let before = c.mins;
            ui.horizontal(|ui| {
                ui.label(tr(en, "Minuty", "Minutes"));
                let mut m = c.mins;
                if ui.add(DragValue::new(&mut m).range(1..=1440)).changed() {
                    c.mins = m;
                }
            });
            if before != c.mins {
                c.elapsed = Duration::ZERO;
            }
        });
    }
    let mut elapsed = c.elapsed + c.since.map(|v| v.elapsed()).unwrap_or_default();
    let total = Duration::from_secs(c.mins * 60);
    if count && elapsed >= total {
        elapsed = total;
        c.since = None;
        c.elapsed = total;
    }
    let d = if count {
        total.saturating_sub(elapsed)
    } else {
        elapsed
    };
    let text = format!(
        "{:02}:{:02}:{:02}.{:02}",
        d.as_secs() / 3600,
        d.as_secs() / 60 % 60,
        d.as_secs() % 60,
        d.subsec_millis() / 10
    );
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 150.), Sense::hover());
    ui.painter()
        .rect(rect, 12, BG, Stroke::new(1.0_f32, LINE), StrokeKind::Inside);
    let color = if count && d.is_zero() { ACCENT } else { TEXT };
    ui.painter().text(
        rect.center() - vec2(0., 10.),
        Align2::CENTER_CENTER,
        &text,
        FontId::proportional(54.),
        color,
    );
    let progress = if count {
        elapsed.as_secs_f32() / total.as_secs_f32()
    } else {
        elapsed.as_secs_f32() % 60. / 60.
    };
    let rail =
        egui::Rect::from_center_size(rect.center() + vec2(0., 46.), vec2(rect.width() * 0.78, 4.));
    ui.painter().rect_filled(rail, 2, LINE);
    ui.painter().rect_filled(
        rail.with_max_x(rail.left() + rail.width() * progress.clamp(0., 1.)),
        2,
        ACCENT,
    );
    if running {
        ui.ctx().request_repaint_after(Duration::from_millis(32));
    }
    ui.horizontal(|ui| {
        let label = if c.since.is_some() {
            tr(en, "Pauza", "Pause")
        } else if !elapsed.is_zero() && !d.is_zero() {
            tr(en, "Pokračovat", "Resume")
        } else {
            "Start"
        };
        if ui.button(RichText::new(label).strong()).clicked() {
            if c.since.take().is_some() {
                c.elapsed = elapsed;
            } else {
                if count && d.is_zero() {
                    c.elapsed = Duration::ZERO;
                }
                c.since = Some(Instant::now());
            }
        }
        if !count
            && ui
                .add_enabled(!elapsed.is_zero(), Button::new(tr(en, "Kolo", "Lap")))
                .clicked()
        {
            c.laps.push(text.clone());
        }
        if ui.button("Reset").clicked() {
            *c = Clock {
                mins: c.mins,
                ..Default::default()
            };
        }
    });
    for (i, lap) in c.laps.iter().enumerate().rev() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("{}  {:02}", tr(en, "Kolo", "Lap"), i + 1)).color(MUTED),
            );
            ui.label(RichText::new(lap).color(TEXT));
        });
    }
}

fn studio_ui(ui: &mut Ui, id: &str, f: &mut FormState, en: bool) {
    let c = f.col.get_or_insert([[133, 188, 255], [12, 12, 16]]);
    let copy_id = ui.id().with("studio-copied");
    let copied = ui
        .data(|d| d.get_temp::<Instant>(copy_id))
        .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
    let mut copy_value: Option<String> = None;
    ui.horizontal(|ui| {
        for i in 0..if id == "shades" { 1 } else { 2 } {
            let label = match (id, i) {
                ("contrast", 0) => "Text",
                ("contrast", _) => tr(en, "Pozadí", "Background"),
                ("shades", _) => tr(en, "Základní barva", "Base colour"),
                (_, 0) => tr(en, "Začátek", "Start colour"),
                _ => tr(en, "Konec", "End colour"),
            };
            ui.vertical(|ui| {
                ui.label(RichText::new(label).color(MUTED));
                ui.horizontal(|ui| {
                    ui.color_edit_button_srgb(&mut c[i]);
                    if ui.button(hex(c[i])).clicked() {
                        copy_value = Some(hex(c[i]));
                    }
                });
            });
        }
    });
    if let Some(v) = copy_value {
        ui.ctx().copy_text(v);
        ui.data_mut(|d| d.insert_temp(copy_id, Instant::now()));
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
    if id == "contrast" {
        let x = lum(c[0]);
        let y = lum(c[1]);
        let ratio = (x.max(y) + 0.05) / (x.min(y) + 0.05);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 200.), Sense::hover());
        ui.painter().rect(
            r,
            10,
            paint(c[1]),
            Stroke::new(1.0_f32, LINE),
            StrokeKind::Inside,
        );
        ui.painter().text(
            r.center() - vec2(0., 19.),
            Align2::CENTER_CENTER,
            "Aa",
            FontId::proportional(72.),
            paint(c[0]),
        );
        let grade = if ratio >= 7. {
            "AAA"
        } else if ratio >= 4.5 {
            "AA"
        } else if ratio >= 3. {
            tr(en, "AA · velký text", "AA · large text")
        } else {
            tr(en, "Nízký kontrast", "Low contrast")
        };
        ui.painter().text(
            r.center() + vec2(0., 64.),
            Align2::CENTER_CENTER,
            format!("{ratio:.2} : 1   ·   {grade}"),
            FontId::proportional(18.),
            if lum(c[1]) > 0.18 { BG } else { TEXT },
        );
    } else if id == "shades" {
        ui.horizontal_wrapped(|ui| {
            for i in -5..=5 {
                let color = c[0].map(|x| {
                    (x as f32 + (if i < 0 { 0. } else { 255. } - x as f32) * (i as f32).abs() / 6.)
                        as u8
                });
                let label =
                    RichText::new(hex(color)).color(if lum(color) > 0.18 { BG } else { TEXT });
                if ui.add(Button::new(label).fill(paint(color))).clicked() {
                    ui.ctx().copy_text(hex(color));
                    ui.data_mut(|d| d.insert_temp(copy_id, Instant::now()));
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }
            }
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(tr(en, "Úhel (°)", "Angle (°)"));
            ui.add(DragValue::new(&mut f.angle).range(0..=360));
        });
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 150.), Sense::hover());
        let dir = Vec2::angled((f.angle as f32 - 90.).to_radians());
        let scale = dir.abs().dot(r.size());
        let mut mesh = Mesh::default();
        for p in [
            r.left_top(),
            r.right_top(),
            r.left_bottom(),
            r.right_bottom(),
        ] {
            mesh.colored_vertex(
                p,
                paint(c[0]).lerp_to_gamma(paint(c[1]), 0.5 + (p - r.center()).dot(dir) / scale),
            );
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 2, 3);
        ui.painter().add(mesh);
        let css = format!(
            "linear-gradient({}deg, {}, {})",
            f.angle,
            hex(c[0]),
            hex(c[1])
        );
        output_text(ui, &css);
        if ui
            .button(if copied {
                tr(en, "Zkopírováno", "Copied")
            } else {
                tr(en, "Kopírovat", "Copy")
            })
            .clicked()
        {
            ui.ctx().copy_text(css);
            ui.data_mut(|d| d.insert_temp(copy_id, Instant::now()));
        }
    }
    if copied && id != "gradient" {
        ui.label(RichText::new(tr(en, "Zkopírováno", "Copied")).color(ACCENT));
    }
    if id == "shades" {
        ui.label(
            RichText::new(tr(
                en,
                "Kliknutím na odstín zkopíruješ HEX.",
                "Click a shade to copy its HEX.",
            ))
            .color(MUTED),
        );
    }
}

impl LinuxApp {
    fn paint(&mut self, ctx: &Context) {
        self.poll_messages();
        self.share.poll(ctx);
        self.connect.poll(ctx, self.p.en);
        self.restore.poll(ctx, self.p.en);
        self.phone.expire(self.p.en);
        self.sorter.poll(ctx);
        self.disk.poll(self.p.en);
        self.hub
            .sync(ctx, &self.p.screen, &self.p.folder, self.p.en);
        if self.busy
            || self.dup.busy
            || self.share.active()
            || self.connect.active()
            || self.restore.active()
            || self.sorter.working()
            || self.disk.scanning()
            || self.disk.recycling()
            || self.apps.active()
            || self.clicker.active()
            || self.shot.active()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.phone.sharing() || self.limiter.active() || self.audio.active() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.narration.recording() || self.narration.measuring() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.navigation(ctx);
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(22, 16)),
            )
            .show(ctx, |ui| match self.page {
                Page::Tools => self.tool_screen(ui),
                Page::Library => self.library_ui(ui),
                Page::Settings => self.settings_ui(ui),
            });
        self.phone.idle();
        self.connect.idle();
        self.narration.idle();
        self.vision.idle();
        self.audio.idle();
    }

    fn persist(&mut self) {
        if self.p != self.last {
            if let Err(e) = save_prefs(&self.p) {
                self.notice = e;
            } else {
                self.last = self.p.clone();
            }
        }
    }
}

impl eframe::App for LinuxApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.paint(ctx);
        self.persist();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.hub.quit();
    }
}

// ---------------------------------------------------------------------------
// CLI helpers

fn print_help() {
    println!(
        "QUANT {} ({OS})\n\
         \n\
         Usage: QUANT [options]\n\
         \n\
         Options:\n\
           --list-tools           List catalog tools and their support status\n\
           --run <tool> <source> [option]\n\
                                  Run a tool without opening the window\n\
           --trigger <action>     Control the running app: record, replay, clip, screenshot\n\
           --check-package        Verify catalog and runtime tools, exit 2 when incomplete\n\
           --version              Print the version\n\
           --help                 Show this help\n\
         \n\
         With no option the graphical application starts.",
        env!("CARGO_PKG_VERSION")
    );
}

fn list_tools() {
    let items = catalog(true);
    for t in &items {
        println!(
            "{:16} {:5} {}",
            t.id,
            match (supported(t), cfg!(target_os = "macos")) {
                (true, true) => "macos",
                (true, false) => "linux",
                (false, true) => "-",
                (false, false) => "win",
            },
            t.title
        );
    }
    println!(
        "\n{} tools, {} available on {OS}",
        items.len(),
        items.iter().filter(|t| supported(t)).count()
    );
}

fn runtime_ok(name: &str, args: &[&str]) -> bool {
    let path = engine::tool(name);
    let program = if path.is_absolute() {
        path
    } else {
        match std::env::var_os("PATH") {
            Some(p) => match std::env::split_paths(&p)
                .find(|d| d.join(path.file_name().unwrap()).is_file())
            {
                Some(dir) => dir.join(path.file_name().unwrap()),
                None => return false,
            },
            None => return false,
        }
    };
    Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn check_package() -> bool {
    let en = catalog(true);
    let cs = catalog(false);
    let mut ok = true;
    if en.len() != cs.len() || en.is_empty() {
        eprintln!("Catalog mismatch: {} English, {} Czech", en.len(), cs.len());
        ok = false;
    }
    for (name, args) in [
        ("ffmpeg.exe", &["-version"][..]),
        ("ffprobe.exe", &["-version"][..]),
        ("node.exe", &["--version"][..]),
        ("yt-dlp.exe", &["--ignore-config", "--version"][..]),
    ] {
        if !runtime_ok(name, args) {
            eprintln!("Missing runtime tool: {}", engine::tool_file_name(name));
            ok = false;
        }
    }
    let lib = engine::tool("onnxruntime.dll");
    if !lib.is_absolute() {
        eprintln!(
            "Missing bundled ONNX Runtime: {}",
            engine::tool_file_name("onnxruntime.dll")
        );
        ok = false;
    }
    let model = engine::tools().join("u2netp.onnx");
    if !model.is_file() {
        eprintln!("Missing model: {}", model.display());
        ok = false;
    }
    if ok {
        println!("QUANT package OK ({} tools)", en.len());
    }
    ok
}

fn run_cli(args: &[String]) -> i32 {
    let Some(id) = args.first() else {
        eprintln!("Usage: QUANT --run <tool> <source> [option]");
        return 2;
    };
    let Some(source) = args.get(1) else {
        eprintln!("Missing source");
        return 2;
    };
    let items = catalog(true);
    let Some(t) = items.iter().find(|t| &t.id == id) else {
        eprintln!("Unknown tool: {id}");
        return 2;
    };
    if !supported(t) {
        eprintln!("Tool {id} is not available in the {OS} build");
        return 2;
    }
    let option = args
        .get(2)
        .cloned()
        .or_else(|| t.opt.clone())
        .unwrap_or_default();
    let cancel = AtomicBool::new(false);
    let folder = load_prefs().folder;
    let result = match t.kind.as_str() {
        "file" | "url" | "text" => {
            if id == "voicesplit" {
                workshop::separate(
                    Path::new(source),
                    &folder,
                    &cache_dir().join("Models"),
                    option == "three",
                    &cancel,
                )
            } else {
                engine::process_many(
                    Job {
                        kind: id.clone(),
                        option: option.clone(),
                        source: source.clone(),
                    },
                    &folder,
                    &cancel,
                )
            }
        }
        "duplicate" => {
            workshop::duplicates(Path::new(source), option == "near", &cancel).map(|scan| {
                for (_, group) in scan.groups {
                    for p in group {
                        println!("{}", p.display());
                    }
                }
                Vec::new()
            })
        }
        "quick" => match transform(id, source, &option, 1., true) {
            Some(out) => {
                println!("{out}");
                Ok(Vec::new())
            }
            None => Err("Invalid input".into()),
        },
        _ => Err("This tool needs the graphical window".into()),
    };
    match result {
        Ok(paths) => {
            for p in paths {
                println!("{}", p.display());
            }
            0
        }
        Err(e) => {
            eprintln!("{}", human_error(true, &e));
            1
        }
    }
}

/// Apps opened from Finder only see the system PATH, not Homebrew.
#[cfg(target_os = "macos")]
fn homebrew_path() {
    let old = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&old).collect();
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if let Ok(path) = std::env::join_paths(dirs) {
        // SAFETY: runs first in main, before any other thread exists.
        unsafe { std::env::set_var("PATH", path) };
    }
}

pub fn run() -> eframe::Result {
    #[cfg(target_os = "macos")]
    homebrew_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        match first.as_str() {
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("QUANT {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--list-tools" => {
                list_tools();
                std::process::exit(0);
            }
            "--check-package" => {
                std::process::exit(if check_package() { 0 } else { 2 });
            }
            limiter::ARGUMENT => std::process::exit(limiter::worker(&args[1..])),
            "--trigger" => {
                let action = args.get(1).map_or("", String::as_str);
                std::process::exit(match screen::trigger(action) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                });
            }
            "--run" => {
                std::process::exit(run_cli(&args[1..]));
            }
            _ => {}
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("QUANT")
            .with_app_id("quant-linux")
            .with_inner_size([1040., 720.])
            .with_min_inner_size([720., 460.])
            .with_icon(logo()),
        multisampling: 0,
        ..Default::default()
    };
    eframe::run_native(
        "QUANT",
        options,
        Box::new(|cc| Ok(Box::new(LinuxApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogs_match_and_have_icons() {
        let en = catalog(true);
        let cs = catalog(false);
        assert_eq!(en.len(), cs.len());
        assert_eq!(cs.len(), 103);
        let icons: HashMap<String, String> =
            serde_json::from_str(include_str!("../ui/icons.json")).unwrap();
        for t in &en {
            let c = cs.iter().find(|c| c.id == t.id).expect("catalog parity");
            assert_eq!(t.kind, c.kind, "{}", t.id);
            assert!(icons.contains_key(&t.id), "missing icon for {}", t.id);
        }
        assert!(en.iter().any(|t| t.id == "mega" && supported(t)));
        let linux = en.iter().filter(|t| supported(t)).count();
        assert!(linux >= 60, "only {linux} tools available on Linux");
    }

    #[test]
    fn transforms_match_windows_behaviour() {
        for (id, s, m, n, out) in [
            ("count", "a b", "", 0., "3 characters · 2 words · 1 line"),
            ("case", "a", "ABC", 0., "A"),
            ("lines", "a\nb\na", "Unique", 0., "a\nb"),
            ("b64", "YQ==", "Decode", 0., "a"),
            ("json", " [7] ", "Minify", 0., "[7]"),
            ("urlencode", "x& y", "Encode", 0., "x%26%20y"),
            ("color", "255,0,9", "", 0., "#FF0009 · rgb(255, 0, 9)"),
            (
                "percent",
                "300",
                "",
                1.,
                "1 % → 3\nDiscounted → 297\nIncreased → 303",
            ),
        ] {
            assert_eq!(transform(id, s, m, n, true).unwrap(), out, "{}", id);
        }
        assert_eq!(transform("password", "", "", 18., true).unwrap().len(), 18);
        assert!(
            transform("epoch", "0", "", 0., true)
                .unwrap()
                .contains("1970")
        );
        assert!(
            transform("units", "1", "MB", 0., true)
                .unwrap()
                .contains("1000 KB")
        );
        assert!(transform("b64", "??", "Decode", 0., true).is_none());
    }

    #[test]
    fn colours_and_formats() {
        assert_eq!(hex([255, 0, 9]), "#FF0009");
        assert_eq!(rgb("#88ccff"), Some([136, 204, 255]));
        assert_eq!(rgb("rgb(1, 2, 3)"), Some([1, 2, 3]));
        assert!(rgb("nope").is_none());
        assert_eq!(lum([255, 255, 255]), 1.0);
        assert!(mega_formats("mp4").starts_with("mp4"));
        assert!(mega_formats("png").starts_with("png"));
        assert_eq!(size_label(1500), "1.5 KB");
    }

    #[test]
    fn scroll_bars_reserve_a_gutter() {
        let ctx = Context::default();
        setup(&ctx);
        let scroll = ctx.style().spacing.scroll;
        assert!(scroll.floating_allocated_width >= scroll.bar_width);
        assert!(scroll.floating_allocated_width >= 10.0);
    }

    fn click_label(ctx: &Context, app: &mut LinuxApp, text: &str, min_x: f32) {
        let screen = egui::Rect::from_min_size(pos2(0., 0.), vec2(1040., 720.));
        let raw = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let out = ctx.run(raw(vec![]), |ctx| app.paint(ctx));
        let target = out
            .shapes
            .iter()
            .find_map(|clipped| {
                if let egui::epaint::Shape::Text(t) = &clipped.shape
                    && t.galley.text() == text
                {
                    let r = t.visual_bounding_rect();
                    (r.center().x >= min_x).then_some(r.center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("label {text:?} not found"));
        let _ = ctx.run(raw(vec![egui::Event::PointerMoved(target)]), |ctx| {
            app.paint(ctx)
        });
        let _ = ctx.run(
            raw(vec![egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }]),
            |ctx| app.paint(ctx),
        );
        let _ = ctx.run(
            raw(vec![egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }]),
            |ctx| app.paint(ctx),
        );
    }

    #[test]
    fn settings_language_switches() {
        let ctx = Context::default();
        let mut app = LinuxApp::create(&ctx);
        let dir = tempfile::tempdir().unwrap();
        app.p = Prefs {
            en: false,
            folder: dir.path().join("QUANT"),
            ..Default::default()
        };
        app.last = app.p.clone();
        app.reload_catalog();
        app.page = Page::Settings;
        click_label(&ctx, &mut app, "English", 200.);
        assert!(app.p.en, "Settings must switch to English");
        assert_eq!(app.items[0].title, catalog(true)[0].title);
        click_label(&ctx, &mut app, "Čeština", 200.);
        assert!(!app.p.en, "Settings must switch back to Czech");
        assert_eq!(app.items[0].title, catalog(false)[0].title);
        assert_eq!(app.p, app.last, "test must not persist preferences");
    }

    #[test]
    fn headless_ui_renders_every_page() {
        let ctx = Context::default();
        let mut app = LinuxApp::create(&ctx);
        let dir = tempfile::tempdir().unwrap();
        app.p.folder = dir.path().join("QUANT");
        app.p.en = true;
        app.last = app.p.clone();
        app.reload_catalog();
        let run = |app: &mut LinuxApp| ctx.run(Default::default(), |ctx| app.paint(ctx));
        let out = run(&mut app);
        assert!(!out.shapes.is_empty(), "start screen must draw");
        for i in 0..app.items.len() {
            let id = app.items[i].id.clone();
            app.select_tool(i);
            // The second frame also covers views that size themselves first.
            for _ in 0..2 {
                let out = run(&mut app);
                assert!(!out.shapes.is_empty(), "{id} must draw");
            }
        }
        app.select_tool(app.items.iter().position(|t| t.id == "json").unwrap());
        app.page = Page::Library;
        let out = run(&mut app);
        assert!(!out.shapes.is_empty(), "library must draw");
        app.page = Page::Settings;
        let out = run(&mut app);
        assert!(!out.shapes.is_empty(), "settings must draw");
    }

    #[test]
    fn interface_characters_have_glyphs() {
        let ctx = Context::default();
        fonts(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        let text = [
            include_str!("../ui/en.json"),
            include_str!("../ui/cs.json"),
            "●■○✓×☆★⇄‹›←→↑↓↶↷−…–„“∞",
        ]
        .concat();
        let missing: std::collections::BTreeSet<char> = text
            .chars()
            .filter(|c| !c.is_control())
            .filter(|c| !ctx.fonts(|f| f.has_glyph(&FontId::proportional(14.), *c)))
            .collect();
        assert!(missing.is_empty(), "no glyph for {missing:?}");
    }

    #[test]
    fn platform_tabs_filter_online_tools() {
        let ctx = Context::default();
        let mut app = LinuxApp::create(&ctx);
        app.p.en = true;
        app.last = app.p.clone();
        app.reload_catalog();
        app.category = Category::Online;
        for (idx, &(key, _)) in PLATFORMS.iter().enumerate() {
            app.p.group = idx;
            let ids: Vec<&str> = app
                .items
                .iter()
                .filter(|t| app.grid_visible(t))
                .map(|t| t.id.as_str())
                .collect();
            assert_eq!(ids.len(), 2, "platform {key}");
            assert!(ids.iter().all(|id| id.starts_with(key)), "{key}: {ids:?}");
        }
        app.p.group = 4;
        let out = ctx.run(Default::default(), |ctx| app.paint(ctx));
        assert!(
            out.shapes.iter().any(|s| matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text() == "Instagram")),
            "platform tab must be visible"
        );
        let shown: Vec<&str> = app
            .items
            .iter()
            .filter(|t| app.grid_visible(t))
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(shown, ["instagramvideo", "instagramaudio"]);
    }

    #[test]
    fn card_opens_a_tool_and_navigation_returns() {
        let ctx = Context::default();
        let mut app = LinuxApp::create(&ctx);
        app.p.en = true;
        app.last = app.p.clone();
        app.reload_catalog();
        click_label(&ctx, &mut app, "Clipping", 200.);
        assert_eq!(app.selected_id, "clipping");
        click_label(&ctx, &mut app, "Tools", 0.);
        assert!(app.selected.is_none());
        app.search = "json".into();
        click_label(&ctx, &mut app, "JSON formatter", 200.);
        assert_eq!(app.selected_id, "json");
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn every_catalog_tool_is_available() {
        let en = catalog(true);
        let missing: Vec<_> = en.iter().filter(|t| !supported(t)).map(|t| &t.id).collect();
        assert!(missing.is_empty(), "{missing:?}");
        assert_eq!(en.len(), 103);
    }

    #[test]
    fn every_catalog_letter_has_a_glyph() {
        let ctx = Context::default();
        setup(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        for t in catalog(true).iter().chain(&catalog(false)) {
            let text = format!("{}{}", t.title, t.sub);
            assert!(
                ctx.fonts(|f| f.has_glyphs(&FontId::proportional(14.), &text)),
                "{text}"
            );
        }
    }

    #[test]
    fn first_start_follows_the_system_language() {
        assert!(!english("cs_CZ.UTF-8") && !english("sk_SK.UTF-8"));
        assert!(english("en_US.UTF-8") && english("C.UTF-8") && english(""));
    }

    #[test]
    fn default_preferences_and_queries() {
        let p = Prefs::default();
        assert!(p.folder.ends_with("QUANT"));
        let en = catalog(true);
        let json = en.iter().find(|t| t.id == "json").unwrap();
        assert!(matches_query(json, "json"));
        assert!(matches_query(json, "formatter"));
        assert!(!matches_query(json, "video"));
    }
}
