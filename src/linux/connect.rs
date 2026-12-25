//! Phone tools through the local Node bridge.
//!
//! The phone connects over HTTPS to `ui/bridge.cjs` and pairs with a QR code
//! and an explicit desktop approval. Camera frames are shown locally for OBS as
//! a browser source, phone audio becomes a virtual microphone, touches go to a
//! virtual mouse, and the PC can send its sound, a monitor or clipboard text.
use super::{
    ACCENT, MUTED, RED, audio, clicker, colour, config_dir, input, phone, screen, tr,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use eframe::egui::{
    self, Button, ColorImage, ComboBox, Context, RichText, Sense, TextureHandle, TextureOptions,
    Ui, vec2,
};
use quant::engine::{self, Result, err};
use serde::{Deserialize, Serialize};
use serde_json::{Value as V, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::Ipv4Addr,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::Duration,
};

enum Event {
    Info(V),
    Error(String),
    Closed,
}

/// What a mode needs on this computer besides the bridge.
#[derive(Default)]
struct Local {
    screen: Option<colour::Output>,
    mic: Option<audio::VirtualMic>,
    player: Option<audio::Player>,
    pad: Option<input::Device>,
}
impl Local {
    fn open(mode: &str, screen: Option<colour::Output>) -> Result<Self> {
        let mut local = Self::default();
        match mode {
            "second" => local.screen = Some(screen.ok_or("Display")?),
            "touchpad" => local.pad = Some(input::Device::touchpad()?),
            "wifimic" => {
                let mic = audio::VirtualMic::open("QUANT-Phone")?;
                local.player = Some(audio::Player::open(&mic.sink)?);
                local.mic = Some(mic);
            }
            _ => {}
        }
        Ok(local)
    }
}

/// The page plays 16-bit stereo at 48 kHz in 40 ms blocks.
fn send_sound(live: &AtomicBool, tx: &mpsc::SyncSender<V>) -> Result<()> {
    let (_recorder, mut sound) = audio::record("@DEFAULT_MONITOR@", "s16le", 2)?;
    let mut block = [0u8; 7680];
    while live.load(SeqCst) {
        sound
            .read_exact(&mut block)
            .map_err(|_| "Sound capture stopped")?;
        let _ = tx.try_send(json!({"sound": B64.encode(block)}));
    }
    Ok(())
}
fn send_screen(live: &AtomicBool, tx: &mpsc::SyncSender<V>, out: &colour::Output) -> Result<()> {
    let mut frames = screen::Frames::open(out)?;
    while live.load(SeqCst) {
        let jpeg = frames.next().ok_or("Display capture stopped")?;
        let _ = tx.try_send(json!({"frame": B64.encode(jpeg)}));
    }
    Ok(())
}

struct Link {
    child: Child,
    // Removed together with the link, not whenever the reader thread ends.
    _mic: Option<audio::VirtualMic>,
    live: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
    tx: mpsc::SyncSender<V>,
    url: String,
    obs: String,
    qr: Option<qrcode::QrCode>,
    peer: String,
    browser: String,
    code: String,
    ready: bool,
    fingerprint: String,
    latest: Arc<Mutex<Option<(ColorImage, u64)>>>,
    fps: u64,
    preview: Option<TextureHandle>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.live.store(false, SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn camera(encoded: &str) -> Option<ColorImage> {
    let data = B64.decode(encoded).ok()?;
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(data), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1280);
    limits.max_image_height = Some(1280);
    limits.max_alloc = Some(24 << 20);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(480, 360).to_rgb8();
    Some(ColorImage::from_rgb(
        [image.width() as _, image.height() as _],
        &image,
    ))
}

fn watch_clipboard(live: Arc<AtomicBool>, tx: mpsc::SyncSender<V>) {
    let mut last = String::new();
    while live.load(SeqCst) {
        let mut value = arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .unwrap_or_default();
        if value.len() > 65536 {
            value.clear();
        }
        if value != last && tx.try_send(json!({"text": value})).is_ok() {
            last = value;
        }
        thread::sleep(Duration::from_millis(330));
    }
}

impl Link {
    fn start(
        ctx: Context,
        mode: &str,
        ip: &str,
        en: bool,
        bookmark: &str,
        mut local: Local,
    ) -> Result<Self> {
        let addr: Ipv4Addr = ip.parse().map_err(|_| "LAN")?;
        if !addr.is_private() && !addr.is_loopback() {
            return Err("LAN".into());
        }
        let dir = config_dir();
        let cert_path = dir.join("mobile-cert.pem");
        let key_path = dir.join("mobile-key.pem");
        let (cert, key) = if cert_path.is_file() || key_path.is_file() {
            (
                fs::read_to_string(&cert_path).map_err(err)?,
                fs::read_to_string(&key_path).map_err(err)?,
            )
        } else {
            let tls = rcgen::generate_simple_self_signed(vec![ip.into()]).map_err(err)?;
            (tls.cert.pem(), tls.key_pair.serialize_pem())
        };
        let config = json!({
            "ip": ip,
            "bookmark": bookmark,
            "portal": null,
            "mode": mode,
            "en": en,
            "cert": cert,
            "key": key,
            "html": include_str!("../../ui/mobile.html"),
        });
        let mut child = engine::hidden(Command::new(engine::tool("node.exe")))
            .env_remove("NODE_OPTIONS")
            .args(["-e", include_str!("../../ui/bridge.cjs")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "{} ({e})",
                    tr(
                        en,
                        "Nepodařilo se spustit Node.js.",
                        "Could not start Node.js."
                    )
                )
            })?;
        let mut writer = child.stdin.take().unwrap();
        let reader = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel::<V>(3);
        let (send, events) = mpsc::sync_channel(8);
        let live = Arc::new(AtomicBool::new(true));
        let active = live.clone();
        thread::spawn(move || {
            for msg in std::iter::once(config).chain(rx) {
                if !active.load(SeqCst) || writeln!(&mut writer, "{msg}").is_err() {
                    break;
                }
            }
        });
        let active = live.clone();
        let latest = Arc::new(Mutex::new(None));
        let slot = latest.clone();
        let to_node = tx.clone();
        let mic = local.mic.take();
        let mode = mode.to_owned();
        let repaint = ctx.clone();
        thread::spawn(move || {
            let mut ready = false;
            for line in BufReader::new(reader).lines().map_while(|r| r.ok()) {
                if !active.load(SeqCst) {
                    break;
                }
                let Ok(v) = serde_json::from_str::<V>(&line) else {
                    continue;
                };
                if v["ready"] == true && !ready {
                    ready = true;
                    if mode == "clipboard" {
                        let running = active.clone();
                        let relay = to_node.clone();
                        thread::spawn(move || watch_clipboard(running, relay));
                    }
                    if matches!(mode.as_str(), "speaker" | "second") {
                        let (running, relay, report) =
                            (active.clone(), to_node.clone(), send.clone());
                        let screen = local.screen.take();
                        thread::spawn(move || {
                            let result = match &screen {
                                Some(out) => send_screen(&running, &relay, out),
                                None => send_sound(&running, &relay),
                            };
                            if let Err(e) = result
                                && running.load(SeqCst)
                            {
                                let _ = report.try_send(Event::Error(e));
                            }
                        });
                    }
                }
                if ready {
                    if mode == "clipboard"
                        && let Some(s) = v["copy"].as_str()
                    {
                        if s.len() <= 65536 && active.load(SeqCst) {
                            let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(s));
                        }
                        continue;
                    }
                    if let Some(pad) = &mut local.pad
                        && v["input"].is_object()
                    {
                        if let Err(e) = input::remote(pad, &v["input"]) {
                            let _ = send.try_send(Event::Error(e));
                        }
                        continue;
                    }
                    if let Some(player) = &local.player
                        && let Some(s) = v["pcm"].as_str()
                    {
                        if let Ok(raw) = B64.decode(s) {
                            let _ = player.tx.try_send(
                                raw.chunks_exact(2)
                                    .map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.)
                                    .collect(),
                            );
                        }
                        continue;
                    }
                    if mode == "wificam"
                        && let Some(s) = v["jpeg"].as_str()
                    {
                        if let Some(img) = camera(s) {
                            *slot.lock().unwrap() =
                                Some((img, v["fps"].as_u64().unwrap_or_default()));
                            repaint.request_repaint();
                        }
                        continue;
                    }
                }
                if send.try_send(Event::Info(v)).is_err() {
                    break;
                }
                repaint.request_repaint();
            }
            active.store(false, SeqCst);
            let _ = send.try_send(Event::Closed);
            repaint.request_repaint();
        });
        Ok(Self {
            child,
            _mic: mic,
            live,
            events,
            tx,
            url: String::new(),
            obs: String::new(),
            fingerprint: String::new(),
            qr: None,
            peer: String::new(),
            browser: String::new(),
            code: String::new(),
            ready: false,
            latest,
            fps: 0,
            preview: None,
        })
    }

    fn poll(&mut self, ctx: &Context, en: bool) -> Result<()> {
        if let Some((img, fps)) = self.latest.lock().unwrap().take() {
            self.fps = fps;
            if let Some(tex) = self.preview.as_mut() {
                tex.set(img, TextureOptions::LINEAR);
            } else {
                self.preview = Some(ctx.load_texture("camera", img, TextureOptions::LINEAR));
            }
        }
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::Error(e) => return Err(e),
                Event::Closed => {
                    return Err(if self.url.is_empty() {
                        tr(en, "Síť není dostupná", "Network unavailable")
                    } else {
                        tr(en, "Relace skončila", "Session ended")
                    }
                    .into());
                }
                Event::Info(v) => {
                    if let Some(url) = v["url"].as_str() {
                        self.url = url.into();
                        self.qr = Some(qrcode::QrCode::new(url).map_err(err)?);
                        self.obs = v["obs"].as_str().unwrap_or_default().into();
                        self.fingerprint = v["fingerprint"].as_str().unwrap_or_default().into();
                    }
                    if let Some(code) = v["pair"].as_str() {
                        self.peer = v["ip"].as_str().unwrap_or_default().into();
                        self.browser = v["browser"].as_str().unwrap_or_default().into();
                        self.code = code.into();
                    }
                    if v["ready"] == true {
                        self.ready = true;
                        self.qr = None;
                    }
                    if v["clear"] == true {
                        self.preview = None;
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Default, Debug)]
#[serde(default)]
pub struct Settings {
    pub ip: String,
    pub bookmark: String,
    pub browser: String,
    pub screen: String,
}

#[derive(Default)]
pub struct Panel {
    screens: Option<Vec<colour::Output>>,
    devices: Vec<(String, String)>,
    scanned: bool,
    link: Option<Link>,
    message: String,
    shown: bool,
}

fn describe(en: bool, mode: &str) -> &'static str {
    match mode {
        "wificam" => tr(
            en,
            "V OBS přidej místní URL jako zdroj Prohlížeč a spusť virtuální kameru.",
            "Add the local URL as an OBS Browser source and start Virtual Camera.",
        ),
        "wifimic" if cfg!(target_os = "macos") => tr(
     en,
     "V aplikaci nebo hře vyber mikrofon „BlackHole 2ch“.",
     "Choose the \"BlackHole 2ch\" microphone in your app or game.",
        ),
        "wifimic" => tr(
            en,
            "V aplikaci nebo hře vyber mikrofon „QUANT-Phone“.",
            "Choose the \"QUANT-Phone\" microphone in your app or game.",
        ),
        "speaker" => tr(
            en,
            "Posílá zvuk počítače do telefonu.",
            "Sends this computer's sound to the phone.",
        ),
        "second" => tr(
            en,
            "Zobrazí vybraný monitor v telefonu. Nevytváří nový monitor.",
            "Shows the chosen monitor on the phone. It does not add a new monitor.",
        ),
        "touchpad" => tr(
            en,
            "Telefon ovládá myš, klávesnici a média tohoto počítače.",
            "The phone controls this computer's mouse, keyboard and media.",
        ),
        _ => tr(
            en,
            "Sdílí veškerý text schránky oběma směry včetně hesel. Před spuštěním schránku vyčisti.",
            "Shares all clipboard text both ways including passwords. Clear the clipboard before starting.",
        ),
    }
}

fn pairing(ui: &mut Ui, en: bool, qr: &qrcode::QrCode, url: &str, fingerprint: &str) {
    let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
    let width = ui.available_width();
    let side = (width * 0.43).clamp(130., 216.);
    let frame = ui
        .allocate_exact_size(vec2(width, side.max(144.)), Sense::hover())
        .0;
    let square = egui::Rect::from_min_size(frame.min, egui::Vec2::splat(side));
    phone::paint_code(ui, square, qr);
    let col = frame.with_min_x(square.right() + 10.);
    let mut notes = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(col)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    notes.spacing_mut().item_spacing.y = 5.;
    notes.label(t(
        "Na stejné Wi-Fi načti QR a ověř kód.",
        "Scan on the same Wi-Fi and match the code.",
    ));
    notes.colored_label(ACCENT, url.split('/').nth(2).unwrap_or_default());
    if notes
        .add_sized(
            [col.width(), 30.],
            Button::new(t("Kopírovat URL", "Copy URL")),
        )
        .clicked()
    {
        ui.ctx().copy_text(url.to_owned());
    }
    if notes.min_rect().bottom() > frame.bottom() {
        ui.add_space(notes.min_rect().bottom() - frame.bottom());
    }
    ui.add_space(4.);
    ui.colored_label(
        MUTED,
        t(
            "Použij důvěryhodnou Wi-Fi a ověř certifikát.",
            "Use trusted Wi-Fi and verify the certificate.",
        ),
    );
    ui.collapsing("SHA-256", |ui| {
        ui.add(egui::Label::new(fingerprint).wrap());
    });
}

impl Panel {
    pub fn active(&self) -> bool {
        self.link.is_some()
    }

    pub fn idle(&mut self) {
        if !self.shown {
            self.link = None;
        }
        self.shown = false;
    }

    pub fn poll(&mut self, ctx: &Context, en: bool) {
        let Some(link) = &mut self.link else { return };
        if let Err(e) = link.poll(ctx, en) {
            self.link = None;
            self.scanned = false;
            self.message = e;
        } else {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, mode: &str, settings: &mut Settings) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        self.shown = true;
        let width = ui.available_width();
        if self.link.is_some() {
            let mut stop = false;
            let mut allow_browser = None;
            {
                let link = self.link.as_mut().unwrap();
                ui.horizontal(|ui| {
                    if ui.button(t("Ukončit", "Stop")).clicked() {
                        stop = true;
                    }
                    let status = if link.ready {
                        format!("{} · {}", t("Připojeno", "Connected"), link.peer)
                    } else {
                        t("Párování", "Pairing").to_owned()
                    };
                    ui.colored_label(if link.ready { ACCENT } else { MUTED }, status);
                });
                if !link.ready && !link.code.is_empty() {
                    ui.heading(format!("{}   ·   {}", link.code, link.peer));
                    if !link.browser.is_empty() && settings.browser == link.browser {
                        ui.colored_label(
                            ACCENT,
                            t("Dříve použitý prohlížeč", "Previously used browser"),
                        );
                    }
                    ui.label(t(
                        "Ověř stejný kód v telefonu.",
                        "Match the code on your phone.",
                    ));
                    ui.colored_label(MUTED, describe(en, mode));
                    if ui
                        .add(Button::new(t("Povolit připojení", "Allow connection")))
                        .clicked()
                        && link.tx.try_send(json!({"allow": link.code})).is_ok()
                    {
                        allow_browser = Some(link.browser.clone());
                    }
                } else if let Some(qr) = &link.qr {
                    if !settings.bookmark.is_empty() {
                        ui.colored_label(
                            ACCENT,
                            t(
                                "Otevři uloženou záložku nebo načti QR.",
                                "Open your bookmark or scan the QR.",
                            ),
                        );
                    }
                    pairing(ui, en, qr, &link.url, &link.fingerprint);
                } else if link.ready {
                    if mode == "wificam" && !link.obs.is_empty() {
                        if ui
                            .button(t("Kopírovat URL pro OBS", "Copy OBS URL"))
                            .clicked()
                        {
                            ui.ctx().copy_text(link.obs.clone());
                        }
                        if link.fps > 0 {
                            ui.colored_label(ACCENT, format!("{} FPS", link.fps));
                        }
                        if let Some(tex) = &link.preview {
                            let sz = tex.size_vec2();
                            ui.image((tex.id(), sz * (width / sz.x).min(1.)));
                        }
                    }
                    ui.label(describe(en, mode));
                    ui.colored_label(
                        MUTED,
                        t(
                            "Odchod z nástroje relaci ukončí. Limit 2 hodiny.",
                            "Leaving the tool ends the session. Limit 2 hours.",
                        ),
                    );
                } else {
                    ui.spinner();
                }
            }
            if let Some(browser) = allow_browser {
                settings.browser = browser;
            }
            if stop {
                self.link = None;
            }
            return;
        }
        if !self.scanned {
            let (devices, ip) = phone::lan_devices(&settings.ip);
            self.devices = devices;
            settings.ip = ip;
            self.scanned = true;
        }
        ui.horizontal(|ui| {
            if self.devices.is_empty() {
                ui.colored_label(RED, t("Chybí místní síť", "No local network"));
            } else {
                let selected = self
                    .devices
                    .iter()
                    .find(|(id, _)| id == &settings.ip)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| settings.ip.clone());
                ComboBox::from_id_salt("mobile-lan")
                    .width((ui.available_width() - 90.).max(120.))
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (id, name) in &self.devices {
                            ui.selectable_value(&mut settings.ip, id.clone(), name);
                        }
                    });
            }
            if ui.button(t("Obnovit", "Refresh")).clicked() {
                self.scanned = false;
                self.screens = None;
                self.message.clear();
            }
        });
        if mode == "second" {
            let list = self.screens.get_or_insert_with(|| {
                if cfg!(test) {
                    Vec::new()
                } else {
                    colour::outputs()
                }
            });
            if !list.iter().any(|o| o.name == settings.screen)
                && let Some(first) = list.first()
            {
                settings.screen = first.name.clone();
            }
            ComboBox::from_id_salt("mobile-screen")
                .width(220.)
                .selected_text(&settings.screen)
                .show_ui(ui, |ui| {
                    for o in list {
                        let label = format!("{} · {}×{}", o.name, o.width, o.height);
                        ui.selectable_value(&mut settings.screen, o.name.clone(), label);
                    }
                });
        }
        ui.add_space(4.);
        ui.label(describe(en, mode));
        let mut remember = !settings.bookmark.is_empty();
        if ui
            .checkbox(
                &mut remember,
                t(
                    "Stejný odkaz pro mobilní nástroje",
                    "Reuse link for mobile tools",
                ),
            )
            .changed()
        {
            if remember {
                if settings.bookmark.is_empty() {
                    settings.bookmark = uuid::Uuid::new_v4().simple().to_string();
                }
            } else {
                settings.bookmark.clear();
                settings.browser.clear();
            }
        }
        if remember {
            if settings.bookmark.is_empty() {
                settings.bookmark = uuid::Uuid::new_v4().simple().to_string();
            }
            ui.colored_label(
                MUTED,
                t(
                    "Ulož si stránku v telefonu. Příště spusť nástroj a otevři záložku. Kód potvrď vždy. Vypnutím volby odkaz zrušíš.",
                    "Bookmark the page on your phone. Next time start the tool and open the bookmark. Always confirm the code. Uncheck to revoke the link.",
                ),
            );
        } else {
            settings.bookmark.clear();
            settings.browser.clear();
        }
        ui.add_space(6.);
        if ui.horizontal(|ui| ui
            .add_enabled(
                !self.devices.is_empty(),
                Button::new(
                    RichText::new(if remember {
                        t("Spustit párování", "Start pairing")
                    } else {
                        t("Vytvořit QR kód", "Create pairing QR")
                    })
                    .color(super::BG).family(super::bold_family()),
                ).fill(super::ACCENT)
                .min_size(vec2(width, 38.)),
            )).inner
            .clicked()
        {
            let ip = settings.ip.clone();
            if ip.parse::<Ipv4Addr>().is_err() {
                self.message = t("Vyber místní síť.", "Choose a local network.").into();
            } else {
                let screen = self
                    .screens
                    .iter()
                    .flatten()
                    .find(|o| o.name == settings.screen)
                    .cloned();
                let link = Local::open(mode, screen).and_then(|local| {
                    Link::start(ui.ctx().clone(), mode, &ip, en, &settings.bookmark, local)
                });
                match link {
                    Ok(link) => {
                        self.link = Some(link);
                        self.message.clear();
                        ui.ctx().request_repaint();
                    }
                    Err(e) => self.message = e,
                }
            }
        }
        if !self.message.is_empty() {
            ui.colored_label(RED, &self.message);
            if self.message.contains("/dev/") || self.message.contains("Accessibility") {
                clicker::setup_hint(ui, en);
            }
        }
        ui.add_space(6.);
        for (step, heading, hint) in [
            (
                "01",
                t("Připojení", "Connect"),
                t(
                    "Na stejné Wi-Fi otevři QR ve fotoaparátu telefonu. Vyber adresu své domácí sítě.",
                    "Use the same Wi-Fi and scan the QR with your phone camera. Choose your home network address.",
                ),
            ),
            (
                "02",
                t("Ověření", "Verify"),
                t(
                    "Ověř adresu a šestimístný kód. Povol jen svůj telefon. Relace se ukončí při odchodu z nástroje.",
                    "Match the address and six-digit code. Allow only your own phone. Leaving this tool stops the session.",
                ),
            ),
            (
                "03",
                t("Použití", "Use"),
                if mode == "wificam" {
                    t(
                        "Klepni na Spustit a povol přístup v telefonu. Prohlížeč může vyžadovat důvěryhodný certifikát HTTPS.",
                        "Tap Start and grant access on your phone. The browser may require a trusted HTTPS certificate.",
                    )
                } else if mode != "clipboard" {
                    describe(en, mode)
                } else {
                    t(
                        "Po zkopírování na PC klepni v telefonu na Kopírovat. Pro opačný směr použij spodní pole.",
                        "After copying on PC, tap Copy on the phone. Use the lower field for the other direction.",
                    )
                },
            ),
        ] {
            ui.horizontal(|ui| {
                ui.colored_label(ACCENT, step);
                ui.strong(heading);
            });
            ui.colored_label(MUTED, hint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn node_available() -> bool {
        Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn camera_decodes_jpeg() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image::RgbImage::from_pixel(
                640,
                480,
                image::Rgb([10, 20, 30]),
            ))
            .unwrap();
        let img = camera(&B64.encode(jpeg)).unwrap();
        assert_eq!(img.size, [480, 360]);
        assert!(camera("not an image").is_none());
    }

    #[test]
    fn bridge_starts_for_virtual_camera() {
        if !node_available() {
            return;
        }
        let ctx = Context::default();
        let mut link = Link::start(ctx.clone(), "wificam", "127.0.0.1", true, "", Local::default()).unwrap();
        let start = Instant::now();
        while link.url.is_empty() && start.elapsed() < Duration::from_secs(10) {
            link.poll(&ctx, true).unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(link.url.starts_with("https://127.0.0.1:"), "{}", link.url);
        assert!(link.obs.starts_with("http://127.0.0.1:"), "{}", link.obs);
        assert!(!link.fingerprint.is_empty());
        assert!(link.qr.is_some());
    }

    /// Plays the phone with curl: pairs, gets approved and moves real data.
    #[test]
    #[ignore = "Uses the running sound server and captures the first monitor"]
    fn phone_receives_sound_and_screen_and_sends_voice() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        let phone = |base: &str, action: &str, body: Option<&[u8]>| -> Vec<u8> {
            let origin = base.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
            let mut child = Command::new("curl")
                .args(["-ksS", "--max-time", "5", "-X", "POST", "-H"])
                .args([&format!("Origin: {origin}"), "-H", &format!("X-Quant: {ID}")])
                .args(["--data-binary", "@-", &format!("{base}{action}")])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut pipe = child.stdin.take().unwrap();
            pipe.write_all(body.unwrap_or_default()).unwrap();
            drop(pipe);
            child.wait_with_output().unwrap().stdout
        };
        let ctx = Context::default();
        for mode in ["speaker", "second", "wifimic"] {
            if mode == "second" && cfg!(target_os = "macos") {
  continue;
     }
            let local = Local::open(mode, colour::outputs().first().cloned()).unwrap();
            let mic = audio::inputs_of_quant();
            let mut link = Link::start(ctx.clone(), mode, "127.0.0.1", true, "", local).unwrap();
            let start = Instant::now();
            let mut poll = |link: &mut Link, done: &dyn Fn(&Link) -> bool| {
                while !done(link) {
                    link.poll(&ctx, true).unwrap();
                    assert!(start.elapsed() < Duration::from_secs(25), "{mode}");
                    thread::sleep(Duration::from_millis(20));
                }
            };
            poll(&mut link, &|l| !l.url.is_empty());
            let url = link.url.clone();
            let code = String::from_utf8(phone(&url, "pair", None)).unwrap();
            // Nothing is shared before the desktop approves.
            assert!(phone(&url, "get", None).is_empty());
            poll(&mut link, &|l| !l.code.is_empty());
            assert_eq!(link.code, code);
            link.tx.send(json!({"allow": code})).unwrap();
            poll(&mut link, &|l| l.ready);
            if mode == "wifimic" {
                assert_eq!(mic.len(), 1);
                let (_rec, mut heard) = audio::record(&mic[0], "s16le", 1).unwrap();
                let tone: Vec<u8> = (0..4800)
                    .flat_map(|i| (((i as f32 * 0.0576).sin() * 16000.) as i16).to_le_bytes())
                    .collect();
                for _ in 0..12 {
                    phone(&url, "put", Some(&tone));
                }
                let mut raw = vec![0u8; 48000];
                heard.read_exact(&mut raw).unwrap();
                let peak = raw
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
                    .max();
                assert!(peak.unwrap() > 12000, "{peak:?}");
            } else {
                let mut data = Vec::new();
                while data.len() < 4 && start.elapsed() < Duration::from_secs(20) {
                    data = phone(&url, "get", None);
                    thread::sleep(Duration::from_millis(60));
                }
                if mode == "second" {
                    let img = image::load_from_memory(&data).unwrap();
                    assert!(img.width() <= 1440 && img.height() > 100);
                } else {
                    assert_eq!(data.len() % 7680, 0);
                    assert!(!data.is_empty());
                }
            }
        }
        assert!(audio::inputs_of_quant().is_empty());
    }
}
