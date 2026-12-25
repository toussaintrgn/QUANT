//! Recording, Clipping and Screenshot.
//!
//! Video goes through gpu-screen-recorder, which encodes on the GPU and keeps
//! the instant replay in memory on both X11 and Wayland. X11 sessions without
//! it fall back to FFmpeg. One thread owns the recorder processes, so global
//! shortcuts and `quant-linux --trigger` work while the window is hidden.
use super::{ACCENT, MUTED, RED, copy_image, input, tr, vision};
use eframe::egui::{Button, ComboBox, Context, DragValue, RichText, Sense, TextEdit, Ui, vec2};
use quant::{
    engine::{self, Result, err},
    system,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const SEGMENT: u32 = 2;
pub const ACTIONS: [&str; 4] = ["record", "replay", "clip", "screenshot"];

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    /// Monitor name, or "portal" to choose in the desktop's own dialog.
    pub target: String,
    pub fps: u32,
    pub height: u32,
    pub quality: String,
    pub seconds: u32,
    pub cursor: bool,
    pub system: bool,
    pub mic: bool,
    pub auto_clips: bool,
    pub delay: u32,
    pub copy: bool,
    /// Recording, replay, save clip, screenshot. Same defaults as on Windows.
    pub keys: [String; 4],
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            target: String::new(),
            fps: 60,
            height: 0,
            quality: "very_high".into(),
            seconds: 30,
            cursor: true,
            system: true,
            mic: false,
            auto_clips: false,
            delay: 0,
            copy: true,
            keys: [
                "Ctrl+Alt+F9".into(),
                "Ctrl+Alt+F8".into(),
                "Ctrl+Alt+F10".into(),
                String::new(),
            ],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Backend {
    Gsr,
    /// FFmpeg, through x11grab or AVFoundation on macOS.
    X11,
}
fn on_path(name: &str) -> bool {
    let p = engine::tool(name);
    p.is_absolute()
        || std::env::var_os("PATH")
            .is_some_and(|v| std::env::split_paths(&v).any(|d| d.join(name).is_file()))
}
fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}
fn backend() -> Option<Backend> {
    if cfg!(target_os = "macos") {
        on_path("ffmpeg").then_some(Backend::X11)
    } else if on_path("gpu-screen-recorder") {
        Some(Backend::Gsr)
    } else if !wayland() && std::env::var_os("DISPLAY").is_some() && on_path("ffmpeg") {
        Some(Backend::X11)
    } else {
        None
    }
}

fn parse_targets(text: &str) -> Vec<(String, (u32, u32))> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split('|');
            let name = parts.next()?.trim();
            if name.is_empty() || name == "region" || name == "focused" || name.starts_with('/') {
                return None;
            }
            let size = parts
                .next()
                .and_then(|s| s.split_once('x'))
                .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                .unwrap_or_default();
            Some((name.to_owned(), size))
        })
        .collect()
}
fn targets() -> Vec<(String, (u32, u32))> {
    if backend() != Some(Backend::Gsr) {
        return vec![("desktop".into(), (0, 0))];
    }
    engine::hidden(Command::new(engine::tool("gpu-screen-recorder")))
        .arg("--list-capture-options")
        .stderr(Stdio::null())
        .output()
        .map(|o| parse_targets(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

fn gsr_args(s: &Settings, target: &str, replay: bool, out: &Path) -> Vec<String> {
    let mut a: Vec<String> = [
        "-w",
        target,
        "-f",
        &s.fps.to_string(),
        "-q",
        &s.quality,
        "-cursor",
        if s.cursor { "yes" } else { "no" },
        "-ac",
        "aac",
        "-fallback-cpu-encoding",
        "yes",
        "-c",
        "mp4",
    ]
    .map(str::to_owned)
    .into();
    if s.height > 0 {
        // A limit, not a stretch: the recorder keeps the aspect ratio.
        a.extend(["-s".into(), format!("{}x{}", s.height * 4, s.height)]);
    }
    if target == "portal" {
        a.extend(["-restore-portal-session".into(), "yes".into()]);
    }
    let audio: Vec<&str> = [(s.system, "default_output"), (s.mic, "default_input")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    if !audio.is_empty() {
        a.extend(["-a".into(), audio.join("|")]);
    }
    if replay {
        a.extend(["-r".into(), s.seconds.to_string()]);
    }
    a.extend(["-o".into(), out.to_string_lossy().into_owned()]);
    a
}

fn x11_args(s: &Settings, replay: bool, out: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-y"]
        .map(str::to_owned)
        .into();
    let mut add = |list: &[&str]| a.extend(list.iter().map(|s| s.to_string()));
    let fps = s.fps.to_string();
    if cfg!(target_os = "macos") {
        let input = format!("Capture screen 0:{}", if s.mic { "default" } else { "none" });
        add(&["-f", "avfoundation", "-pixel_format", "nv12"]);
        add(&["-framerate", &fps]);
        add(&["-capture_cursor", if s.cursor { "1" } else { "0" }]);
        add(&["-i", &input]);
        // FFmpeg takes the microsecond clock for the frame rate and repeats frames.
        add(&["-r", &fps]);
    } else {
        add(&["-f", "x11grab", "-framerate", &fps]);
        add(&["-draw_mouse", if s.cursor { "1" } else { "0" }]);
        let screen = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
        add(&["-i", &screen]);
        let audio: Vec<&str> = [(s.system, "@DEFAULT_MONITOR@"), (s.mic, "@DEFAULT_SOURCE@")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect();
        for name in &audio {
            add(&["-f", "pulse", "-i", name]);
        }
        if audio.len() == 2 {
            add(&["-filter_complex", "[1:a][2:a]amix=normalize=0[a]"]);
            add(&["-map", "0:v", "-map", "[a]"]);
        }
    }
    if s.height > 0 {
        add(&["-vf", &format!("scale=-2:'min({},ih)'", s.height)]);
    } else {
        // yuv420p needs even dimensions.
        add(&["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2"]);
    }
    let crf = match s.quality.as_str() {
        "medium" => "28",
        "high" => "24",
        "ultra" => "16",
        _ => "20",
    };
    add(&["-c:v", "libx264", "-preset", "veryfast", "-crf", crf]);
    add(&["-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k"]);
    if replay {
        let keep = (s.seconds.div_ceil(SEGMENT) + 2).to_string();
        let step = SEGMENT.to_string();
        add(&["-force_key_frames", &format!("expr:gte(t,n_forced*{step})")]);
        add(&["-f", "segment", "-segment_time", &step]);
        add(&["-segment_wrap", &keep, "-segment_list_size", &keep]);
        add(&["-segment_list_type", "flat", "-segment_format", "mpegts"]);
        add(&["-segment_list", &out.join("list.txt").to_string_lossy()]);
        add(&[&out.join("%04d.ts").to_string_lossy()]);
    } else {
        add(&[&out.to_string_lossy()]);
    }
    a
}

fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string()
}
/// A free name in the matching library folder.
fn output(folder: &Path, sub: &str, kind: &str, ext: &str) -> Result<PathBuf> {
    let dir = folder.join(sub);
    fs::create_dir_all(&dir).map_err(err)?;
    let base = format!("QUANT {kind} {}", stamp());
    (1..1000)
        .map(|n| {
            dir.join(if n == 1 {
                format!("{base}.{ext}")
            } else {
                format!("{base} ({n}).{ext}")
            })
        })
        .find(|p| !p.exists())
        .ok_or_else(|| "exists".into())
}

/// Stops the recorder when QUANT crashes, because macOS has no parent death
/// signal. The shell waits on a pipe that closes together with the app.
#[cfg(target_os = "macos")]
struct Guard(Child);
#[cfg(target_os = "macos")]
impl Guard {
    fn new(pid: u32) -> Result<Self> {
        const SCRIPT: &str = "read -r _; kill -INT $1; for i in 1 2 3 4 5 6 7 8 9 10; do sleep 1; kill -0 $1 || exit; done; kill -KILL $1";
        Command::new("/bin/sh")
            .args(["-c", SCRIPT, "quant-guard", &pid.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Self)
            .map_err(err)
    }
}
#[cfg(target_os = "macos")]
impl Drop for Guard {
    fn drop(&mut self) {
        // Killed before its pipe closes, so it never signals a reused pid.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Job {
    child: Child,
    backend: Backend,
    out: PathBuf,
    since: Instant,
    log: Arc<Mutex<Vec<String>>>,
    // Segments of the FFmpeg replay.
    dir: Option<tempfile::TempDir>,
    #[cfg(target_os = "macos")]
    _guard: Guard,
}
impl Job {
    fn signal(&self, signal: i32) {
        // SAFETY: the child is still owned and not yet waited for.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }
    fn last_error(&self) -> String {
        let log = self.log.lock().unwrap();
        log.iter()
            .rev()
            .find(|l| l.to_lowercase().contains("error"))
            .or(log.last())
            .cloned()
            .unwrap_or_else(|| "The recorder stopped".into())
            .chars()
            .take(300)
            .collect()
    }
    /// Let the recorder finish the file; only then force it.
    fn finish(mut self) -> Result<PathBuf> {
        self.signal(libc::SIGINT);
        let start = Instant::now();
        loop {
            if self.child.try_wait().map_err(err)?.is_some() {
                break;
            }
            if start.elapsed() > Duration::from_secs(20) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if fs::metadata(&self.out).is_ok_and(|m| m.is_dir() || m.len() > 0) {
            Ok(self.out.clone())
        } else {
            Err(self.last_error())
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Default, Clone)]
struct Status {
    recording: Option<Instant>,
    replay: Option<Instant>,
    saving: bool,
    good: bool,
    message: String,
    saved: Option<PathBuf>,
}

#[derive(Clone, Default)]
struct Shared {
    settings: Settings,
    folder: PathBuf,
    en: bool,
}

enum Order {
    Do(usize),
    Saved(PathBuf),
    Quit(mpsc::Sender<()>),
}

pub struct Hub {
    tx: mpsc::Sender<Order>,
    status: Arc<Mutex<Status>>,
    shared: Arc<Mutex<Shared>>,
    keys: Option<([String; 4], Result<input::Watcher>)>,
    targets: Option<Vec<(String, (u32, u32))>>,
}

struct Engine {
    ctx: Context,
    tx: mpsc::Sender<Order>,
    status: Arc<Mutex<Status>>,
    shared: Arc<Mutex<Shared>>,
    record: Option<Job>,
    replay: Option<Job>,
}

impl Engine {
    fn spawn(&self, replay: bool) -> Result<Job> {
        let Shared {
            settings: s,
            folder,
            en,
        } = self.shared.lock().unwrap().clone();
        let backend = backend().ok_or(tr(
            en,
            "Nainstaluj gpu-screen-recorder. Bez něj funguje nahrávání jen v X11 s FFmpeg.",
            "Install gpu-screen-recorder. Without it recording only works on X11 with FFmpeg.",
        ))?;
        #[cfg(target_os = "macos")]
        super::vision::screen_access()?;
        // A second AVFoundation screen capture hangs while the first one runs.
        if cfg!(target_os = "macos") && (self.record.is_some() || self.replay.is_some()) {
            return Err(tr(
                en,
                "Na macOS nejde nahrávat a mít zapnuté klipy zároveň. Nejdřív vypni to druhé.",
                "On macOS, recording and clips cannot run together. Turn the other one off first.",
            )
            .into());
        }
        let mut dir = None;
        let out = if !replay {
            output(&folder, "Recordings", "Recording", "mp4")?
        } else if backend == Backend::Gsr {
            let clips = folder.join("Clips");
            fs::create_dir_all(&clips).map_err(err)?;
            clips
        } else {
            let tmp = tempfile::Builder::new()
                .prefix("quant-replay-")
                .tempdir()
                .map_err(err)?;
            let path = tmp.path().to_owned();
            dir = Some(tmp);
            path
        };
        let (program, args) = match backend {
            Backend::Gsr => {
                let list = targets();
                // Fall back when the saved monitor is unplugged.
                let target = list
                    .iter()
                    .find(|t| t.0 == s.target)
                    .or(list.first())
                    .map(|t| t.0.clone())
                    .ok_or("gpu-screen-recorder: no monitor")?;
                ("gpu-screen-recorder", gsr_args(&s, &target, replay, &out))
            }
            Backend::X11 => ("ffmpeg", x11_args(&s, replay, &out)),
        };
        let mut cmd = engine::hidden(Command::new(engine::tool(program)));
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        // If QUANT crashes the kernel asks the recorder to finish. This thread
        // lives as long as the app, which PR_SET_PDEATHSIG depends on.
        // SAFETY: prctl is async-signal-safe.
        #[cfg(target_os = "linux")]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT);
                Ok(())
            })
        };
        let mut child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
        #[cfg(target_os = "macos")]
        let guard = Guard::new(child.id()).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let stderr = child.stderr.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
                let mut log = sink.lock().unwrap();
                if log.len() > 40 {
                    log.remove(0);
                }
                log.push(line);
            }
        });
        let stdout = child.stdout.take().unwrap();
        let tx = self.tx.clone();
        thread::spawn(move || {
            // gpu-screen-recorder prints the path of each saved file.
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if replay && line.starts_with('/') {
                    let _ = tx.send(Order::Saved(line.into()));
                }
            }
        });
        Ok(Job {
            child,
            backend,
            out,
            since: Instant::now(),
            log,
            dir,
            #[cfg(target_os = "macos")]
            _guard: guard,
        })
    }

    fn report(&self, result: Result<PathBuf>, cs: &'static str, eng: &'static str) {
        let en = self.shared.lock().unwrap().en;
        let mut s = self.status.lock().unwrap();
        s.good = result.is_ok();
        match result {
            Ok(path) => {
                s.message = tr(en, cs, eng).into();
                notify(
                    &s.message,
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                );
                s.saved = Some(path);
            }
            Err(e) => {
                notify("QUANT", &e);
                s.message = e;
            }
        }
        drop(s);
        self.ctx.request_repaint();
    }

    fn act(&mut self, action: usize) {
        match action {
            0 => {
                if let Some(job) = self.record.take() {
                    self.status.lock().unwrap().saving = true;
                    let result = job.finish();
                    self.status.lock().unwrap().saving = false;
                    self.report(result, "Nahrávka uložena", "Recording saved");
                } else {
                    match self.spawn(false) {
                        Ok(job) => {
                            self.record = Some(job);
                            self.status.lock().unwrap().message.clear();
                        }
                        Err(e) => self.report(Err(e), "", ""),
                    }
                }
            }
            1 => {
                if let Some(job) = self.replay.take() {
                    // The replay buffer is discarded, there is no file to wait for.
                    let _ = job.finish();
                } else {
                    match self.spawn(true) {
                        Ok(job) => {
                            self.replay = Some(job);
                            self.status.lock().unwrap().message.clear();
                        }
                        Err(e) => self.report(Err(e), "", ""),
                    }
                }
            }
            2 => match &self.replay {
                Some(job) if job.backend == Backend::Gsr => job.signal(libc::SIGUSR1),
                Some(job) => {
                    let s = self.shared.lock().unwrap().clone();
                    let result = join(job.dir.as_ref().unwrap().path(), &s);
                    self.report(result, "Klip uložen", "Clip saved");
                }
                None => {
                    let en = self.shared.lock().unwrap().en;
                    let text = tr(en, "Nejdřív zapni klipy.", "Turn clips on first.");
                    self.report(Err(text.into()), "", "");
                }
            },
            _ => {
                let s = self.shared.lock().unwrap().clone();
                let result = vision::capture(false).and_then(|img| {
                    let img = img.to_rgba8();
                    if s.settings.copy {
                        let _ = copy_image(&img);
                    }
                    save_image(&img, &s.folder)
                });
                self.report(result, "Snímek uložen", "Screenshot saved");
            }
        }
        self.publish();
    }

    fn publish(&self) {
        let mut s = self.status.lock().unwrap();
        s.recording = self.record.as_ref().map(|j| j.since);
        s.replay = self.replay.as_ref().map(|j| j.since);
        drop(s);
        self.ctx.request_repaint();
    }

    fn check(&mut self) {
        for replay in [false, true] {
            let slot = if replay {
                &mut self.replay
            } else {
                &mut self.record
            };
            let ended = slot
                .as_mut()
                .is_some_and(|j| !matches!(j.child.try_wait(), Ok(None)));
            if ended {
                // Give the log reader a moment to see the last line.
                thread::sleep(Duration::from_millis(60));
                let message = slot.take().unwrap().last_error();
                self.report(Err(message), "", "");
                self.publish();
            }
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Order>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(400)) {
                Ok(Order::Do(a)) => self.act(a),
                Ok(Order::Saved(path)) => {
                    let folder = self.shared.lock().unwrap().folder.clone();
                    let result = output(&folder, "Clips", "Clip", "mp4")
                        .and_then(|to| fs::rename(&path, &to).map(|_| to).map_err(err));
                    self.report(result, "Klip uložen", "Clip saved");
                }
                Ok(Order::Quit(done)) => {
                    if let Some(job) = self.record.take() {
                        let _ = job.finish();
                    }
                    if let Some(job) = self.replay.take() {
                        let _ = job.finish();
                    }
                    let _ = done.send(());
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return,
            }
            self.check();
        }
    }
}

/// Join the finished segments of the FFmpeg replay without re-encoding.
fn join(dir: &Path, s: &Shared) -> Result<PathBuf> {
    let list = fs::read_to_string(dir.join("list.txt")).unwrap_or_default();
    let names: Vec<&str> = list.lines().filter(|l| !l.is_empty()).collect();
    let want = s.settings.seconds.div_ceil(SEGMENT) as usize;
    let names = &names[names.len().saturating_sub(want)..];
    if names.is_empty() {
        return Err(tr(
            s.en,
            "Klip je zatím moc krátký. Zkus to za chvíli.",
            "The clip is still too short. Try again in a moment.",
        )
        .into());
    }
    let script: String = names.iter().map(|n| format!("file '{n}'\n")).collect();
    let concat = dir.join("concat.txt");
    fs::write(&concat, script).map_err(err)?;
    let to = output(&s.folder, "Clips", "Clip", "mp4")?;
    let out = engine::hidden(Command::new(engine::tool("ffmpeg")))
        .args(["-hide_banner", "-loglevel", "error", "-f", "concat", "-i"])
        .arg(&concat)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(&to)
        .output()
        .map_err(err)?;
    if out.status.success() {
        Ok(to)
    } else {
        let _ = fs::remove_file(&to);
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

fn save_image(img: &image::RgbaImage, folder: &Path) -> Result<PathBuf> {
    let to = output(folder, "Images", "Screenshot", "png")?;
    img.save_with_format(&to, image::ImageFormat::Png)
        .map_err(err)?;
    Ok(to)
}

#[cfg(target_os = "macos")]
fn notify(title: &str, text: &str) {
    if cfg!(test) {
        return;
    }
    let mut cmd = engine::hidden(Command::new("/usr/bin/osascript"));
    // Passed as arguments, so the text is never read as a script.
    cmd.args(["-e", "on run argv"])
        .args([
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
        ])
        .args(["-e", "end run", title, text]);
    thread::spawn(move || cmd.output());
}

#[cfg(not(target_os = "macos"))]
fn notify(title: &str, text: &str) {
    if cfg!(test) {
        return;
    }
    let (title, text) = (title.to_owned(), text.to_owned());
    thread::spawn(move || {
        let _ = (|| -> zbus::Result<()> {
            let bus = zbus::blocking::Connection::session()?;
            bus.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "QUANT",
                    0u32,
                    "camera-video",
                    title,
                    text,
                    Vec::<String>::new(),
                    std::collections::HashMap::<String, zbus::zvariant::Value>::new(),
                    3500i32,
                ),
            )?;
            Ok(())
        })();
    });
}

fn socket() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(super::config_dir, PathBuf::from)
        .join("quant.sock")
}
/// `QUANT --trigger clip`, for shortcuts set up in the desktop environment.
pub fn trigger(action: &str) -> Result<()> {
    if !ACTIONS.contains(&action) {
        return Err(format!("Actions: {}", ACTIONS.join(", ")));
    }
    let mut s = UnixStream::connect(socket()).map_err(|_| "QUANT is not running")?;
    s.write_all(action.as_bytes()).map_err(err)
}
fn serve(tx: mpsc::Sender<Order>) {
    let path = socket();
    if UnixStream::connect(&path).is_ok() {
        return; // Another QUANT already answers.
    }
    let _ = fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return;
    };
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let mut text = String::new();
            let _ = (&mut s).take(32).read_to_string(&mut text);
            if let Some(i) = ACTIONS.iter().position(|a| *a == text)
                && tx.send(Order::Do(i)).is_err()
            {
                break;
            }
        }
    });
}

fn clock(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

impl Hub {
    pub fn new(ctx: &Context, settings: &Settings, folder: &Path, en: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let shared = Arc::new(Mutex::new(Shared {
            settings: settings.clone(),
            folder: folder.to_owned(),
            en,
        }));
        let engine = Engine {
            ctx: ctx.clone(),
            tx: tx.clone(),
            status: status.clone(),
            shared: shared.clone(),
            record: None,
            replay: None,
        };
        thread::spawn(move || engine.run(rx));
        if !cfg!(test) {
            serve(tx.clone());
            if settings.auto_clips {
                let _ = tx.send(Order::Do(1));
            }
        }
        Self {
            tx,
            status,
            shared,
            keys: None,
            targets: None,
        }
    }

    /// Finish running files before the app exits.
    pub fn quit(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Order::Quit(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(25));
        }
        let _ = fs::remove_file(socket());
    }

    /// Hand the current preferences to the recorder thread and shortcuts.
    pub fn sync(&mut self, ctx: &Context, s: &Settings, folder: &Path, en: bool) {
        {
            let mut now = self.shared.lock().unwrap();
            if now.settings != *s || now.folder != folder || now.en != en {
                *now = Shared {
                    settings: s.clone(),
                    folder: folder.to_owned(),
                    en,
                };
            }
        }
        if !cfg!(test) && self.keys.as_ref().is_none_or(|(k, _)| *k != s.keys) {
            let combos = s
                .keys
                .iter()
                .enumerate()
                .filter_map(|(i, k)| Some((input::Combo::parse(k)?, i)))
                .collect::<Vec<_>>();
            let tx = self.tx.clone();
            self.keys = Some((
                s.keys.clone(),
                input::watch(combos, move |i| {
                    let _ = tx.send(Order::Do(i));
                }),
            ));
        }
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn busy(&self) -> bool {
        let s = self.status.lock().unwrap();
        s.recording.is_some() || s.replay.is_some()
    }

    fn feedback(&mut self, ui: &mut Ui) {
        let s = self.status.lock().unwrap().clone();
        if s.message.is_empty() {
            return;
        }
        ui.add_space(6.);
        ui.colored_label(if s.good { ACCENT } else { RED }, &s.message);
        if s.good
            && let Some(path) = &s.saved
            && ui
                .button(path.file_name().unwrap_or_default().to_string_lossy())
                .clicked()
        {
            let _ = system::explore(path, true);
        }
    }

    fn shortcut(&self, ui: &mut Ui, en: bool, label: &str, action: usize, key: &mut String) {
        ui.horizontal(|ui| {
            ui.label(label);
            ui.add(
                TextEdit::singleline(key)
                    .margin(eframe::egui::Margin::symmetric(9, 7))
                    .desired_width(150.)
                    .hint_text("Ctrl+Alt+F9"),
            );
            if !key.is_empty() && input::Combo::parse(key).is_none() {
                ui.colored_label(RED, tr(en, "Neplatná zkratka", "Invalid shortcut"));
            }
        });
        if cfg!(target_os = "macos") {
            if let Some((_, Err(e))) = &self.keys {
                ui.colored_label(MUTED, e);
            }
            return;
        }
        if let Some((_, Err(_))) = &self.keys {
            ui.colored_label(
                MUTED,
                format!(
                    "{} quant-linux --trigger {}",
                    tr(
                        en,
                        "Zkratky potřebují skupinu „input“. Nebo si v nastavení plochy přiřaď příkaz:",
                        "Shortcuts need the \"input\" group. Or bind this command in your desktop settings:",
                    ),
                    ACTIONS[action]
                ),
            );
        }
    }

    /// Whether a recording and the clip buffer are running.
    pub fn running(&self) -> (bool, bool) {
        let status = self.status.lock().unwrap();
        (status.recording.is_some(), status.replay.is_some())
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, clips: bool, s: &mut Settings) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        let status = self.status.lock().unwrap().clone();
        let running = if clips {
            status.replay
        } else {
            status.recording
        };
        let label = match (clips, running.is_some()) {
            (false, false) => t("● Nahrávat", "● Record"),
            (false, true) => t("■ Zastavit a uložit", "■ Stop and save"),
            (true, false) => t("Zapnout klipy", "Turn clips on"),
            (true, true) => t("Vypnout klipy", "Turn clips off"),
        };
        ui.horizontal(|ui| {
            if ui
                .horizontal(|ui| {
                    ui.add_enabled(
                        !status.saving,
                        Button::new(
                            RichText::new(label)
                                .size(15.)
                                .color(super::BG)
                                .family(super::bold_family()),
                        )
                        .fill(super::ACCENT)
                        .min_size(vec2(190., 40.)),
                    )
                })
                .inner
                .clicked()
            {
                let _ = self.tx.send(Order::Do(clips as usize));
            }
            if clips
                && ui
                    .horizontal(|ui| {
                        ui.add_enabled(
                            running.is_some(),
                            Button::new(t("Uložit klip", "Save clip")).min_size(vec2(130., 40.)),
                        )
                    })
                    .inner
                    .clicked()
            {
                let _ = self.tx.send(Order::Do(2));
            }
            if status.saving {
                ui.spinner();
            }
            if let Some(since) = running {
                ui.colored_label(ACCENT, clock(since));
            }
        });
        self.feedback(ui);
        ui.add_space(10.);
        if self.targets.is_none() {
            self.targets = Some(if cfg!(test) { Vec::new() } else { targets() });
        }
        ui.add_enabled_ui(running.is_none(), |ui| {
            eframe::egui::Grid::new("capture-options")
                .num_columns(2)
                .spacing([18., 8.])
                .show(ui, |ui| {
                    let list = self.targets.as_ref().unwrap();
                    if !list.iter().any(|x| x.0 == s.target)
                        && let Some(first) = list.first()
                    {
                        s.target = first.0.clone();
                    }
                    let name = |n: &str, size: (u32, u32)| match n {
                        "portal" => t("Vybrat v systému…", "Choose in the desktop…").to_owned(),
                        "desktop" => t("Celá plocha", "Whole desktop").to_owned(),
                        _ => format!("{n} · {}×{}", size.0, size.1),
                    };
                    ui.label(t("Obrazovka", "Screen"));
                    let current = list.iter().find(|x| x.0 == s.target);
                    ComboBox::from_id_salt("target")
                        .width(240.)
                        .selected_text(current.map_or_else(|| "–".into(), |x| name(&x.0, x.1)))
                        .show_ui(ui, |ui| {
                            for x in list {
                                ui.selectable_value(&mut s.target, x.0.clone(), name(&x.0, x.1));
                            }
                        });
                    ui.end_row();
                    ui.label("FPS");
                    ui.horizontal(|ui| {
                        for fps in [30, 60, 120] {
                            ui.selectable_value(&mut s.fps, fps, fps.to_string());
                        }
                        ui.add(DragValue::new(&mut s.fps).range(10..=240));
                    });
                    ui.end_row();
                    ui.label(t("Rozlišení", "Resolution"));
                    ui.horizontal(|ui| {
                        for (h, l) in [
                            (0, t("Původní", "Original")),
                            (1440, "1440p"),
                            (1080, "1080p"),
                            (720, "720p"),
                        ] {
                            ui.selectable_value(&mut s.height, h, l);
                        }
                    });
                    ui.end_row();
                    ui.label(t("Kvalita", "Quality"));
                    ui.horizontal(|ui| {
                        for (id, l) in [
                            ("medium", t("Střední", "Medium")),
                            ("high", t("Vysoká", "High")),
                            ("very_high", t("Velmi vysoká", "Very high")),
                            ("ultra", "Ultra"),
                        ] {
                            ui.selectable_value(&mut s.quality, id.to_owned(), l);
                        }
                    });
                    ui.end_row();
                    if clips {
                        ui.label(t("Délka klipu", "Clip length"));
                        ui.horizontal(|ui| {
                            for n in [15, 30, 60, 120] {
                                ui.selectable_value(&mut s.seconds, n, format!("{n} s"));
                            }
                            ui.add(DragValue::new(&mut s.seconds).range(5..=600).suffix(" s"));
                        });
                        ui.end_row();
                    }
                    ui.label(t("Zvuk", "Sound"));
                    ui.horizontal(|ui| {
                        // FFmpeg cannot record the computer's own sound on macOS.
                        if !cfg!(target_os = "macos") {
                            ui.checkbox(&mut s.system, t("Počítač", "Computer"));
                        }
                        ui.checkbox(&mut s.mic, t("Mikrofon", "Microphone"));
                        ui.checkbox(&mut s.cursor, t("Kurzor", "Cursor"));
                    });
                    ui.end_row();
                });
        });
        ui.add_space(8.);
        if clips {
            ui.checkbox(
                &mut s.auto_clips,
                t(
                    "Zapnout klipy při startu QUANT",
                    "Turn clips on when QUANT starts",
                ),
            );
            self.shortcut(
                ui,
                en,
                t("Zapnout / vypnout", "Turn on / off"),
                1,
                &mut s.keys[1],
            );
            self.shortcut(ui, en, t("Uložit klip", "Save clip"), 2, &mut s.keys[2]);
        } else {
            self.shortcut(ui, en, t("Zkratka", "Shortcut"), 0, &mut s.keys[0]);
        }
    }
}

// ---------------------------------------------------------------------------
// Screenshot

#[derive(Default)]
pub struct Shot {
    pending: Option<mpsc::Receiver<Result<image::DynamicImage>>>,
    still: Option<vision::Still>,
    image: Option<image::RgbaImage>,
    picking: bool,
    message: Option<(bool, String)>,
}
impl Shot {
    pub fn active(&self) -> bool {
        self.pending.is_some()
    }

    fn start(&mut self, ctx: &Context, interactive: bool, delay: u32) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.message = None;
        // Wayland apps cannot restore themselves, so only X11 hides the window.
        let hide = !wayland();
        let ctx = ctx.clone();
        thread::spawn(move || {
            use eframe::egui::ViewportCommand as Cmd;
            thread::sleep(Duration::from_secs(delay as u64));
            if hide {
                ctx.send_viewport_cmd(Cmd::Minimized(true));
                ctx.request_repaint();
                thread::sleep(Duration::from_millis(400));
            }
            let img = vision::capture(interactive);
            if hide {
                ctx.send_viewport_cmd(Cmd::Minimized(false));
                ctx.send_viewport_cmd(Cmd::Focus);
            }
            let _ = tx.send(img);
            ctx.request_repaint();
        });
    }

    fn receive(&mut self, ctx: &Context) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(Ok(img)) => {
                // Textures are limited to 4096 px; the saved file is not.
                let small = if img.width().max(img.height()) > 4096 {
                    img.thumbnail(4096, 4096).to_rgb8()
                } else {
                    img.to_rgb8()
                };
                self.still = Some(vision::Still::new(ctx, small));
                self.image = Some(img.to_rgba8());
                self.pending = None;
            }
            Ok(Err(e)) => {
                self.message = Some((false, e));
                self.pending = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(_) => self.pending = None,
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool, folder: &Path, hub: &mut Hub, s: &mut Settings) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        self.receive(ui.ctx());
        ui.horizontal(|ui| {
            let ready = self.pending.is_none();
            for (label, interactive) in [
                (t("Snímek obrazovky", "Capture screen"), false),
                (t("Okno nebo oblast…", "Window or area…"), true),
            ] {
                if ui
                    .horizontal(|ui| {
                        ui.add_enabled(ready, Button::new(label).min_size(vec2(150., 36.)))
                    })
                    .inner
                    .clicked()
                {
                    self.start(ui.ctx(), interactive, s.delay);
                }
            }
            ui.add(DragValue::new(&mut s.delay).range(0..=10).suffix(" s"))
                .on_hover_text(t("Zpoždění", "Delay"));
            if !ready {
                ui.spinner();
            }
        });
        if let (Some(still), Some(image)) = (&mut self.still, &self.image) {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.picking, false, t("Výřez", "Crop"));
                ui.selectable_value(&mut self.picking, true, t("Barva pixelu", "Pixel colour"));
            });
            if self.picking {
                let size = still.tex.size_vec2();
                let k = (ui.available_width() / size.x).min(380. / size.y);
                let r = ui.add(
                    eframe::egui::Image::new((still.tex.id(), size * k)).sense(Sense::click()),
                );
                if let Some(p) = r.hover_pos() {
                    let uv = (p - r.rect.min) / r.rect.size();
                    let at = |v: f32, n: u32| ((v * n as f32) as u32).min(n - 1);
                    let c = image.get_pixel(at(uv.x, image.width()), at(uv.y, image.height()));
                    let hex = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                    if r.clicked() {
                        ui.ctx().copy_text(hex.clone());
                        self.message =
                            Some((true, format!("{hex} {}", t("zkopírováno", "copied"))));
                    }
                    r.on_hover_text_at_pointer(hex);
                }
            } else {
                still.select(ui, en);
                ui.horizontal(|ui| {
                    let save = ui.button(t("Uložit PNG", "Save PNG")).clicked();
                    let copy = ui.button(t("Kopírovat", "Copy")).clicked();
                    if save || copy {
                        let cut = vision::crop_uv(image, still.uv);
                        let done = if save {
                            save_image(&cut, folder).map(|p| p.display().to_string())
                        } else {
                            copy_image(&cut).map(|_| t("Zkopírováno", "Copied").to_owned())
                        };
                        self.message = Some(match done {
                            Ok(text) => (true, text),
                            Err(e) => (false, e),
                        });
                    }
                });
            }
        }
        if let Some((good, text)) = &self.message {
            ui.colored_label(if *good { ACCENT } else { RED }, text);
        }
        ui.add_space(8.);
        hub.shortcut(
            ui,
            en,
            t("Zkratka pro celou obrazovku", "Whole-screen shortcut"),
            3,
            &mut s.keys[3],
        );
        ui.checkbox(
            &mut s.copy,
            t(
                "Snímek ze zkratky také zkopírovat",
                "Also copy screenshots taken with the shortcut",
            ),
        );
        hub.feedback(ui);
    }
}

/// A steady stream of JPEG frames of one monitor, for Virtual Display.
pub struct Frames {
    // The encoder reads from the recorder, so it goes first.
    children: Vec<super::audio::Proc>,
    out: Box<dyn Read + Send>,
    buf: Vec<u8>,
}
impl Frames {
    pub fn open(target: &super::colour::Output) -> Result<Self> {
        let scale = "scale='min(1440,iw)':-2";
        let encode = ["-an", "-q:v", "6", "-f", "image2pipe", "-c:v", "mjpeg", "-"];
        let mut children = Vec::new();
        let mut ffmpeg = engine::hidden(Command::new(engine::tool("ffmpeg")));
        ffmpeg.args(["-hide_banner", "-loglevel", "error"]);
        if !wayland() {
            ffmpeg
                .args(["-f", "x11grab", "-framerate", "12", "-video_size"])
                .arg(format!("{}x{}", target.width, target.height))
                .arg("-i")
                .arg(format!(
                    "{}+{},{}",
                    std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()),
                    target.x,
                    target.y
                ));
        } else {
            if !on_path("gpu-screen-recorder") {
                return Err("gpu-screen-recorder is not installed".into());
            }
            let known = targets().iter().any(|t| t.0 == target.name);
            let mut rec = engine::hidden(Command::new(engine::tool("gpu-screen-recorder")))
                .args(["-w", if known { &target.name } else { "portal" }])
                .args(["-f", "12", "-fm", "cfr", "-keyint", "1", "-q", "medium"])
                .args(["-fallback-cpu-encoding", "yes", "-c", "mkv"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(err)?;
            let pipe = rec.stdout.take().unwrap();
            children.push(super::audio::Proc(rec));
            ffmpeg.stdin(pipe).args([
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "-probesize",
                "32768",
                "-i",
                "-",
            ]);
        }
        let mut child = ffmpeg
            .args(["-vf", scale])
            .args(encode)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(err)?;
        let out = child.stdout.take().unwrap();
        children.insert(0, super::audio::Proc(child));
        Ok(Self {
            children,
            out: Box::new(out),
            buf: Vec::new(),
        })
    }
    /// Blocks until the next whole frame.
    pub fn next(&mut self) -> Option<Vec<u8>> {
        let mut chunk = [0u8; 65536];
        loop {
            if let Some(frame) = take_jpeg(&mut self.buf) {
                return Some(frame);
            }
            match self.out.read(&mut chunk) {
                Ok(n) if n > 0 && self.buf.len() < 8 << 20 => {
                    self.buf.extend_from_slice(&chunk[..n])
                }
                _ => {
                    self.children.clear();
                    return None;
                }
            }
        }
    }
}
/// JPEG data escapes 0xFF, so the end marker only appears at the end.
fn take_jpeg(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let end = buf.windows(2).position(|w| w == [0xff, 0xd9])? + 2;
    let frame: Vec<u8> = buf.drain(..end).collect();
    let start = frame.windows(2).position(|w| w == [0xff, 0xd8])?;
    Some(frame[start..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_monitors_without_cameras() {
        let list = parse_targets("DP-2|1920x1080\nregion\n/dev/video0|640x480@30hz|yuyv\nportal\n");
        assert_eq!(
            list,
            [("DP-2".into(), (1920, 1080)), ("portal".to_owned(), (0, 0))]
        );
    }

    #[test]
    fn recorder_arguments() {
        let mut s = Settings {
            height: 1080,
            mic: true,
            ..Default::default()
        };
        let a = gsr_args(&s, "DP-2", true, Path::new("/tmp/x")).join(" ");
        assert!(a.contains("-w DP-2 ") && a.contains("-s 4320x1080") && a.contains("-r 30"));
        assert!(a.contains("-a default_output|default_input"));
        s.system = false;
        s.mic = false;
        assert!(!gsr_args(&s, "portal", false, Path::new("/tmp/x")).contains(&"-a".into()));
        assert!(!x11_args(&s, false, Path::new("/tmp/x.mp4")).contains(&"pulse".into()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn guard_stops_the_recorder_after_a_crash() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let mut guard = Guard::new(child.id()).unwrap();
        thread::sleep(Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none());
        // A crash closes the pipe in the same way.
        drop(guard.0.stdin.take());
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn splits_jpeg_stream() {
        let mut b = vec![0, 0xff, 0xd8, 1, 2, 0xff, 0xd9, 0xff, 0xd8, 3];
        assert_eq!(take_jpeg(&mut b).unwrap(), [0xff, 0xd8, 1, 2, 0xff, 0xd9]);
        assert!(take_jpeg(&mut b).is_none());
        assert_eq!(b, [0xff, 0xd8, 3]);
    }

    fn hub(folder: &Path, s: &Settings) -> Hub {
        Hub::new(&Context::default(), s, folder, true)
    }
    fn wait(h: &Hub, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
        let start = Instant::now();
        loop {
            let s = h.status.lock().unwrap().clone();
            if ok(&s) {
                return s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "{what}: {}",
                s.message
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
    fn seconds(p: &Path) -> f64 {
        let o = Command::new(engine::tool("ffprobe"))
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(p)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
    }

    /// Runs on whichever backend the session offers. Set QUANT_TEST_AUDIO=0
    /// where there is no sound server.
    #[test]
    #[ignore = "Records the screen for a few seconds"]
    fn records_and_clips() {
        let d = tempfile::tempdir().unwrap();
        let s = Settings {
            fps: 30,
            seconds: 5,
            system: std::env::var("QUANT_TEST_AUDIO").as_deref() != Ok("0"),
            ..Default::default()
        };
        let h = hub(d.path(), &s);
        // macOS only allows one of them at a time.
        let together = !cfg!(target_os = "macos");
        if together {
            h.tx.send(Order::Do(0)).unwrap();
        }
        h.tx.send(Order::Do(1)).unwrap();
        wait(&h, "start", |s| {
            s.recording.is_some() == together && s.replay.is_some()
        });
        thread::sleep(Duration::from_secs(8));
        let s = h.status.lock().unwrap().clone();
        assert!(
            s.replay.is_some() && s.recording.is_some() == together,
            "{}",
            s.message
        );
        h.tx.send(Order::Do(2)).unwrap();
        let clip = wait(&h, "clip", |s| s.saved.is_some()).saved.unwrap();
        assert!(clip.starts_with(d.path().join("Clips")));
        let len = seconds(&clip);
        assert!((3.0..8.5).contains(&len), "clip {len}");
        if !together {
            h.tx.send(Order::Do(1)).unwrap();
            wait(&h, "clips off", |s| s.replay.is_none());
            h.tx.send(Order::Do(0)).unwrap();
            wait(&h, "record start", |s| s.recording.is_some());
            thread::sleep(Duration::from_secs(8));
        }
        h.tx.send(Order::Do(0)).unwrap();
        let done = wait(&h, "record", |s| {
            s.saved.as_ref().is_some_and(|p| *p != clip)
        });
        let len = seconds(&done.saved.unwrap());
        assert!((6.0..16.0).contains(&len), "recording {len}");
        h.quit();
    }
}
