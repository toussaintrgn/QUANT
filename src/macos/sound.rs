//! Core Audio side of the sound tools. The native part is in `sound.m`.
//!
//! macOS has no virtual microphones of its own, so tools that need one play
//! into the BlackHole driver, which the user installs separately.
use super::Row;
use quant::engine::{Result, err};
use serde_json::Value as V;
use std::{
    collections::{HashMap, VecDeque},
    ffi::{CStr, CString, c_char, c_int, c_void},
    io::Read,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::Duration,
};

/// macOS does not amplify devices, only the sound of single apps.
pub const MAX_OUTPUT: u32 = 100;
pub const MAX_INPUT: u32 = 100;
/// Name of the microphone to choose in other apps.
pub const VOICE_MIC: &str = "BlackHole 2ch";

const RATE: f64 = 48000.;
const INPUT: c_int = 0;
const SYSTEM: c_int = 1;
const OUTPUT: c_int = 2;

type InputProc = extern "C" fn(*mut c_void, *const f32, u32, u32, f64);
type OutputProc = extern "C" fn(*mut c_void, *mut f32, u32, f64);

unsafe extern "C" {
    fn quant_audio_list() -> *mut c_char;
    fn quant_audio_set_volume(uid: *const c_char, input: c_int, value: f32) -> c_int;
    fn quant_audio_set_mute(uid: *const c_char, input: c_int, on: c_int) -> c_int;
    fn quant_audio_app(pid: c_int, gain: f32) -> c_int;
    fn quant_audio_open(
        uid: *const c_char,
        kind: c_int,
        input: Option<InputProc>,
        output: Option<OutputProc>,
        ctx: *mut c_void,
        status: *mut c_int,
    ) -> *mut c_void;
    fn quant_audio_close(stream: *mut c_void);
}

fn check(status: c_int) -> Result<()> {
    match status {
        0 => Ok(()),
        -1 => Err("Sound of other apps needs macOS 14.2 or newer".into()),
        -2 => Err("This sound device is missing or has no such control".into()),
        -3 => Err(
            "Allow QUANT in System Settings › Privacy & Security › Screen & System Audio Recording"
                .into(),
        ),
        n => Err(format!("Core Audio: {n}")),
    }
}

// ---------------------------------------------------------------------------
// Devices and apps

/// Volume and mute of the apps changed here, by process.
static APPS: Mutex<Option<HashMap<i32, (u32, bool)>>> = Mutex::new(None);
/// Volume to restore on devices without a mute switch.
static SILENCED: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);

fn snapshot() -> Result<V> {
    let raw = unsafe { quant_audio_list() };
    if raw.is_null() {
        return Err("Core Audio".into());
    }
    let list = serde_json::from_slice(unsafe { CStr::from_ptr(raw) }.to_bytes());
    unsafe { libc::free(raw.cast()) };
    list.map_err(err)
}

fn is_virtual(name: &str) -> bool {
    name.starts_with("BlackHole")
}

fn device(v: &V) -> Option<Row> {
    let id = v["id"].as_str()?.to_owned();
    let volume = v["volume"].as_f64()?;
    let percent = if volume < 0. {
        100
    } else {
        (volume * 100.).round() as u32
    };
    let muted = match v["muted"].as_i64() {
        Some(-1) => {
            percent == 0
                && SILENCED
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|m| m.contains_key(&id))
        }
        n => n == Some(1),
    };
    Some(Row {
        name: v["name"].as_str().unwrap_or(&id).to_owned(),
        detail: String::new(),
        volume: percent,
        muted,
        id,
    })
}

fn devices(all: &V, key: &str) -> Vec<Row> {
    all[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(device)
        .filter(|r| key == "outputs" || !is_virtual(&r.name))
        .collect()
}

/// `/Applications/Music.app/Contents/MacOS/Music` is shown as `Music`.
fn app_name(path: &str) -> &str {
    path.split('/')
        .find_map(|part| part.strip_suffix(".app"))
        .or(path.rsplit('/').next())
        .unwrap_or(path)
}

/// Names of the given processes, from one `ps` call.
fn names(pids: &[i32]) -> HashMap<i32, String> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let list = pids
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Command::new("/bin/ps")
        .args(["-o", "pid=,comm=", "-p", &list])
        .output()
    else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, path) = line.trim().split_once(' ')?;
            Some((pid.parse().ok()?, app_name(path.trim()).to_owned()))
        })
        .collect()
}

fn apps(all: &V) -> Vec<Row> {
    let changed = APPS.lock().unwrap().clone().unwrap_or_default();
    let found: Vec<_> = all["apps"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(pid, v)| Some((pid.parse::<i32>().ok()?, v)))
        .filter(|(pid, v)| v["playing"] == true || changed.contains_key(pid))
        .collect();
    let names = names(&found.iter().map(|x| x.0).collect::<Vec<_>>());
    found
        .into_iter()
        .map(|(pid, v)| {
            let (volume, muted) = changed.get(&pid).copied().unwrap_or((100, false));
            Row {
                id: pid.to_string(),
                name: names
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| v["bundle"].as_str().unwrap_or("?").to_owned()),
                detail: String::new(),
                volume,
                muted,
            }
        })
        .collect()
}

pub struct Devices {
    pub outputs: Vec<Row>,
    pub apps: Vec<Row>,
    pub inputs: Vec<Row>,
    pub default_input: String,
}

pub fn devices_and_apps() -> Result<Devices> {
    let all = snapshot()?;
    Ok(Devices {
        outputs: devices(&all, "outputs"),
        apps: apps(&all),
        inputs: devices(&all, "inputs"),
        default_input: all["input"].as_str().unwrap_or_default().to_owned(),
    })
}

/// Same curve as PulseAudio, so a percentage sounds alike on both systems.
fn gain(volume: u32, muted: bool) -> f32 {
    if muted {
        0.
    } else {
        (volume as f32 / 100.).powi(3)
    }
}

fn set_app(id: &str, volume: Option<u32>, mute: Option<bool>) -> Result<()> {
    let pid: i32 = id.parse().map_err(err)?;
    let mut apps = APPS.lock().unwrap();
    let apps = apps.get_or_insert_default();
    let old = apps.get(&pid).copied().unwrap_or((100, false));
    let new = (volume.unwrap_or(old.0), mute.unwrap_or(old.1));
    let result = check(unsafe { quant_audio_app(pid, gain(new.0, new.1)) });
    if result.is_err() || new == (100, false) {
        apps.remove(&pid);
    } else {
        apps.insert(pid, new);
    }
    result
}

fn set_mute(id: &str, input: c_int, on: bool) -> Result<()> {
    let uid = CString::new(id).map_err(err)?;
    let status = unsafe { quant_audio_set_mute(uid.as_ptr(), input, on.into()) };
    if status != -2 {
        return check(status);
    }
    // No mute switch: turn the volume down and remember it.
    let mut silenced = SILENCED.lock().unwrap();
    let silenced = silenced.get_or_insert_default();
    let volume = if on {
        let key = if input == 1 { "inputs" } else { "outputs" };
        let all = snapshot()?;
        let row = devices(&all, key).into_iter().find(|r| r.id == id);
        silenced.insert(
            id.to_owned(),
            row.ok_or("This sound device is missing")?.volume,
        );
        0
    } else {
        silenced.remove(id).unwrap_or(100)
    };
    check(unsafe { quant_audio_set_volume(uid.as_ptr(), input, volume as f32 / 100.) })
}

/// Takes the same words as `pactl`: what to set, the row and the value.
pub fn apply(args: &[&str]) -> Result<()> {
    let &[what, id, value] = args else {
        return Err("sound".into());
    };
    let volume = || value.trim_end_matches('%').parse::<u32>().map_err(err);
    match what {
        "set-sink-input-volume" => set_app(id, Some(volume()?), None),
        "set-sink-input-mute" => set_app(id, None, Some(value == "1")),
        "set-sink-mute" => set_mute(id, 0, value == "1"),
        "set-source-mute" => set_mute(id, 1, value == "1"),
        "set-sink-volume" | "set-source-volume" => {
            let uid = CString::new(id).map_err(err)?;
            let input = (what == "set-source-volume").into();
            let value = volume()?.min(100) as f32 / 100.;
            check(unsafe { quant_audio_set_volume(uid.as_ptr(), input, value) })
        }
        _ => Err(what.to_owned()),
    }
}

// ---------------------------------------------------------------------------
// Streams

struct Block {
    data: Vec<f32>,
    channels: usize,
    rate: f64,
}

/// A running Core Audio stream together with what its callback uses.
struct Stream<T> {
    raw: *mut c_void,
    ctx: *mut T,
}
// The pointers are only used to stop the stream, from one place.
unsafe impl<T: Send> Send for Stream<T> {}
impl<T> Drop for Stream<T> {
    fn drop(&mut self) {
        // Core Audio stops calling before this returns, then the state is freed.
        unsafe {
            quant_audio_close(self.raw);
            drop(Box::from_raw(self.ctx));
        }
    }
}
impl<T> Stream<T> {
    fn open(
        uid: &str,
        kind: c_int,
        input: Option<InputProc>,
        output: Option<OutputProc>,
        state: T,
    ) -> Result<Self> {
        let uid = CString::new(uid).map_err(err)?;
        let ctx = Box::into_raw(Box::new(state));
        let mut status = 0;
        let raw =
            unsafe { quant_audio_open(uid.as_ptr(), kind, input, output, ctx.cast(), &mut status) };
        if raw.is_null() {
            drop(unsafe { Box::from_raw(ctx) });
            check(status)?;
            return Err("Core Audio".into());
        }
        Ok(Self { raw, ctx })
    }
}

extern "C" fn heard(ctx: *mut c_void, data: *const f32, frames: u32, channels: u32, rate: f64) {
    let tx = unsafe { &*ctx.cast::<mpsc::SyncSender<Block>>() };
    let data = unsafe { std::slice::from_raw_parts(data, (frames * channels) as usize) };
    let _ = tx.try_send(Block {
        data: data.to_vec(),
        channels: channels as usize,
        rate,
    });
}

/// Linear resampling that carries its position from one block to the next.
#[derive(Default)]
struct Resampler {
    pos: f64,
    last: [f32; 2],
}
impl Resampler {
    fn run(&mut self, frames: &[[f32; 2]], from: f64, to: f64) -> Vec<[f32; 2]> {
        let step = from / to;
        let mut out = Vec::with_capacity((frames.len() as f64 / step) as usize + 2);
        // Position 0 is the last frame of the previous block.
        while self.pos < frames.len() as f64 {
            let i = self.pos as usize;
            let part = self.pos.fract() as f32;
            let a = if i == 0 { self.last } else { frames[i - 1] };
            let b = frames[i];
            out.push([a[0] + (b[0] - a[0]) * part, a[1] + (b[1] - a[1]) * part]);
            self.pos += step;
        }
        self.pos -= frames.len() as f64;
        if let Some(x) = frames.last() {
            self.last = *x;
        }
        out
    }
}

pub struct Recorder {
    _stream: Stream<mpsc::SyncSender<Block>>,
}

struct Sound {
    rx: mpsc::Receiver<Block>,
    resampler: Resampler,
    bytes: VecDeque<u8>,
    float: bool,
    channels: u32,
}
impl Read for Sound {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.bytes.is_empty() {
            // The device keeps calling even in silence, so a long gap means it is gone.
            let Ok(block) = self.rx.recv_timeout(Duration::from_secs(4)) else {
                return Ok(0);
            };
            let frames: Vec<[f32; 2]> = block
                .data
                .chunks_exact(block.channels)
                .map(|c| [c[0], c[1.min(c.len() - 1)]])
                .collect();
            for [l, r] in self.resampler.run(&frames, block.rate, RATE) {
                let pair = [l, r];
                let mono = [(l + r) / 2.];
                for x in if self.channels == 1 {
                    &mono[..]
                } else {
                    &pair[..]
                } {
                    let x = x.clamp(-1., 1.);
                    if self.float {
                        self.bytes.extend(x.to_le_bytes());
                    } else {
                        self.bytes.extend(((x * 32767.) as i16).to_le_bytes());
                    }
                }
            }
        }
        self.bytes.read(buf)
    }
}

/// Raw 48 kHz audio from an input, or everything the Mac plays.
pub fn record(source: &str, format: &str, channels: u32) -> Result<(Recorder, impl Read + use<>)> {
    let (tx, rx) = mpsc::sync_channel(64);
    let (uid, kind) = if source == "@DEFAULT_MONITOR@" {
        ("", SYSTEM)
    } else {
        (source, INPUT)
    };
    let stream = Stream::open(uid, kind, Some(heard), None, tx)?;
    Ok((
        Recorder { _stream: stream },
        Sound {
            rx,
            resampler: Resampler::default(),
            bytes: VecDeque::new(),
            float: format == "float32le",
            channels,
        },
    ))
}

#[derive(Default)]
struct Queue {
    samples: VecDeque<f32>,
    resampler: Resampler,
    playing: bool,
}
impl Queue {
    /// Waits for 30 ms of sound first, and again after it ran out.
    fn fill(&mut self, out: &mut [f32], rate: f64) {
        let need = (out.len() as f64 * RATE / rate).ceil() as usize + 1;
        if !self.playing && self.samples.len() >= need.max(1440) {
            self.playing = true;
        }
        if !self.playing || self.samples.len() < need {
            self.playing = false;
            out.fill(0.);
            return;
        }
        for x in out {
            while self.resampler.pos >= 1. {
                self.resampler.last[0] = self.samples.pop_front().unwrap_or_default();
                self.resampler.pos -= 1.;
            }
            let next = self.samples.front().copied().unwrap_or_default();
            let last = self.resampler.last[0];
            *x = last + (next - last) * self.resampler.pos as f32;
            self.resampler.pos += RATE / rate;
        }
    }
}

extern "C" fn wanted(ctx: *mut c_void, data: *mut f32, frames: u32, rate: f64) {
    let queue = unsafe { &*ctx.cast::<Arc<Mutex<Queue>>>() };
    let out = unsafe { std::slice::from_raw_parts_mut(data, frames as usize) };
    match queue.lock() {
        Ok(mut q) => q.fill(out, rate),
        Err(_) => out.fill(0.),
    }
}

/// Mono 48 kHz f32 playback into an output, from a bounded queue.
pub struct Player {
    _stream: Stream<Arc<Mutex<Queue>>>,
    pub tx: mpsc::SyncSender<Vec<f32>>,
}
impl Player {
    pub fn open(sink: &str) -> Result<Self> {
        let queue = Arc::new(Mutex::new(Queue::default()));
        let stream = Stream::open(sink, OUTPUT, None, Some(wanted), queue.clone())?;
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(8);
        thread::spawn(move || {
            for block in rx {
                // At most about 100 ms of delay; a stopped device drops sound.
                for _ in 0..200 {
                    if queue.lock().unwrap().samples.len() < 4800 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                let mut q = queue.lock().unwrap();
                if q.samples.len() < 4800 * 4 {
                    q.samples.extend(block);
                }
            }
        });
        Ok(Self {
            _stream: stream,
            tx,
        })
    }
}

/// Plays a microphone on the default output until dropped.
pub struct Loopback {
    _input: Recorder,
}
impl Loopback {
    pub fn open(source: &str) -> Result<Self> {
        let player = Player::open("")?;
        let (input, mut sound) = record(source, "float32le", 1)?;
        thread::spawn(move || {
            let mut bytes = [0u8; 480 * 4];
            while sound.read_exact(&mut bytes).is_ok() {
                let block = bytes
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
                    .collect();
                let _ = player.tx.try_send(block);
            }
        });
        Ok(Self { _input: input })
    }
}

/// A microphone other apps can select. Sound played into `sink` comes out of it.
pub struct VirtualMic {
    pub sink: String,
    /// The driver's own volume and mute, put back at the end.
    before: (u32, bool),
}
static IN_USE: AtomicBool = AtomicBool::new(false);
impl VirtualMic {
    pub fn open(_label: &str) -> Result<Self> {
        let all = snapshot()?;
        let driver = devices(&all, "outputs")
            .into_iter()
            .find(|r| is_virtual(&r.name))
            .ok_or("Install the free BlackHole 2ch driver first: existential.audio/blackhole")?;
        if IN_USE.swap(true, SeqCst) {
            return Err("Another QUANT tool already uses the BlackHole microphone".into());
        }
        let mic = Self {
            sink: driver.id,
            before: (driver.volume, driver.muted),
        };
        // A lower driver volume would make the voice almost silent.
        mic.set(100, false);
        Ok(mic)
    }
    fn set(&self, volume: u32, muted: bool) {
        let _ = apply(&["set-sink-volume", &self.sink, &volume.to_string()]);
        let _ = apply(&["set-sink-mute", &self.sink, if muted { "1" } else { "0" }]);
    }
}
impl Drop for VirtualMic {
    fn drop(&mut self) {
        self.set(self.before.0, self.before.1);
        IN_USE.store(false, SeqCst);
    }
}

#[cfg(test)]
pub fn inputs_of_quant() -> Vec<String> {
    if !IN_USE.load(SeqCst) {
        return Vec::new();
    }
    snapshot().unwrap()["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| is_virtual(v["name"].as_str().unwrap_or_default()))
        .map(|v| v["id"].as_str().unwrap().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize) -> f32 {
        (n as f32 * 0.0576).sin() * 0.5
    }

    #[test]
    fn devices_without_controls_are_listed() {
        let v = serde_json::json!({"outputs":[
     {"id":"a","name":"HDMI","volume":-1.0,"muted":-1},
     {"id":"b","name":"Speakers","volume":0.5,"muted":1}],
     "inputs":[{"id":"c","name":"BlackHole 2ch","volume":1.0,"muted":0}]});
        let out = devices(&v, "outputs");
        assert_eq!((out[0].volume, out[0].muted), (100, false));
        assert_eq!((out[1].volume, out[1].muted), (50, true));
        assert!(devices(&v, "inputs").is_empty());
    }

    #[test]
    fn apps_are_named_after_their_bundle() {
        assert_eq!(app_name("/Applications/VLC.app/Contents/MacOS/VLC"), "VLC");
        assert_eq!(app_name("/usr/bin/afplay"), "afplay");
        assert_eq!((gain(100, false), gain(50, true)), (1., 0.));
    }

    #[test]
    fn resampling_keeps_the_length_and_the_level() {
        for rate in [16000., 44100., 48000., 96000.] {
            let mut r = Resampler::default();
            let mut frames = 0;
            let mut peak = 0f32;
            for n in 0..100 {
                let block: Vec<_> = (0..512)
                    .map(|i| [((n * 512 + i) as f64 * 1000. / rate).sin() as f32 * 0.5; 2])
                    .collect();
                let out = r.run(&block, rate, RATE);
                frames += out.len();
                peak = out.iter().fold(peak, |p, x| p.max(x[0].abs()));
            }
            assert!((frames as f64 - 51200. * RATE / rate).abs() < 8.);
            assert!((0.49..=0.5).contains(&peak), "{rate}: {peak}");
        }
    }

    #[test]
    fn playback_starts_only_with_enough_sound() {
        let mut q = Queue::default();
        let mut out = [1f32; 480];
        q.samples.extend((0..960).map(tone));
        q.fill(&mut out, RATE);
        assert!(out.iter().all(|x| *x == 0.));
        q.samples.extend((960..2400).map(tone));
        q.fill(&mut out, RATE);
        assert!(out.iter().any(|x| x.abs() > 0.4));
        assert!((1918..=1922).contains(&q.samples.len()));
    }

    #[test]
    #[ignore = "Reads the sound devices of this Mac"]
    fn lists_real_devices() {
        let d = devices_and_apps().unwrap();
        println!("{:?}\n{:?}\n{:?}", d.outputs, d.inputs, d.apps);
        assert!(!d.outputs.is_empty());
    }

    #[test]
    #[ignore = "Needs BlackHole; plays a tone into it and records it back"]
    fn sound_travels_through_blackhole() {
        let mic = VirtualMic::open("QUANT-Test").unwrap();
        assert!(VirtualMic::open("QUANT-Test").is_err());
        let player = Player::open(&mic.sink).unwrap();
        let (_rec, mut audio) = record(&inputs_of_quant()[0], "float32le", 1).unwrap();
        let tx = player.tx.clone();
        thread::spawn(move || {
            for n in 0..300 {
                if tx
                    .send((0..480).map(|i| tone(n * 480 + i)).collect())
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut buf = vec![0u8; 48000 * 4 * 2];
        audio.read_exact(&mut buf).unwrap();
        let wave: Vec<f32> = buf
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let peak = wave.iter().fold(0f32, |p, x| p.max(x.abs()));
        let loud = wave[48000..]
            .chunks(480)
            .filter(|c| c.iter().any(|x| x.abs() > 0.4));
        println!("peak {peak}, loud blocks {}", loud.count());
        assert!((0.4..0.6).contains(&peak), "{peak}");
    }

    #[test]
    #[ignore = "Plays a short system sound and records what the Mac plays"]
    fn records_what_the_mac_plays() {
        let mut child = Command::new("/usr/bin/afplay")
            .args([
                "-v",
                "0.3",
                "/System/Library/Sounds/Submarine.aiff",
                "-t",
                "1",
            ])
            .spawn()
            .unwrap();
        let (_rec, mut audio) = record("@DEFAULT_MONITOR@", "float32le", 2).unwrap();
        let mut buf = vec![0u8; 48000 * 8];
        audio.read_exact(&mut buf).unwrap();
        child.wait().unwrap();
        let peak = buf
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()).abs())
            .fold(0f32, f32::max);
        println!("peak {peak}");
        assert!(
            peak > 0.01,
            "silence: recording system sound is not allowed"
        );
    }
}
