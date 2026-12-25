//! PulseAudio and PipeWire side of the sound tools, through `pactl`, `parec`
//! and `pacat`. Virtual microphones are a null sink plus a remapped source and
//! disappear together with the tool that opened them.
use super::{Proc, Row};
use quant::engine::{self, Result, err};
use serde_json::Value as V;
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering::SeqCst},
        mpsc,
    },
    thread,
};

/// Highest volumes offered for outputs and microphones, in percent.
pub const MAX_OUTPUT: u32 = 150;
pub const MAX_INPUT: u32 = 300;
/// Name of the microphone to choose in other apps.
pub const VOICE_MIC: &str = "QUANT-Voice";

fn command(name: &str) -> Command {
    let mut cmd = engine::hidden(Command::new(engine::tool(name)));
    // pactl prints its JSON through the C locale; UTF-8 keeps device names.
    cmd.env("LC_ALL", "C.UTF-8");
    cmd
}

pub fn pactl(args: &[&str]) -> Result<String> {
    let out = command("pactl")
        .args(args)
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("pactl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "pactl: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn list(kind: &str) -> Result<Vec<V>> {
    let text = pactl(&["-f", "json", "list", kind])?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(err)
}

fn percent(v: &V) -> u32 {
    v["volume"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|c| c["value"].as_u64())
        .max()
        .map_or(0, |v| (v as f64 * 100. / 65536.).round() as u32)
}

fn stream(v: &V) -> Option<Row> {
    let p = &v["properties"];
    let text = |key: &str| p[key].as_str().filter(|s| !s.is_empty() && *s != "(null)");
    let name = text("application.name")
        .or_else(|| text("application.process.binary"))
        .or_else(|| text("node.name"))?;
    Some(Row {
        id: v["index"].as_u64()?.to_string(),
        name: name.to_owned(),
        detail: text("media.name").unwrap_or_default().to_owned(),
        volume: percent(v),
        muted: v["mute"].as_bool().unwrap_or(false),
    })
}

fn device(v: &V) -> Option<Row> {
    let id = v["name"].as_str()?.to_owned();
    let p = &v["properties"];
    let label = [&v["description"], &p["device.description"], &p["node.nick"]]
        .into_iter()
        .filter_map(V::as_str)
        .find(|s| !s.is_empty() && *s != "(null)")
        .unwrap_or(&id)
        .to_owned();
    Some(Row {
        name: label,
        detail: String::new(),
        volume: percent(v),
        muted: v["mute"].as_bool().unwrap_or(false),
        id,
    })
}

pub fn outputs() -> Result<Vec<Row>> {
    Ok(list("sinks")?
        .iter()
        .filter_map(device)
        .filter(|r| !r.id.starts_with("quant_"))
        .collect())
}

/// Real microphones: monitors of outputs and QUANT's own sources are left out.
pub fn inputs() -> Result<Vec<Row>> {
    Ok(list("sources")?
        .iter()
        .filter(|v| {
            v["monitor_source"].as_str().unwrap_or_default().is_empty()
                && v["properties"]["device.class"] != "monitor"
        })
        .filter_map(device)
        .filter(|r| !r.id.starts_with("quant_") && !r.id.ends_with(".monitor"))
        .collect())
}

fn format_args(format: &str, channels: u32, latency: u32) -> [String; 5] {
    [
        "--raw".into(),
        format!("--format={format}"),
        "--rate=48000".into(),
        format!("--channels={channels}"),
        format!("--latency-msec={latency}"),
    ]
}

pub type Recorder = Proc;

/// Raw 48 kHz audio from a source, or from the default output's monitor.
pub fn record(source: &str, format: &str, channels: u32) -> Result<(Recorder, impl Read + use<>)> {
    let mut child = command("parec")
        .args(format_args(format, channels, 20))
        .arg(format!(
            "--device={}",
            if source.is_empty() {
                "@DEFAULT_SOURCE@"
            } else {
                source
            }
        ))
        .arg("--client-name=QUANT")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("parec: {e}"))?;
    let out = child.stdout.take().unwrap();
    Ok((Proc(child), out))
}

/// Mono 48 kHz f32 playback into a sink, from a bounded queue.
pub struct Player {
    _proc: Proc,
    pub tx: mpsc::SyncSender<Vec<f32>>,
}
impl Player {
    pub fn open(sink: &str) -> Result<Self> {
        let mut child = command("pacat")
            .arg("--playback")
            .args(format_args("float32le", 1, 40))
            .arg(format!("--device={sink}"))
            .arg("--client-name=QUANT")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("pacat: {e}"))?;
        let mut pipe = child.stdin.take().unwrap();
        let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(8);
        thread::spawn(move || {
            for block in rx {
                let bytes: Vec<u8> = block
                    .iter()
                    .flat_map(|x| x.clamp(-1., 1.).to_le_bytes())
                    .collect();
                if pipe.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            _proc: Proc(child),
            tx,
        })
    }
}

struct Module(String);
impl Module {
    fn load(args: &[&str]) -> Result<Self> {
        let mut all = vec!["load-module"];
        all.extend(args);
        Ok(Self(pactl(&all)?))
    }
}
impl Drop for Module {
    fn drop(&mut self) {
        let _ = pactl(&["unload-module", &self.0]);
    }
}

/// A microphone other apps can select. Sound played into `sink` comes out of it.
pub struct VirtualMic {
    // Dropped in order: the source before the sink it reads from.
    _source: Module,
    _sink: Module,
    pub sink: String,
    #[cfg(test)]
    source: String,
}
static SERIAL: AtomicU32 = AtomicU32::new(0);
impl VirtualMic {
    pub fn open(label: &str) -> Result<Self> {
        remove_stale();
        let id = format!("{}_{}", std::process::id(), SERIAL.fetch_add(1, SeqCst));
        let sink = format!("quant_sink_{id}");
        let source = format!("quant_mic_{id}");
        let sink_module = Module::load(&[
            "module-null-sink",
            &format!("sink_name={sink}"),
            "rate=48000",
            &format!("sink_properties=device.description={label}-Bus"),
        ])?;
        let source_module = Module::load(&[
            "module-remap-source",
            &format!("master={sink}.monitor"),
            &format!("source_name={source}"),
            &format!("source_properties=device.description={label}"),
        ])?;
        Ok(Self {
            _source: source_module,
            _sink: sink_module,
            sink,
            #[cfg(test)]
            source,
        })
    }
}

fn stale(line: &str, alive: impl Fn(u32) -> bool) -> Option<&str> {
    let (_, rest) = line
        .split_once("=quant_sink_")
        .or_else(|| line.split_once("=quant_mic_"))?;
    let pid = rest.split('_').next()?.parse().ok()?;
    (!alive(pid))
        .then(|| line.split_whitespace().next())
        .flatten()
}

/// Devices left behind by a QUANT process that was killed.
fn remove_stale() {
    let Ok(text) = pactl(&["list", "short", "modules"]) else {
        return;
    };
    let alive = |pid: u32| Path::new(&format!("/proc/{pid}")).exists();
    // Newest first, so remapped sources go before their sinks.
    for line in text.lines().rev() {
        if let Some(id) = stale(line, alive) {
            let _ = pactl(&["unload-module", id]);
        }
    }
}

/// Plays a microphone on the default output until dropped.
pub struct Loopback {
    _module: Module,
}
impl Loopback {
    pub fn open(source: &str) -> Result<Self> {
        let source = format!("source={source}");
        let module = Module::load(&["module-loopback", &source, "latency_msec=30"])?;
        Ok(Self { _module: module })
    }
}

pub struct Devices {
    pub outputs: Vec<Row>,
    pub apps: Vec<Row>,
    pub inputs: Vec<Row>,
    pub default_input: String,
}

pub fn devices_and_apps() -> Result<Devices> {
    Ok(Devices {
        outputs: outputs()?,
        apps: list("sink-inputs")?.iter().filter_map(stream).collect(),
        inputs: inputs()?,
        default_input: pactl(&["get-default-source"])?,
    })
}

/// Runs a `pactl` command that changes a volume or a mute switch.
pub fn apply(args: &[&str]) -> Result<()> {
    pactl(args).map(drop)
}

#[cfg(test)]
pub fn inputs_of_quant() -> Vec<String> {
    let prefix = format!("quant_mic_{}_", std::process::id());
    list("sources")
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .filter(|n| n.starts_with(&prefix))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{super::FRAME, *};
    use serde_json::json;

    #[test]
    fn reads_pactl_streams_and_devices() {
        let v = json!({"index":7,"mute":true,"volume":{"front-left":{"value":98304},"front-right":{"value":65536}},
            "properties":{"application.name":"Hra č","media.name":"music"}});
        let r = stream(&v).unwrap();
        assert_eq!((r.id.as_str(), r.volume, r.muted), ("7", 150, true));
        assert_eq!((r.name.as_str(), r.detail.as_str()), ("Hra č", "music"));
        // PipeWire prints "(null)" when a description is missing.
        let d = json!({"name":"alsa_input.x","description":"(null)","volume":{},"properties":{"device.description":"Mic"}});
        assert_eq!(device(&d).unwrap().name, "Mic");
        assert!(stream(&json!({"index":1,"properties":{}})).is_none());
    }

    #[test]
    fn only_dead_processes_lose_their_devices() {
        let line = "42\tmodule-null-sink\tsink_name=quant_sink_123_0 rate=48000";
        assert_eq!(stale(line, |_| false), Some("42"));
        assert_eq!(stale(line, |pid| pid == 123), None);
        assert_eq!(
            stale("43\tmodule-null-sink\tsink_name=other", |_| false),
            None
        );
    }

    #[test]
    #[ignore = "Creates a temporary virtual microphone on the running sound server"]
    fn sound_travels_through_the_virtual_microphone() {
        let source;
        {
            let mic = VirtualMic::open("QUANT-Test").unwrap();
            source = mic.source.clone();
            let player = Player::open(&mic.sink).unwrap();
            let (_rec, mut audio) = record(&mic.source, "float32le", 1).unwrap();
            let tx = player.tx.clone();
            thread::spawn(move || {
                for n in 0..300 {
                    let block = (0..FRAME)
                        .map(|i| ((n * FRAME + i) as f32 * 0.0576).sin() * 0.5)
                        .collect();
                    if tx.send(block).is_err() {
                        break;
                    }
                }
            });
            let mut peak = 0f32;
            let mut buf = vec![0u8; 48000 * 4 * 2];
            audio.read_exact(&mut buf).unwrap();
            for b in buf.chunks_exact(4) {
                peak = peak.max(f32::from_le_bytes(b.try_into().unwrap()).abs());
            }
            assert!((0.4..0.6).contains(&peak), "{peak}");
        }
        assert!(
            !pactl(&["list", "short", "sources"])
                .unwrap()
                .contains(&source)
        );
    }
}
