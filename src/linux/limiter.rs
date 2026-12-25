//! Limiter: caps the download speed of one app.
//!
//! A small root helper, started through pkexec, looks up which local ports
//! belong to the app and lets nftables drop packets above the limit; TCP then
//! settles at that speed. Matching ports covers downloads that are already
//! running, which a cgroup would miss: sockets keep the cgroup they were
//! created in. The helper removes its rules when its input closes, which also
//! happens if QUANT crashes.
use super::{ACCENT, MUTED, RED, TEXT, tr};
use eframe::egui::{Button, DragValue, RichText, ScrollArea, TextEdit, Ui, vec2};
use quant::engine::{Result, err};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

pub const ARGUMENT: &str = "--limiter-worker";
const RATES: std::ops::RangeInclusive<u64> = 12_500..=1_250_000_000;

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    kbps: u32,
    megabytes: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            kbps: 25000,
            megabytes: false,
        }
    }
}
impl Settings {
    fn rate(&self) -> u64 {
        u64::from(self.kbps.clamp(100, 10_000_000)) * 125
    }
    fn divisor(&self) -> f64 {
        if self.megabytes { 8000. } else { 1000. }
    }
}

// ---------------------------------------------------------------------------
// Processes

/// All processes of one program. Wine programs share an executable, so those
/// are told apart by their name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Target {
    name: String,
    exe: String,
}
fn target(pid: u32) -> Option<Target> {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let exe = exe
        .to_string_lossy()
        .trim_end_matches(" (deleted)")
        .to_owned();
    let file = Path::new(&exe).file_name()?.to_string_lossy().into_owned();
    let name = if file.starts_with("wine") {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()?
            .trim()
            .to_owned()
    } else {
        file
    };
    Some(Target { name, exe })
}
fn processes(uid: u32) -> Vec<(u32, Target)> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            (e.metadata().ok()?.uid() == uid)
                .then(|| target(pid))
                .flatten()
                .map(|t| (pid, t))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Root helper

type Ports = BTreeSet<(u8, u16)>;

fn ruleset(table: &str, rate: u64) -> String {
    // Room for 100 ms of traffic keeps TCP from collapsing on short bursts.
    let burst = (rate / 10).max(30_000);
    let app = format!("add rule inet {table} input iif != \"lo\" meta l4proto . th dport @ports");
    format!(
        "add table inet {table}\n\
         add counter inet {table} seen\n\
         add counter inet {table} dropped\n\
         add set inet {table} ports {{ type inet_proto . inet_service; }}\n\
         add chain inet {table} input {{ type filter hook input priority 0; policy accept; }}\n\
         flush chain inet {table} input\n\
         {app} counter name seen\n\
         {app} limit rate over {rate} bytes/second burst {burst} bytes counter name dropped drop\n"
    )
}
fn port_update(table: &str, ports: &Ports) -> String {
    let mut text = format!("flush set inet {table} ports\n");
    if !ports.is_empty() {
        let list: Vec<_> = ports.iter().map(|(l4, p)| format!("{l4} . {p}")).collect();
        text += &format!("add element inet {table} ports {{ {} }}\n", list.join(", "));
    }
    text
}
/// Local port and inode of each row in /proc/net/{tcp,udp}{,6}.
fn sockets(text: &str) -> impl Iterator<Item = (u64, u16)> + '_ {
    text.lines().skip(1).filter_map(|l| {
        let mut f = l.split_whitespace();
        let port = f.nth(1)?.rsplit(':').next()?;
        Some((f.nth(7)?.parse().ok()?, u16::from_str_radix(port, 16).ok()?))
    })
}
/// Ports in use by the app, or None once all its processes are gone.
fn ports(uid: u32, want: &Target) -> Option<Ports> {
    let mut running = false;
    let mut inodes = HashSet::new();
    for (pid, _) in processes(uid).into_iter().filter(|p| p.1 == *want) {
        running = true;
        for fd in fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(link) = fs::read_link(fd.path())
                && let Some(n) = link.to_str().and_then(|l| l.strip_prefix("socket:["))
                && let Ok(n) = n.trim_end_matches(']').parse::<u64>()
            {
                inodes.insert(n);
            }
        }
    }
    let mut found = Ports::new();
    for (file, l4) in [("tcp", 6), ("tcp6", 6), ("udp", 17), ("udp6", 17)] {
        let text = fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default();
        found.extend(
            sockets(&text)
                .filter(|s| s.1 != 0 && inodes.contains(&s.0))
                .map(|s| (l4, s.1)),
        );
    }
    running.then_some(found)
}
fn nft(script: &str) -> Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("nft: {e}"))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .map_err(err)?;
    let out = child.wait_with_output().map_err(err)?;
    if out.status.success() {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&out.stderr);
        Err(format!("nft: {}", text.lines().next().unwrap_or_default()))
    }
}
/// Bytes that reached the app.
fn passed(table: &str) -> Option<u64> {
    let out = Command::new("nft")
        .args(["-j", "list", "counters", "table", "inet", table])
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let count = |name: &str| {
        v["nftables"]
            .as_array()?
            .iter()
            .find(|c| c["counter"]["name"] == name)?["counter"]["bytes"]
            .as_u64()
    };
    Some(count("seen")?.saturating_sub(count("dropped")?))
}

struct Table(String);
impl Drop for Table {
    fn drop(&mut self) {
        let _ = nft(&format!("delete table inet {}\n", self.0));
    }
}

/// `--limiter-worker <bytes per second> <executable> <name>`, as root. New
/// limits arrive on stdin, transferred bytes go to stdout.
pub fn worker(args: &[String]) -> i32 {
    match serve(args) {
        Ok(()) => 0,
        Err(e) => {
            println!("error {e}");
            1
        }
    }
}
fn serve(args: &[String]) -> Result<()> {
    let [rate, exe, name] = args else {
        return Err("arguments".into());
    };
    let valid = |s: &str| s.parse::<u64>().ok().filter(|r| RATES.contains(r));
    let mut rate = valid(rate).ok_or("rate")?;
    // Only processes of the user who approved the prompt can be limited.
    let uid = ["PKEXEC_UID", "SUDO_UID"]
        .iter()
        .find_map(|k| std::env::var(k).ok()?.parse::<u32>().ok())
        .ok_or("Start this through QUANT")?;
    // Closing stdin is the only way to stop, so cleanup always runs.
    // SAFETY: ignoring signals has no preconditions.
    unsafe {
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE] {
            libc::signal(s, libc::SIG_IGN);
        }
    }
    let want = Target {
        name: name.clone(),
        exe: exe.clone(),
    };
    let mut known = ports(uid, &want).ok_or("gone")?;
    let table = Table(format!("quant_limiter_{}", std::process::id()));
    nft(&(ruleset(&table.0, rate) + &port_update(&table.0, &known)))?;
    let mut reported = Instant::now();
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    loop {
        let mut fd = libc::pollfd {
            fd: stdin.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut fd, 1, 200) } > 0 {
            // Read past the std buffer: it would hide queued limits from poll.
            let mut buf = [0u8; 256];
            // SAFETY: the buffer is valid for its whole length.
            let n = unsafe { libc::read(stdin.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                return Ok(());
            }
            let text = String::from_utf8_lossy(&buf[..n as usize]);
            if let Some(next) = text.lines().rev().find_map(valid)
                && next != rate
            {
                rate = next;
                nft(&ruleset(&table.0, rate))?;
            }
        }
        let now = ports(uid, &want).ok_or("gone")?;
        if now != known {
            nft(&port_update(&table.0, &now))?;
            known = now;
        }
        if reported.elapsed() < Duration::from_millis(500) {
            continue;
        }
        reported = Instant::now();
        if let Some(n) = passed(&table.0)
            && writeln!(out, "bytes {n}")
                .and_then(|_| out.flush())
                .is_err()
        {
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------------------
// Window

#[derive(Default)]
struct Live {
    bytes: Option<(u64, Instant)>,
    speed: VecDeque<f64>,
    ended: Option<String>,
}
struct Session {
    child: Child,
    // Closing it stops the helper; root processes cannot be killed from here.
    input: Option<ChildStdin>,
    live: Arc<Mutex<Live>>,
    rate: u64,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.input = None;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Session {
    fn start(t: &Target, rate: u64, ctx: eframe::egui::Context) -> Result<Self> {
        // Root cannot read a user's AppImage mount, only the image itself.
        let program = std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .map_or_else(std::env::current_exe, Ok)
            .map_err(err)?;
        let mut child = Command::new("pkexec")
            .arg(program)
            .args([ARGUMENT, &rate.to_string(), &t.exe, &t.name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("pkexec: {e}"))?;
        let input = child.stdin.take();
        let output = child.stdout.take().unwrap();
        let live = Arc::new(Mutex::new(Live::default()));
        let state = live.clone();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(|l| l.ok()) {
                let mut s = state.lock().unwrap();
                if let Some(n) = line.strip_prefix("bytes ").and_then(|n| n.parse().ok()) {
                    let now = Instant::now();
                    if let Some((before, at)) = s.bytes {
                        let speed = (n as f64 - before as f64) / (now - at).as_secs_f64();
                        s.speed.push_back(speed.max(0.));
                        if s.speed.len() > 120 {
                            s.speed.pop_front();
                        }
                    }
                    s.bytes = Some((n, now));
                } else if let Some(e) = line.strip_prefix("error ") {
                    s.ended = Some(e.to_owned());
                }
                ctx.request_repaint();
            }
            let mut s = state.lock().unwrap();
            let denied = s.bytes.is_none();
            s.ended
                .get_or_insert_with(|| if denied { "denied" } else { "stopped" }.into());
            ctx.request_repaint();
        });
        Ok(Self {
            child,
            input,
            live,
            rate,
        })
    }
}

#[derive(Default)]
pub struct Panel {
    session: Option<Session>,
    list: Option<BTreeMap<Target, usize>>,
    chosen: Option<Target>,
    search: String,
    message: String,
}
impl Panel {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }

    fn graph(ui: &mut Ui, speed: &VecDeque<f64>, limit: f64) {
        let (r, _) = ui.allocate_exact_size(
            vec2(ui.available_width(), 110.),
            eframe::egui::Sense::hover(),
        );
        let p = ui.painter_at(r);
        p.rect_filled(r, 7, super::PANEL);
        let top = speed.iter().copied().fold(limit * 1.25, f64::max);
        let y = |v: f64| r.bottom() - (v / top) as f32 * r.height();
        p.hline(r.x_range(), y(limit), (1.0_f32, RED));
        let points: Vec<_> = speed
            .iter()
            .enumerate()
            .map(|(i, v)| eframe::egui::pos2(r.left() + r.width() * i as f32 / 119., y(*v)))
            .collect();
        p.add(eframe::egui::Shape::line(points, (2.0_f32, ACCENT)));
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, s: &mut Settings) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        s.kbps = s.kbps.clamp(100, 10_000_000);
        if let Some(e) = self
            .session
            .as_ref()
            .and_then(|x| x.live.lock().unwrap().ended.clone())
        {
            self.session = None;
            self.message = match e.as_str() {
                "denied" => t("Spuštění nebylo potvrzeno.", "Launch was not approved.").into(),
                "gone" => t(
                    "Vybraný program skončil. Vyber jiný.",
                    "The selected program exited. Choose another.",
                )
                .into(),
                _ => e,
            };
        }
        let k = s.divisor();
        ui.horizontal(|ui| {
            ui.label(t("Limit stahování", "Download limit"));
            let mut n = f64::from(s.kbps) / k;
            if ui
                .add(
                    DragValue::new(&mut n)
                        .range(100. / k..=10_000_000. / k)
                        .speed(0.1)
                        .max_decimals(3),
                )
                .changed()
            {
                s.kbps = (n * k).round() as u32;
            }
            ui.selectable_value(&mut s.megabytes, false, "Mb/s");
            ui.selectable_value(&mut s.megabytes, true, "MB/s");
        });
        ui.horizontal(|ui| {
            for preset in [5u32, 10, 25, 50, 100] {
                let kbps = preset * k as u32;
                if ui
                    .selectable_label(s.kbps == kbps, preset.to_string())
                    .clicked()
                {
                    s.kbps = kbps;
                }
            }
        });
        ui.add_space(6.);
        if let Some(x) = &mut self.session {
            if x.rate != s.rate()
                && let Some(pipe) = &mut x.input
                && writeln!(pipe, "{}", s.rate()).is_ok()
            {
                x.rate = s.rate();
            }
            let name = self.chosen.as_ref().map_or("", |c| &c.name);
            ui.label(RichText::new(name).strong().color(TEXT));
            let live = x.live.lock().unwrap();
            if live.bytes.is_none() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(t(
                        "Čekám na potvrzení správce…",
                        "Waiting for admin approval…",
                    ));
                });
            } else {
                let now = live.speed.back().copied().unwrap_or(0.) / 125. / k;
                ui.colored_label(
                    ACCENT,
                    format!("{now:.2} {}", if s.megabytes { "MB/s" } else { "Mb/s" }),
                );
                Self::graph(ui, &live.speed, s.rate() as f64);
            }
            drop(live);
            if ui
                .horizontal(|ui| {
                    ui.add(
                        Button::new(t("Vypnout limit", "Stop limiting")).min_size(vec2(170., 36.)),
                    )
                })
                .inner
                .clicked()
            {
                self.session = None;
            }
            ui.colored_label(
                MUTED,
                t(
                    "Limit se vypne při ukončení QUANT.",
                    "The limit stops when QUANT exits.",
                ),
            );
            return;
        }
        if self.list.is_none() {
            // SAFETY: getuid cannot fail.
            let uid = unsafe { libc::getuid() };
            let mut list = BTreeMap::new();
            for (_, p) in processes(uid) {
                *list.entry(p).or_insert(0) += 1;
            }
            self.list = Some(list);
        }
        if ui
            .horizontal(|ui| {
                ui.add_enabled(
                    self.chosen.is_some(),
                    Button::new(
                        RichText::new(t("Zapnout limit", "Start limiting"))
                            .color(super::BG)
                            .family(super::bold_family()),
                    )
                    .fill(super::ACCENT)
                    .min_size(vec2(170., 36.)),
                )
            })
            .inner
            .clicked()
            && let Some(c) = &self.chosen
        {
            self.message.clear();
            match Session::start(c, s.rate(), ui.ctx().clone()) {
                Ok(x) => self.session = Some(x),
                Err(e) => self.message = e,
            }
        }
        if !self.message.is_empty() {
            ui.colored_label(RED, &self.message);
        }
        ui.colored_label(
            MUTED,
            t(
                "Vyžaduje nftables a souhlas správce.",
                "Requires nftables and admin approval.",
            ),
        );
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.search)
                    .margin(eframe::egui::Margin::symmetric(9, 7))
                    .desired_width(240.)
                    .hint_text(t("Hledat program", "Find a program")),
            );
            if ui.button(t("Obnovit", "Refresh")).clicked() {
                self.list = None;
            }
        });
        let query = self.search.to_lowercase();
        ScrollArea::vertical().id_salt("processes").show(ui, |ui| {
            for (p, n) in self.list.iter().flatten() {
                if !p.name.to_lowercase().contains(&query) {
                    continue;
                }
                let text = if *n > 1 {
                    format!("{}  ×{n}", p.name)
                } else {
                    p.name.clone()
                };
                if ui
                    .selectable_label(self.chosen.as_ref() == Some(p), text)
                    .on_hover_text(&p.exe)
                    .clicked()
                {
                    self.chosen = Some(p.clone());
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_and_rules() {
        let mut s = Settings::default();
        assert_eq!(s.rate(), 3_125_000);
        s.megabytes = true;
        assert_eq!(s.kbps as f64 / s.divisor(), 3.125);
        let r = ruleset("t", 250_000);
        assert!(r.contains("limit rate over 250000 bytes/second burst 30000 bytes"));
        let set = port_update("t", &Ports::from([(6, 443), (17, 5000)]));
        assert!(set.contains("{ 6 . 443, 17 . 5000 }"));
        assert!(!port_update("t", &Ports::new()).contains("add element"));
        let row = "  sl  local\n   0: 0100007F:1F9B 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 98765 1\n";
        assert_eq!(sockets(row).collect::<Vec<_>>(), [(98765, 8091)]);
    }

    #[test]
    fn finds_own_process_and_rejects_bad_arguments() {
        let uid = unsafe { libc::getuid() };
        // The limiter reads /proc and is not offered on macOS.
        if cfg!(target_os = "linux") {
            assert!(processes(uid).iter().any(|p| p.0 == std::process::id()));
        }
        assert!(serve(&["1".into(), "/x".into(), "x".into()]).is_err());
        assert!(serve(&[]).is_err());
    }
}
