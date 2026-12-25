use crate::extras;
use crate::pictures;
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

pub type Result<T> = std::result::Result<T, String>;
pub fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Deserialize, Debug)]
pub struct Job {
    pub kind: String,
    pub source: String,
    pub option: String,
}

fn youtube(text: &str) -> Result<String> {
    let s = text.trim();
    let raw = if s.starts_with("https://") || s.starts_with("http://") {
        s.to_owned()
    } else {
        format!("https://{s}")
    };
    let msg = "Vlož odkaz na jedno video z YouTube.";
    let url = url::Url::parse(&raw).map_err(|_| msg)?;
    let mut path = url.path_segments().ok_or(msg)?;
    let id = match url.host_str().unwrap_or_default() {
        "youtu.be" => path.next().map(String::from),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            match path.next() {
                Some("watch") => url
                    .query_pairs()
                    .find(|(k, _)| k == "v")
                    .map(|(_, v)| v.into_owned()),
                Some("shorts" | "live" | "embed") => path.next().map(String::from),
                _ => None,
            }
        }
        _ => None,
    }
    .ok_or(msg)?;
    if id.len() != 11
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(msg.into());
    }
    Ok(format!("https://www.youtube.com/watch?v={id}"))
}

pub fn tools() -> PathBuf {
    let dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join("tools");
    // Cargo places tests and local builds below target/. A distributed
    // release always uses its own tools directory, regardless of the CWD.
    if !dir.is_dir() {
        if let Some(root) = dir
            .ancestors()
            .find(|p| p.file_name().is_some_and(|s| s == "target"))
            .and_then(Path::parent)
            && root.join("Cargo.toml").is_file()
            && root.join("tools").is_dir()
        {
            return root.join("tools");
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Application Support/QUANT/tools");
        }
        // Packages and AppImages are read-only, so optional tools and models
        // can also live in the user's data folder.
        #[cfg(not(windows))]
        if let Some(user) = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        {
            return user.join("QUANT/tools");
        }
    }
    dir
}
/// Platform file name for a bundled tool. The interface and the job engine
/// always refer to the Windows names; Linux drops `.exe` and maps the ONNX
/// Runtime DLL to its shared library name.
pub fn tool_file_name(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_owned()
    }
    #[cfg(not(windows))]
    {
        if name == "onnxruntime.dll" {
            if cfg!(target_os = "macos") {
                "libonnxruntime.dylib".into()
            } else {
                "libonnxruntime.so".into()
            }
        } else {
            name.strip_suffix(".exe").unwrap_or(name).to_owned()
        }
    }
}
/// Homebrew keeps libraries outside PATH.
fn homebrew_lib(name: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") || !name.ends_with(".dylib") {
        return None;
    }
    ["/opt/homebrew/lib", "/usr/local/lib"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}
/// The regular Homebrew ffmpeg has no WebP, Theora or Vorbis encoder.
/// ffmpeg-full has them, but Homebrew does not link it into PATH.
fn homebrew_ffmpeg(name: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") || !matches!(name, "ffmpeg" | "ffprobe") {
        return None;
    }
    ["/opt/homebrew", "/usr/local"]
        .iter()
        .map(|dir| Path::new(dir).join("opt/ffmpeg-full/bin").join(name))
        .find(|p| p.is_file())
}
/// Bundled copy next to the executable first, otherwise whatever the system PATH provides.
pub fn tool(name: &str) -> PathBuf {
    let name = tool_file_name(name);
    let bundled = tools().join(&name);
    if bundled.is_file() {
        bundled
    } else if let Some(lib) = homebrew_lib(&name).or_else(|| homebrew_ffmpeg(&name)) {
        lib
    } else {
        PathBuf::from(name)
    }
}
pub fn hidden(mut cmd: Command) -> Command {
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.stdin(Stdio::null());
    cmd
}
/// RGBA8 pixels in display orientation followed by little-endian width and height.
/// Keep unassociated alpha so transparent pixels retain the source RGB values.
pub fn finder_pixels(path: &Path) -> Result<Vec<u8>> {
    if !path.is_absolute() || !path.is_file() {
        return Err("Vyber existující místní soubor.".into());
    }
    let img = pictures::read(path, |size, _, _| 3. * size)?.into_rgba8();
    let (w, h) = img.dimensions();
    let mut pixels = img.into_raw();
    // Growing by half for eight bytes would be a waste.
    pixels.reserve_exact(8);
    pixels.extend(w.to_le_bytes());
    pixels.extend(h.to_le_bytes());
    Ok(pixels)
}

const ONLINE: &[&str] = &[
    "ytvideo",
    "ytaudio",
    "tiktokvideo",
    "tiktokaudio",
    "twitchvideo",
    "twitchaudio",
    "kickvideo",
    "kickaudio",
    "instagramvideo",
    "instagramaudio",
    "streamablevideo",
    "streamableaudio",
    "dailymotionvideo",
    "dailymotionaudio",
    "twittervideo",
    "twitteraudio",
];
const RESIZABLE: &[&str] = &[
    "ytvideo",
    "twitchvideo",
    "kickvideo",
    "streamablevideo",
    "dailymotionvideo",
    "twittervideo",
];

pub fn dependencies() -> std::collections::BTreeMap<&'static str, Vec<&'static str>> {
    let dir = tools();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = |name: &str| {
        let name = tool_file_name(name);
        tool(&name).is_absolute()
            || std::env::split_paths(&path).any(|p| p.is_absolute() && p.join(&name).is_file())
    };
    let mut missing = std::collections::BTreeMap::new();
    let mut media = Vec::new();
    if !on_path("ffmpeg.exe") {
        media.push("FFmpeg");
    }
    for id in ["mega", "gif", "mute", "frame", "volume"] {
        missing.insert(id, media.clone());
    }
    for &id in extras::AUDIO.iter().chain(extras::VIDEO) {
        missing.insert(id, media.clone());
    }
    for &id in extras::IMAGE {
        missing.insert(id, Vec::new());
    }
    for id in [
        "count",
        "case",
        "lines",
        "json",
        "b64",
        "urlencode",
        "password",
        "uuid",
        "color",
        "epoch",
        "units",
        "percent",
        "watch",
        "countdown",
        "draw",
    ] {
        missing.insert(id, Vec::new());
    }
    missing.insert("extract", media.clone());
    missing.insert("compress", media.clone());
    missing.insert("clipping", media.clone());
    missing.insert("capture", media.clone());
    if !on_path("ffprobe.exe") {
        media.push("ffprobe");
    }
    for id in ["fit", "reframe", "voicesplit"] {
        missing.insert(id, media.clone());
    }
    if !on_path("node.exe") {
        media.push("Node.js");
    }
    let node_bundled = || {
        dir.join(tool_file_name("node.exe")).is_file()
            || (!cfg!(windows) && on_path("node.exe"))
    };
    let ytdlp_available = || {
        dir.join(tool_file_name("yt-dlp.exe")).is_file()
            || (!cfg!(windows) && on_path("yt-dlp.exe"))
    };
    if !ytdlp_available() {
        media.push("yt-dlp.exe");
    }
    for &id in ONLINE {
        missing.insert(id, media.clone());
    }
    let mut cutout = Vec::new();
    if !dir.join("u2netp.onnx").is_file() {
        cutout.push("u2netp.onnx");
    }
    let runtime_missing = if cfg!(windows) {
        !on_path("onnxruntime.dll")
            && !std::env::var_os("SystemRoot")
                .is_some_and(|p| PathBuf::from(p).join("System32/onnxruntime.dll").is_file())
    } else {
        !on_path("onnxruntime.dll")
    };
    if runtime_missing {
        cutout.push("ONNX Runtime");
    }
    missing.insert("cutout", cutout);
    for id in [
        "palette",
        "imageinfo",
        "contrast",
        "shades",
        "gradient",
        "finder",
        "convert",
        "qr",
        "resize",
        "clicker",
        "display",
        "mixer",
        "microphone",
        "phone",
        "voice",
        "narration",
        "screenshot",
        "ocr",
        "sorter",
        "island",
        "pocket",
        "pulse",
        "disk",
        "uninstall",
        "rotate",
        "symbols",
        "antiscreenshare",
    ] {
        missing.insert(id, Vec::new());
    }
    #[cfg(windows)]
    missing.insert("restore", Vec::new());
    #[cfg(not(windows))]
    missing.insert(
        "restore",
        if on_path("photorec") {
            Vec::new()
        } else {
            vec!["PhotoRec (testdisk)"]
        },
    );
    for item in [
        "translate",
        "filelink",
        "wifimic",
        "wificam",
        "deck",
        "portal",
        "touchpad",
        "clipboard",
        "second",
        "speaker",
    ] {
        missing.insert(
            item,
            if node_bundled() {
                vec![]
            } else {
                vec!["Node.js"]
            },
        );
    }
    #[cfg(not(windows))]
    {
        let tesseract = if on_path("tesseract") {
            Vec::new()
        } else {
            vec!["Tesseract OCR"]
        };
        let mut needed = if node_bundled() {
            Vec::new()
        } else {
            vec!["Node.js"]
        };
        needed.extend(tesseract.iter().copied());
        missing.insert("translate", needed);
        missing.insert("ocr", tesseract);
    }
    missing
}
pub fn media_url(job: &Job) -> Result<String> {
    if job.kind.starts_with("yt") {
        return youtube(&job.source);
    }
    let s = job.source.trim();
    let raw = if s.contains("://") {
        s.to_owned()
    } else {
        format!("https://{s}")
    };
    let msg = "Vlož veřejný odkaz na jeden klip nebo záznam z vybrané služby.";
    let url = url::Url::parse(&raw).map_err(|_| msg)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(msg.into());
    }
    let path = url.path().trim_matches('/');
    let parts = path.split('/').collect::<Vec<_>>();
    let safe = |s: &str| {
        !s.is_empty()
            && s.len() < 200
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    };
    if matches!(job.kind.as_str(), "instagramvideo" | "instagramaudio") {
        if !matches!(
            url.host_str(),
            Some("instagram.com" | "www.instagram.com" | "m.instagram.com")
        ) {
            return Err(msg.into());
        }
        let (kind, code) = match parts.as_slice() {
            [kind, code] => (*kind, *code),
            [user, kind, code] if !user.is_empty() => (*kind, *code),
            _ => return Err(msg.into()),
        };
        let kind = match kind {
            "reel" | "reels" => "reel",
            "p" | "tv" => kind,
            _ => return Err(msg.into()),
        };
        if !safe(code) {
            return Err(msg.into());
        }
        return Ok(format!("https://www.instagram.com/{kind}/{code}/"));
    }
    if matches!(job.kind.as_str(), "tiktokvideo" | "tiktokaudio") {
        let host = url.host_str().unwrap_or_default();
        let short = |code: &str| {
            (4..=64).contains(&code.len())
                && code
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        };
        let numeric =
            |s: &str| (10..=24).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit());
        return match (host, parts.as_slice()) {
            ("vm.tiktok.com" | "vt.tiktok.com", [code]) if short(code) => {
                Ok(format!("https://{host}/{code}/"))
            }
            ("tiktok.com" | "www.tiktok.com", ["t", code]) if short(code) => {
                Ok(format!("https://www.tiktok.com/t/{code}/"))
            }
            ("tiktok.com" | "www.tiktok.com" | "m.tiktok.com", [user, "video", id])
                if user.starts_with('@')
                    && (2..=65).contains(&user.len())
                    && user[1..]
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    && numeric(id) =>
            {
                Ok(format!("https://www.tiktok.com/{user}/video/{id}"))
            }
            _ => Err("Vlož odkaz na jedno video z TikToku.".into()),
        };
    }
    if !parts.iter().all(|s| safe(s)) {
        return Err(msg.into());
    }
    let host = url.host_str().unwrap_or_default();
    let numeric = |id: &str| id.len() <= 20 && id.bytes().all(|c| c.is_ascii_digit());
    if matches!(job.kind.as_str(), "streamablevideo" | "streamableaudio") {
        return match (host, parts.as_slice()) {
            ("streamable.com" | "www.streamable.com", [id] | ["e", id])
                if (2..=32).contains(&id.len())
                    && id.bytes().all(|c| c.is_ascii_alphanumeric()) =>
            {
                Ok(format!("https://streamable.com/{id}"))
            }
            _ => Err(msg.into()),
        };
    }
    if matches!(job.kind.as_str(), "dailymotionvideo" | "dailymotionaudio") {
        let code = match (host, parts.as_slice()) {
            ("www.dailymotion.com" | "dailymotion.com", ["video", code]) | ("dai.ly", [code]) => {
                code.split('_').next().unwrap_or_default()
            }
            _ => return Err(msg.into()),
        };
        if code.len() < 3 || !code.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return Err(msg.into());
        }
        return Ok(format!("https://www.dailymotion.com/video/{code}"));
    }
    if matches!(job.kind.as_str(), "twittervideo" | "twitteraudio") {
        if matches!(
            host,
            "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com" | "mobile.twitter.com"
        ) && let [user, "status", id, media @ ..] = parts.as_slice()
            && user.len() <= 15
            && !user.contains('-')
            && numeric(id)
        {
            // X adds the opened photo or video to the address.
            let video = match media {
                [] => String::new(),
                ["photo", n] if numeric(n) => String::new(),
                ["video", n] if numeric(n) => format!("/video/{n}"),
                _ => return Err(msg.into()),
            };
            return Ok(format!("https://twitter.com/{user}/status/{id}{video}"));
        }
        return Err(msg.into());
    }
    if job.kind.starts_with("twitch") {
        match (host, parts.as_slice()) {
            ("clips.twitch.tv", [id]) => return Ok(format!("https://clips.twitch.tv/{id}")),
            ("twitch.tv" | "www.twitch.tv" | "m.twitch.tv", [channel, "clip", id]) => {
                return Ok(format!("https://www.twitch.tv/{channel}/clip/{id}"));
            }
            ("twitch.tv" | "www.twitch.tv" | "m.twitch.tv", ["videos", id])
                if id.bytes().all(|c| c.is_ascii_digit()) =>
            {
                return Ok(format!("https://www.twitch.tv/videos/{id}"));
            }
            _ => {}
        }
    } else if matches!(job.kind.as_str(), "kickvideo" | "kickaudio")
        && matches!(host, "kick.com" | "www.kick.com")
    {
        match parts.as_slice() {
            [name, "videos", id]
                if id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') =>
            {
                return Ok(format!("https://kick.com/{name}/videos/{id}"));
            }
            [name, "clips", id] if id.starts_with("clip_") => {
                return Ok(format!("https://kick.com/{name}/clips/{id}"));
            }
            [name] => {
                if let Some((_, id)) = url
                    .query_pairs()
                    .find(|(k, v)| k == "clip" && v.starts_with("clip_") && safe(v))
                {
                    return Ok(format!("https://kick.com/{name}/clips/{id}"));
                }
            }
            _ => {}
        }
    }
    Err(msg.into())
}
#[cfg(test)]
mod link_tests {
    use super::*;
    #[test]
    fn additional_downloaders() {
        for (site, source, expected) in [
            (
                "streamable",
                "streamable.com/e/dnd1?ref=test",
                "https://streamable.com/dnd1",
            ),
            (
                "streamable",
                "streamable.com/123",
                "https://streamable.com/123",
            ),
            (
                "dailymotion",
                "dai.ly/x5e9eog",
                "https://www.dailymotion.com/video/x5e9eog",
            ),
            (
                "dailymotion",
                "dailymotion.com/video/x123_test",
                "https://www.dailymotion.com/video/x123",
            ),
            (
                "twitter",
                "x.com/Example/status/123456?s=20",
                "https://twitter.com/Example/status/123456",
            ),
            (
                "twitter",
                "https://x.com/Example/status/123456/video/2",
                "https://twitter.com/Example/status/123456/video/2",
            ),
            (
                "twitter",
                "x.com/Example/status/123456/photo/1",
                "https://twitter.com/Example/status/123456",
            ),
            (
                "twitter",
                "twitter.com/i/status/123",
                "https://twitter.com/i/status/123",
            ),
        ] {
            for (mode, quality, format) in [("audio", "192", "mp3"), ("video", "720", "mp4")] {
                let mut job = Job {
                    kind: format!("{site}{mode}"),
                    option: quality.into(),
                    source: source.into(),
                };
                assert_eq!(media_url(&job).unwrap(), expected);
                let cmd = yt(&job, Path::new(".")).unwrap();
                assert!(cmd.get_args().any(|arg| arg == format));
                assert_eq!(cmd.get_args().last().unwrap(), expected);
                for bad in [
                    "streamable.com/user/test",
                    "streamable.com.evil.example/123",
                    "x.com/test",
                    "x.com/test/status/test",
                    "x.com/test/status/123/video/x",
                    "x.com/test/status/123/likes/1",
                    "dai.ly/a%2Fb",
                    "dailymotion.com/playlist/x123",
                    "https://x.com@evil.example/user/status/123",
                    "kick.com/name/clips/clip_123",
                ] {
                    job.source = bad.into();
                    assert!(media_url(&job).is_err(), "{site} accepted {bad}");
                }
            }
        }
    }
    #[test]
    fn instagram_links_and_formats() {
        for kind in ["instagramvideo", "instagramaudio"] {
            let mut job = Job {
                kind: kind.into(),
                source: "instagram.com/demo/reels/A_B-12/?igsh=abc".into(),
                option: "192".into(),
            };
            assert_eq!(media_url(&job).unwrap(), "https://www.instagram.com/reel/A_B-12/");
            job.source = "https://www.instagram.com/p/ABC123/".into();
            let cmd = yt(&job, Path::new(".")).unwrap();
            let format = if kind == "instagramvideo" { "mp4" } else { "mp3" };
            assert!(cmd.get_args().any(|arg| arg == format));
            for bad in ["instagram.com/demo/", "instagram.com.example.org/p/abc", "instagram.com/p/a%2Fb"] {
                job.source = bad.into();
                assert!(media_url(&job).is_err());
            }
        }
    }
    #[test]
    fn shorts_and_tiktok() {
        for kind in ["ytvideo", "ytaudio"] {
            let job = Job {
                kind: kind.into(),
                source: "https://www.youtube.com/shorts/abcdefghijk?si=test".into(),
                option: "1080".into(),
            };
            assert_eq!(
                media_url(&job).unwrap(),
                "https://www.youtube.com/watch?v=abcdefghijk"
            );
        }
        for kind in ["tiktokvideo", "tiktokaudio"] {
            for source in [
                "https://www.tiktok.com/@demo.name/video/7212345678901234567?share=test",
                "vm.tiktok.com/ZM123456/",
                "https://vt.tiktok.com/ZM123456/",
                "www.tiktok.com/t/ZM123456/",
            ] {
                let job = Job {
                    kind: kind.into(),
                    source: source.into(),
                    option: "192".into(),
                };
                let url = media_url(&job).unwrap();
                assert!(!url.contains('?'));
                let cmd = yt(&job, Path::new(".")).unwrap();
                assert_eq!(cmd.get_args().last().unwrap(), std::ffi::OsStr::new(&url));
            }
        }
    }
    #[test]
    fn platforms() {
        for (kind, url, ok) in [
            ("tiktokvideo", "https://www.tiktok.com/@demo", false),
            (
                "tiktokaudio",
                "https://vm.tiktok.com.example.com/abcdef",
                false,
            ),
            ("tiktokvideo", "https://www.tiktok.com/@demo/live", false),
            ("twitchvideo", "https://www.twitch.tv/videos/123?t=12", true),
            ("twitchaudio", "clips.twitch.tv/GoodClip", true),
            ("twitchvideo", "www.twitch.tv/name/clip/ABC-def", true),
            (
                "kickvideo",
                "https://kick.com/name/videos/af637784-47c6-40c3-9bc5-be2fc0776bba",
                true,
            ),
            (
                "kickaudio",
                "kick.com/name?clip=clip_01HNVPCGM8YK6Y0B4ARPF5VHS3",
                true,
            ),
            ("twitchaudio", "https://kick.com/name/clips/clip_123", false),
            (
                "kickvideo",
                "https://kick.com.evil.example/name/clips/clip_123",
                false,
            ),
            ("twitchaudio", "file:///tmp/test", false),
            ("kickvideo", "https://kick.com/name", false),
        ] {
            let job = Job {
                kind: kind.into(),
                source: url.into(),
                option: "192".into(),
            };
            assert_eq!(media_url(&job).is_ok(), ok, "{url}");
        }
    }
}
mod download;
#[cfg(test)]
fn yt(job: &Job, dir: &Path) -> Result<Command> {
    yt_command(job, dir, download::Mode::Preferred)
}

fn yt_command(job: &Job, dir: &Path, mode: download::Mode) -> Result<Command> {
    #[cfg(windows)]
    let mut cmd = Command::new(tools().join("yt-dlp.exe"));
    #[cfg(not(windows))]
    let mut cmd = Command::new(tool("yt-dlp.exe"));
    cmd.current_dir(dir).args([
        "--ignore-config",
        "--no-playlist",
        "--no-remote-components",
        "--newline",
        "--progress-delta",
        "0.5",
        "--progress-template",
        "download:QUANT:%(progress._percent_str)s",
        "--no-colors",
        "--socket-timeout",
        "20",
        "--retries",
        "2",
        "--fragment-retries", "2",
        "--extractor-retries", "1",
        "--abort-on-unavailable-fragments",
        "--match-filter",
        "!is_live",
        "-o",
        "%(title).85s [%(id)s].%(ext)s",
    ]);
    #[cfg(windows)]
    cmd.arg("--windows-filenames");
    let ffmpeg = tool("ffmpeg.exe");
    if ffmpeg.is_absolute() {
        cmd.arg("--ffmpeg-location").arg(ffmpeg);
    }
    let node = tool("node.exe");
    cmd.arg("--js-runtimes").arg(if node.is_absolute() {
        format!("node:{}", node.display())
    } else {
        "node".into()
    });
    download::configure(&mut cmd, job, mode)?;
    if job.kind.starts_with("instagram") || job.kind.starts_with("twitter") {
        cmd.args(["--playlist-items", "1"]);
    }
    cmd.arg("--").arg(media_url(job)?);
    Ok(cmd)
}

fn ffmpeg(job: &Job, path: &Path) -> Result<Command> {
    let mut cmd = Command::new(tool("ffmpeg.exe"));
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-n",
        "-protocol_whitelist",
        "file,pipe",
    ]);
    if job.kind == "frame" {
        let at = job
            .option
            .parse::<f64>()
            .map_err(|_| "Neplatný čas snímku.")?;
        if !(0.0..=86400.0).contains(&at) {
            return Err("Neplatný čas snímku.".into());
        }
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    if job.kind == "repeat" {
        cmd.args(["-stream_loop", &extras::loops(&job.option)?]);
    }
    cmd.arg("-i").arg(&job.source);
    match job.kind.as_str() {
        k if extras::VIDEO.contains(&k) || extras::AUDIO.contains(&k) => {
            extras::filters(job, &mut cmd)?
        }
        "frame" => {
            cmd.args(["-map", "0:V:0", "-frames:v", "1", "-an", "-update", "1"]);
        }
        "volume" => {
            let value = job
                .option
                .parse::<u16>()
                .ok()
                .filter(|v| (1..=400).contains(v))
                .ok_or("Neplatná hlasitost.")?;
            cmd.args([
                "-map",
                "0:a:0",
                "-vn",
                "-af",
                &format!(
                    "volume={:.2},alimiter=limit=0.97:level=false{}",
                    value as f32 / 100.,
                    extras::LATENCY
                ),
                "-c:a",
                "libmp3lame",
                "-q:a",
                "2",
            ]);
        }
        "gif" if ["3", "5", "10"].contains(&job.option.as_str()) => {
            cmd.args(["-t",&job.option,"-map","0:V:0","-an","-vf","fps=12,scale=min(640\\,iw):-1:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse","-loop","0"]);
        }
        "mute" => {
            cmd.args([
                "-map",
                "0:V:0",
                "-an",
                "-vf",
                "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ]);
        }
        "compress" if ["23", "28", "33"].contains(&job.option.as_str()) => {
            cmd.args([
                "-map",
                "0:V:0",
                "-map",
                "0:a:0?",
                "-vf",
                "scale=trunc(iw/2)*2:trunc(ih/2)*2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "veryfast",
                "-crf",
                &job.option,
                "-threads",
                "6",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-movflags",
                "+faststart",
            ]);
        }
        "extract" => {
            cmd.args(["-map", "0:a:0", "-vn"]);
            match job.option.as_str() {
                "mp3" => cmd.args(["-c:a", "libmp3lame", "-q:a", "2"]),
                "wav" => cmd.args(["-c:a", "pcm_s16le"]),
                "flac" => cmd.args(["-c:a", "flac"]),
                _ => return Err("Neplatný formát.".into()),
            };
        }
        _ => return Err("Neplatná volba.".into()),
    }
    cmd.arg(path);
    Ok(cmd)
}

/// Errors start in Czech. The rest of the line, a file or a reason, stays.
const ENGLISH: &[(&str, &str)] = &[
    ("Vyber existující místní soubor.", "Choose a file that exists on this PC."),
    ("Vlož odkaz na jedno video z TikToku.", "Paste a link to one TikTok video."),
    ("Neplatný čas snímku.", "Invalid frame time."),
    ("Neplatný formát.", "Invalid format."),
    ("Neplatná volba.", "Invalid option."),
    ("Neplatná hlasitost.", "Invalid volume."),
    ("Neplatná maska.", "Invalid mask."),
    ("Zrušeno", "Cancelled"),
    ("Nelze spustit", "Can't start"),
    ("Převod se nepovedl.", "The conversion failed."),
    ("Video není dostupné. Zkus jiné veřejné video.", "This video is unavailable. Try another public video."),
    ("Služba vyžaduje přihlášení. Zkus jiné veřejné video.", "The service wants a sign-in. Try another public video."),
    ("Soubor neobsahuje požadovanou stopu.", "The file doesn't have the needed track."),
    ("Příliš mnoho souborů se stejným názvem.", "Too many files with the same name."),
    ("Čas je za koncem videa. Zvol dřívější snímek.", "The time is past the end. Choose an earlier frame."),
    ("Zadej 16 až 16384 px.", "Enter 16 to 16384 px."),
    ("Neznámý nástroj.", "Unknown tool."),
    ("Výsledek je prázdný.", "The result is empty."),
    ("Soubor se změnil nebo už není v knihovně. Obnov seznam.", "The file changed or left the library. Refresh the list."),
    ("Náhled se nepodařilo vytvořit.", "The preview couldn't be made."),
    ("Konec výřezu musí být aspoň půl sekundy za začátkem.", "The end must be at least half a second after the start."),
    ("Soubor není dostupný.", "The file isn't available."),
    ("Tento formát obrázku nelze otevřít.", "This image format can't be opened."),
    ("Vyber obrázek do 400 megapixelů.", "Choose an image up to 400 megapixels."),
    ("Na tak velký obrázek není dost volné paměti.", "There isn't enough free memory for an image this large."),
    ("Chybí složka Windows.", "The Windows folder is missing."),
    ("ONNX Runtime není dostupný.", "ONNX Runtime isn't available."),
    ("Nedaří se rozpoznat popředí. Zkus výraznější objekt.", "Can't find the foreground. Try a clearer object."),
    ("Text je pro QR kód příliš dlouhý.", "The text is too long for a QR code."),
    ("Soubor se nepodařilo přesunout do koše.", "The file couldn't be moved to the Recycle Bin."),
    ("Koš není k dispozici.", "The Recycle Bin isn't available."),
];
pub fn english(e: &str) -> String {
    let found = ENGLISH.iter().find_map(|(cs, en)| Some((en, e.strip_prefix(cs)?)));
    found.map_or(e.into(), |(en, rest)| format!("{en}{rest}"))
}
#[test]
fn every_error_has_english_text() {
    for source in [
        include_str!("engine.rs"),
        include_str!("pictures.rs"),
        include_str!("extras.rs"),
        include_str!("mega.rs"),
        include_str!("system.rs"),
        include_str!("workshop.rs"),
    ] {
        for line in source.lines().filter(|l| ["Err(", "ok_or", "map_err", "unwrap_or("].iter().any(|k| l.contains(k))) {
            for text in line.split('"').skip(1).step_by(2) {
                if text.chars().any(|c| "áčďéěíňóřšťúůýžČŘŠŽ".contains(c)) {
                    assert_ne!(english(text), text, "{line}");
                }
            }
        }
    }
    assert_eq!(english("Nelze spustit curl. x"), "Can't start curl. x");
}

pub(crate) fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::SeqCst) {
        Err("Zrušeno".into())
    } else {
        Ok(())
    }
}

static DOWNLOAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub fn download_percent() -> Option<usize> {
    DOWNLOAD.load(Ordering::Relaxed).checked_sub(1)
}
fn percent_line(line: &str) -> Option<usize> {
    let n: f32 = line
        .trim()
        .strip_prefix("QUANT:")?
        .trim()
        .strip_suffix('%')?
        .parse()
        .ok()?;
    (0.0..=100.0).contains(&n).then(|| n.round() as usize)
}
#[test]
fn download_lines() {
    assert_eq!(percent_line("QUANT:  24.7%"), Some(25));
    assert_eq!(percent_line("QUANT:  N/A"), None);
    assert_eq!(percent_line("other 23%"), None);
}
pub(crate) fn run(cmd: Command, dir: &Path, cancel: &AtomicBool) -> Result<()> {
    check(cancel)?;
    let log = dir.join("stderr.log");
    let report = Path::new(cmd.get_program())
        .file_name()
        .is_some_and(|s| s == tool_file_name("yt-dlp.exe").as_str());
    let mut cmd = hidden(cmd);
    let mut child = cmd
        .stdout(if report {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(fs::File::create(&log).map_err(err)?)
        .spawn()
        .map_err(|e| format!("Nelze spustit {}. {e}", cmd.get_program().to_string_lossy()))?;
    if let Some(pipe) = child.stdout.take() {
        thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(pipe)
                .split(b'\n')
                .map_while(|r| r.ok())
            {
                if let Some(n) = percent_line(&String::from_utf8_lossy(&line)) {
                    DOWNLOAD.store(n + 1, Ordering::Relaxed);
                }
            }
            DOWNLOAD.store(0, Ordering::Relaxed);
        });
    }
    loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            if status.success() {
                return Ok(());
            }
            let mut data = Vec::new();
            if let Ok(file) = fs::File::open(&log) {
                let _ = file.take(64000).read_to_end(&mut data);
            }
            let details = String::from_utf8_lossy(&data);
            if details.contains("video is unavailable") {
                return Err("Video není dostupné. Zkus jiné veřejné video.".into());
            }
            if details.contains("Sign in") {
                return Err("Služba vyžaduje přihlášení. Zkus jiné veřejné video.".into());
            }
            if details.contains("matches no streams") {
                return Err("Soubor neobsahuje požadovanou stopu.".into());
            }
            let line = details
                .lines()
                .find(|x| x.starts_with("ERROR"))
                .or_else(|| details.lines().next())
                .unwrap_or("Převod se nepovedl.");
            return Err(line.chars().take(350).collect());
        }
        if cancel.load(Ordering::SeqCst) {
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill.exe")
                    .creation_flags(0x08000000)
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .output();
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err("Zrušeno".into());
        }
        thread::sleep(Duration::from_millis(150));
    }
}

// Create the final name only after the conversion succeeds. Never replace an existing file.
pub fn publish(path: &Path, output: &Path) -> Result<PathBuf> {
    publish_with(path, output, |from, to| fs::hard_link(from, to))
}
/// Copies into a hidden name in `output`, so an interrupted copy never looks finished.
fn stage(from: &mut impl std::io::Read, output: &Path) -> Result<tempfile::NamedTempFile> {
    let mut options = tempfile::Builder::new();
    options.prefix(".quant-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        options.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temp = options.tempfile_in(output).map_err(err)?;
    std::io::copy(from, &mut temp).map_err(err)?;
    temp.as_file().sync_all().map_err(err)?;
    Ok(temp)
}
fn publish_with(
    path: &Path,
    output: &Path,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf> {
    let mut copy = None;
    let stem = path.file_stem().unwrap().to_string_lossy();
    let ext = path.extension().unwrap().to_string_lossy();
    for i in 1..=9999 {
        let name = if i == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let dest = output.join(name);
        match link(path, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                let temp = match copy.take() {
                    Some(temp) => temp,
                    None => stage(&mut fs::File::open(path).map_err(err)?, output)?,
                };
                match temp.persist_noclobber(&dest) {
                    Ok(_) => return Ok(dest),
                    Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        copy = Some(e.file)
                    }
                    Err(e) => return Err(err(e.error)),
                }
            }
        }
    }
    Err("Příliš mnoho souborů se stejným názvem.".into())
}

// Some clip services advertise only the source format or omit its dimensions.
fn cap_video(file: PathBuf, max: &str, dir: &Path, cancel: &AtomicBool) -> Result<PathBuf> {
    check(cancel)?;
    let height = hidden(Command::new(tool("ffprobe.exe")))
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=height",
            "-of",
            "csv=p=0",
        ])
        .arg(&file)
        .output()
        .map_err(err)?;
    let h = String::from_utf8_lossy(&height.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|_| "Soubor neobsahuje požadovanou stopu.")?;
    let limit = max.parse::<u32>().map_err(|_| "Neplatná volba.")?;
    if h <= limit {
        return Ok(file);
    }
    let sub = dir.join("scaled");
    fs::create_dir(&sub).map_err(err)?;
    let dest = sub.join(file.file_name().unwrap());
    let mut cmd = Command::new(tool("ffmpeg.exe"));
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-n",
        "-protocol_whitelist",
        "file,pipe",
        "-i",
    ])
    .arg(&file)
    .args([
        "-map",
        "0:V:0",
        "-map",
        "0:a:0?",
        "-vf",
        &format!("scale=-2:{limit}"),
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-threads",
        "4",
        "-crf",
        "19",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
    ])
    .arg(&dest);
    run(cmd, dir, cancel)?;
    Ok(dest)
}

pub fn process(job: Job, output: &Path, cancel: &AtomicBool) -> Result<PathBuf> {
    let mut files = process_many(job, output, cancel)?;
    Ok(files.remove(0))
}

/// Like `process`, for tools which can make more files from one.
pub fn process_many(job: Job, output: &Path, cancel: &AtomicBool) -> Result<Vec<PathBuf>> {
    check(cancel)?;
    fs::create_dir_all(output).map_err(err)?;
    let tmp = tempfile::Builder::new()
        .prefix(".quant-")
        .tempdir_in(output)
        .map_err(err)?;
    let dir = tmp.path();
    let src = Path::new(&job.source);
    let opt = job.option.as_str();
    let kind = job.kind.as_str();
    if !ONLINE.contains(&kind) && kind != "qr" && (!src.is_absolute() || !src.is_file()) {
        return Err("Vyber existující místní soubor.".into());
    }
    let stem = src
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .take(80)
        .collect::<String>();
    let path = match kind {
        "fit" | "reframe" => crate::workshop::video(&job, dir, &stem, cancel)?,
        "mega" => crate::mega::convert(&job, dir, &stem, cancel)?,
        "paper" => crate::document::process(&job, dir, &stem, cancel)?,
        k if ONLINE.contains(&k) => download::fetch(&job, dir, cancel)?,
        k if extras::VIDEO.contains(&k) || extras::AUDIO.contains(&k) => {
            let ext = if extras::AUDIO.contains(&k) {
                "mp3"
            } else {
                "mp4"
            };
            let file = dir.join(format!("{stem} - {k}.{ext}"));
            run(ffmpeg(&job, &file)?, dir, cancel)?;
            file
        }
        k if extras::IMAGE.contains(&k) => {
            let ext = if k == "jpeg" { "jpg" } else { "png" };
            let file = dir.join(format!("{stem} - {k}.{ext}"));
            extras::picture(&job, &file)?;
            file
        }
        "frame" | "volume" => {
            let file = dir.join(if kind == "frame" {
                format!("{stem} - snimek.png")
            } else {
                format!("{stem} - hlasitost.mp3")
            });
            run(ffmpeg(&job, &file)?, dir, cancel)?;
            if kind == "frame" && !file.is_file() {
                return Err("Čas je za koncem videa. Zvol dřívější snímek.".into());
            }
            file
        }
        "gif" | "mute" => {
            let file = dir.join(if kind == "gif" {
                format!("{stem} - animace.gif")
            } else {
                format!("{stem} - bez zvuku.mp4")
            });
            run(ffmpeg(&job, &file)?, dir, cancel)?;
            file
        }
        "compress" | "extract" => {
            let file = if kind == "compress" {
                dir.join(format!("{stem} - mensi.mp4"))
            } else {
                if !["mp3", "wav", "flac"].contains(&opt) {
                    return Err("Neplatný formát.".into());
                }
                dir.join(format!("{stem} - zvuk.{opt}"))
            };
            run(ffmpeg(&job, &file)?, dir, cancel)?;
            file
        }
        "cutout" | "convert" | "resize" | "rotate" => {
            let img = pictures::read(src, |size, w, h| match kind {
                "resize" => pictures::resize_need(size, w, h, opt.parse().unwrap_or(1)),
                // The model itself takes over half a gigabyte.
                "cutout" => 3. * size + 700e6,
                _ => 3. * size,
            })?;
            let (img, tag, ext) = match kind {
                "rotate" => {
                    let rotated = match opt {
                        "left" => img.rotate270(),
                        "right" => img.rotate90(),
                        "half" => img.rotate180(),
                        "mirror" => img.fliph(),
                        _ => return Err("Neplatná volba.".into()),
                    };
                    (rotated, "otoceno", "png")
                }
                "cutout" => (
                    pictures::cutout(img, &tools().join("u2netp.onnx"))?,
                    "bez pozadi",
                    "png",
                ),
                "convert" if ["png", "jpg", "webp"].contains(&opt) => (img, "prevod", opt),
                "resize" => {
                    let edge = opt
                        .parse::<u32>()
                        .ok()
                        .filter(|n| (16..=16384).contains(n))
                        .ok_or("Zadej 16 až 16384 px.")?;
                    (pictures::resize(img, edge), "zmenseno", "png")
                }
                _ => return Err("Neplatný formát.".into()),
            };
            let file = dir.join(format!("{stem} - {tag}.{ext}"));
            check(cancel)?;
            pictures::save(img, &file, ext)?;
            file
        }
        "qr" => {
            let file = dir.join("QR kod.png");
            pictures::qr(&job.source)?.save(&file).map_err(err)?;
            file
        }
        _ => return Err("Neznámý nástroj.".into()),
    };
    check(cancel)?;
    let mut files = vec![path.clone()];
    if path.is_dir() {
        files = fs::read_dir(&path).map_err(err)?.flatten().map(|e| e.path()).collect();
        files.sort();
    }
    let mut done = Vec::new();
    for file in files {
        if fs::metadata(&file).map_err(err)?.len() == 0 {
            continue;
        }
        let output = output.join(subfolder(&file.file_name().unwrap().to_string_lossy()));
        fs::create_dir_all(&output).map_err(err)?;
        done.push(publish(&file, &output)?);
    }
    if done.is_empty() {
        return Err("Výsledek je prázdný.".into());
    }
    Ok(done)
}

#[derive(Serialize, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub modified: u64,
}

/// The output folder keeps one subfolder per kind of result.
pub const SUBFOLDERS: [&str; 8] = ["Clips", "Recordings", "Voice", "Videos", "Audio", "Images", "Documents", "Phone"];
pub fn subfolder(name: &str) -> &'static str {
    match library_kind(name) {
        Some("clip") => "Clips",
        Some("recording") => "Recordings",
        Some("voice") => "Voice",
        Some("video") => "Videos",
        Some("audio") => "Audio",
        Some("image") if !name.ends_with(".gif") => "Images",
        Some(_) => "Videos",
        // The library does not list these, the converter still makes them.
        None => match name.rsplit('.').next().unwrap_or_default() {
            "pdf" | "txt" | "srt" | "vtt" | "ass" => "Documents",
            "m4v" | "ts" | "flv" | "ogv" => "Videos",
            "aiff" | "wma" | "ac3" | "caf" => "Audio",
            _ => "Images",
        },
    }
}
/// Moves QUANT media from older versions out of the root into the
/// subfolders. Only files QUANT named itself, the folder may hold other files.
pub fn tidy(folder: &Path) {
    for e in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name.starts_with("QUANT ")
            || matches!(library_kind(&name), Some("clip" | "recording"));
        if ours && path.is_file() && library_kind(&name).is_some() {
            let name = e.file_name();
            let dir = folder.join(subfolder(&name.to_string_lossy()));
            if fs::create_dir_all(&dir).is_ok() && !dir.join(&name).exists() {
                let _ = crate::system::move_without_overwrite(&path, &dir.join(&name));
            }
        }
    }
}
/// True for files in the output folder or one of its subfolders.
fn in_library(folder: &Path, path: &Path) -> bool {
    path.parent()
        .is_some_and(|p| p == folder || p.parent() == Some(folder))
}
fn library_kind(name: &str) -> Option<&'static str> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mp4" | "mkv" | "mov" | "webm" | "avi"
            if name.starts_with("QUANT Clip")
                || name.starts_with("Quiver Clip")
                || name.starts_with("Vectra Clip")
                || name.starts_with("Vectra-Clip-") =>
        {
            "clip"
        }
        "mp4" | "mkv" | "mov" | "webm" | "avi"
            if name.starts_with("QUANT Recording")
                || name.starts_with("Quiver Recording")
                || name.starts_with("Vectra Recording")
                || name.starts_with("Vectra-Recording-") =>
        {
            "recording"
        }
        "wav" if name.starts_with("QUANT Voice") => "voice",
        "jpeg" | "gif" => "image",
        // Everything the converter can make, except documents.
        "pdf" => return None,
        e if crate::mega::VIDEO.contains(&e) => "video",
        e if crate::mega::AUDIO.contains(&e) => "audio",
        e if crate::mega::IMAGE.contains(&e) => "image",
        _ => return None,
    })
}
pub fn library(folder: &Path) -> Vec<Entry> {
    let dirs = std::iter::once((folder.to_owned(), ""))
        .chain(SUBFOLDERS.iter().map(|s| (folder.join(s), *s)));
    let mut list: Vec<Entry> = dirs
        .flat_map(|(d, sub)| {
            let files = fs::read_dir(d).into_iter().flatten().flatten();
            files.map(move |e| (e, sub))
        })
        .filter_map(|(e, sub)| {
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            let name = e.file_name().to_string_lossy().into_owned();
            // A renamed capture has only its folder left to tell what it is.
            let kind = match (sub, library_kind(&name)?) {
                ("Clips", "video") => "clip",
                ("Recordings", "video") => "recording",
                ("Voice", "audio") => "voice",
                (_, kind) => kind,
            };
            let modified = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis() as u64;
            Some(Entry {
                path: e.path(),
                name,
                kind,
                size: meta.len(),
                modified,
            })
        })
        .collect();
    list.sort_by(|a, b| b.modified.cmp(&a.modified));
    list
}

pub fn trash_entry(
    folder: &Path,
    path: &Path,
    size: u64,
    modified: u64,
    cache: &Path,
) -> Result<()> {
    if !in_library(folder, path)
        || !path.is_absolute()
        || !path.is_file()
        || fs::symlink_metadata(path).map_err(err)?.is_symlink()
        || !library(folder)
            .iter()
            .any(|e| e.path == path && e.size == size && e.modified == modified)
    {
        return Err("Soubor se změnil nebo už není v knihovně. Obnov seznam.".into());
    }
    let thumb = thumbnail_path(path, cache)?;
    crate::system::trash(path)?;
    if thumb.is_file() {
        let _ = fs::remove_file(thumb);
    }
    Ok(())
}
/// Copies files into another folder. An existing file is never replaced, the copy
/// gets a number instead. Returns the finished copies and the first error.
pub fn export(files: &[PathBuf], folder: &Path, cancel: &AtomicBool) -> (Vec<PathBuf>, String) {
    let mut done = vec![];
    for file in files {
        match export_file(file, folder, cancel) {
            Ok(path) => done.push(path),
            Err(e) => return (done, e),
        }
    }
    (done, String::new())
}
fn export_file(file: &Path, folder: &Path, cancel: &AtomicBool) -> Result<PathBuf> {
    use std::io::Write;
    let stem = file.file_stem().ok_or("missing")?.to_string_lossy();
    let ext = file.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut input = fs::File::open(file).map_err(|_| "missing")?;
    // A copy that was cut off must not look like a finished file.
    let mut part = tempfile::Builder::new()
        .prefix(".quant-")
        .suffix(".part")
        .tempfile_in(folder)
        .map_err(err)?;
    let mut buffer = vec![0; 1 << 20];
    loop {
        check(cancel)?;
        match input.read(&mut buffer).map_err(err)? {
            0 => break,
            n => part.write_all(&buffer[..n]).map_err(err)?,
        }
    }
    if let Ok(time) = input.metadata().and_then(|m| m.modified()) {
        let _ = part.as_file().set_modified(time);
    }
    for n in 1.. {
        let name = if n == 1 { format!("{stem}{ext}") } else { format!("{stem} ({n}){ext}") };
        let path = folder.join(name);
        match part.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(e) if path.exists() => part = e.file,
            Err(e) => return Err(err(e.error)),
        }
    }
    unreachable!()
}
#[test]
fn export_keeps_existing_files() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = from.path().join("Clip 1.mp4");
    fs::write(&file, b"new").unwrap();
    fs::write(to.path().join("Clip 1.mp4"), b"old").unwrap();
    let files = [file.clone(), file.clone()];
    let (done, error) = export(&files, to.path(), &AtomicBool::new(false));
    assert_eq!(error, "");
    assert_eq!(done, [to.path().join("Clip 1 (2).mp4"), to.path().join("Clip 1 (3).mp4")]);
    assert_eq!(fs::read(to.path().join("Clip 1.mp4")).unwrap(), b"old");
    assert_eq!(fs::read(&done[0]).unwrap(), b"new");
    let time = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
    assert_eq!(time(&done[0]), time(&file));
    let (done, error) = export(&files, to.path(), &AtomicBool::new(true));
    assert!(done.is_empty() && error == "Zrušeno");
    assert_eq!(fs::read_dir(to.path()).unwrap().count(), 3);
}
fn thumbnail_path(file: &Path, cache: &Path) -> Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let meta = fs::metadata(file).map_err(err)?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (file, meta.len(), meta.modified().ok()).hash(&mut h);
    Ok(cache.join(format!("{:016x}.jpg", h.finish())))
}
pub fn thumbnail(file: &Path, cache: &Path) -> Result<PathBuf> {
    let thumb = thumbnail_path(file, cache)?;
    if thumb.is_file() {
        return Ok(thumb);
    }
    fs::create_dir_all(cache).map_err(err)?;
    let tmp = thumb.with_extension("tmp.jpg");
    for seek in ["1", "0"] {
        let ok = hidden(Command::new(tool("ffmpeg.exe")))
            .args([
                "-v",
                "error",
                "-y",
                "-nostdin",
                "-protocol_whitelist",
                "file",
                "-ss",
                seek,
                "-i",
            ])
            .arg(file)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=480:270:force_original_aspect_ratio=decrease",
                "-q:v",
                "4",
            ])
            .arg(&tmp)
            .status()
            .map_err(err)?
            .success();
        if ok && tmp.is_file() {
            fs::rename(&tmp, &thumb).map_err(err)?;
            return Ok(thumb);
        }
    }
    Err("Náhled se nepodařilo vytvořit.".into())
}

/// Opens a picture for the preview. FFmpeg reads the formats this app does not.
pub fn open_picture(file: &Path) -> Result<image::DynamicImage> {
    image::open(file).or_else(|_| {
        let out = hidden(Command::new(tool("ffmpeg.exe")))
            .args(["-v", "error", "-nostdin", "-protocol_whitelist", "file,pipe", "-i"])
            .arg(file)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale='min(1500,iw)':'min(1000,ih)':force_original_aspect_ratio=decrease",
                "-c:v",
                "png",
                "-f",
                "image2pipe",
                "-",
            ])
            .output()
            .map_err(err)?;
        image::load_from_memory(&out.stdout).map_err(err)
    })
}

/// Stream copy, so the cut snaps to the nearest earlier keyframe (QUANT records one per second).
pub fn trim(file: &Path, start: f64, end: f64) -> Result<PathBuf> {
    if !(start >= 0.0 && end - start >= 0.5) {
        return Err("Konec výřezu musí být aspoň půl sekundy za začátkem.".into());
    }
    let folder = file.parent().ok_or("Soubor není dostupný.")?;
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let tmp = tempfile::Builder::new()
        .prefix(".quant-")
        .tempdir_in(folder)
        .map_err(err)?;
    let out = tmp.path().join(format!("{stem} (výřez).{ext}"));
    let mut cmd = hidden(Command::new(tool("ffmpeg.exe")));
    cmd.args([
        "-v",
        "error",
        "-ss",
        &format!("{start:.3}"),
        "-to",
        &format!("{end:.3}"),
        "-i",
    ])
    .arg(file)
    .args(["-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero"]);
    if ext.eq_ignore_ascii_case("mp4") {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(&out);
    run(cmd, tmp.path(), &AtomicBool::new(false))?;
    publish(&out, folder)
}

/// Names of devices, which Windows reserves with any extension.
pub fn reserved(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").trim().to_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|port| {
            let mut rest = base.strip_prefix(port).unwrap_or("").chars();
            rest.next().is_some_and(|c| c.is_ascii_digit() || "¹²³".contains(c)) && rest.next().is_none()
        })
}

pub fn rename_entry(folder: &Path, entry: &Entry, name: &str, cache: &Path) -> Result<PathBuf> {
    let ext = entry
        .path
        .extension()
        .and_then(|s| s.to_str())
        .ok_or("invalidName")?;
    let name = name.trim();
    let stem = match name.rsplit_once('.') {
        Some((s, x)) if x.eq_ignore_ascii_case(ext) => s,
        _ => name,
    };
    if stem.is_empty()
        || stem.ends_with(['.', ' '])
        || stem
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
        || stem.encode_utf16().count() + 1 + ext.len() > 255
        || reserved(stem)
    {
        return Err("invalidName".into());
    }
    if !in_library(folder, &entry.path)
        || !folder.is_absolute()
        || entry.path.is_symlink()
        || !library(folder)
            .iter()
            .any(|e| e.path == entry.path && e.size == entry.size && e.modified == entry.modified)
    {
        return Err("missing".into());
    }
    let target = entry.path.with_file_name(format!("{stem}.{ext}"));
    if target == entry.path {
        return Ok(target);
    }
    let old = thumbnail_path(&entry.path, cache)?;
    crate::system::move_without_overwrite(&entry.path, &target)?;
    if old.is_file() {
        let _ = fs::remove_file(old);
    }
    Ok(target)
}

#[test]
fn every_result_has_the_right_folder() {
    for (folder, list) in [
        ("Videos", "mp4 mkv mov webm avi m4v ts flv ogv gif"),
        ("Audio", "mp3 wav flac m4a aac opus ogg aiff wma ac3 caf"),
        ("Images", "png jpg webp bmp tiff ico avif tga ppm"),
        ("Documents", "pdf txt srt vtt ass"),
    ] {
        for ext in list.split(' ') {
            assert_eq!(subfolder(&format!("My file - QUANT.{ext}")), folder, "{ext}");
        }
    }
}
#[test]
fn renamed_captures_keep_their_category() {
    let d = tempfile::tempdir().unwrap();
    for (dir, name, kind) in [
        ("Clips", "QUANT Clip 1.mp4", "clip"),
        ("Recordings", "QUANT Recording 1.mp4", "recording"),
        ("Voice", "QUANT Voice 1.wav", "voice"),
        ("Videos", "holiday.mp4", "video"),
        ("Audio", "song.wav", "audio"),
        ("Clips", "cover.png", "image"),
    ] {
        fs::create_dir_all(d.path().join(dir)).unwrap();
        let old = d.path().join(dir).join(name);
        fs::write(&old, b"a").unwrap();
        let entry = library(d.path()).pop().unwrap();
        assert_eq!(entry.kind, kind, "{name}");
        let new = rename_entry(d.path(), &entry, "Gameplay", d.path()).unwrap();
        let entry = library(d.path()).pop().unwrap();
        assert_eq!((entry.path, entry.kind), (new.clone(), kind));
        fs::remove_file(new).unwrap();
    }
}
#[test]
fn a_copied_result_appears_only_when_complete() {
    use std::io::{Error, ErrorKind, Read};
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("song.mp3");
    fs::write(&src, b"whole").unwrap();
    let out = d.path().join("Audio");
    fs::create_dir(&out).unwrap();
    // As on a drive without hard links.
    let no_links = |_: &Path, _: &Path| Err(ErrorKind::Unsupported.into());
    assert_eq!(publish_with(&src, &out, no_links).unwrap(), out.join("song.mp3"));
    fs::write(out.join("song.mp3"), b"mine").unwrap();
    let second = publish_with(&src, &out, no_links).unwrap();
    assert_eq!(second, out.join("song (2).mp3"));
    assert_eq!(fs::read(&second).unwrap(), b"whole");
    assert_eq!(fs::read(out.join("song.mp3")).unwrap(), b"mine");
    assert_eq!(fs::read(&src).unwrap(), b"whole");
    // A copy that breaks half way.
    struct Broken<'a>(&'a Path, bool);
    impl Read for Broken<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if std::mem::replace(&mut self.1, true) {
                assert_eq!(library(self.0).len(), 2);
                return Err(Error::other("unplugged"));
            }
            buf[0] = 1;
            Ok(1)
        }
    }
    assert!(stage(&mut Broken(&out, false), &out).is_err());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
}
#[test]
fn rename_preserves_files() {
    let d = tempfile::tempdir().unwrap();
    let folder = d.path();
    let old = folder.join("a.mp4");
    fs::write(&old, b"a").unwrap();
    let entry = library(folder).pop().unwrap();
    fs::write(folder.join("b.mp4"), b"b").unwrap();
    for invalid in ["", "../x", "x\\y", "b", "a:stream", "CON", "com1.txt", ".."] {
        assert!(rename_entry(folder, &entry, invalid, folder).is_err());
    }
    assert_eq!(fs::read(folder.join("b.mp4")).unwrap(), b"b");
    let new = rename_entry(folder, &entry, "Nový klip.mp4", folder).unwrap();
    assert_eq!(new, folder.join("Nový klip.mp4"));
    assert_eq!(fs::read(new).unwrap(), b"a");
    assert!(!old.exists());
}
