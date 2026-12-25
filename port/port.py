"""Applies the macOS port to a QUANT checkout. Every edit must match exactly once."""
import pathlib
import shutil
import sys

here = pathlib.Path(__file__).parent
root = pathlib.Path(sys.argv[1])


def edit(name, *changes):
    path = root / name
    text = path.read_text(encoding="utf-8")
    for old, new in changes:
        found = text.count(old)
        if found != 1:
            sys.exit(f"{name}: expected 1 match, found {found}:\n{old}")
        text = text.replace(old, new)
    path.write_text(text, encoding="utf-8")


shutil.copy(here / "system.rs", root / "src/macos/system.rs")

edit(
    "Cargo.toml",
    (
        """[target.'cfg(not(windows))'.dependencies]
arboard={version="3.7",default-features=false,features=["image-data","wayland-data-control"]}
wayland-client = "0.31"
wayland-protocols-wlr = { version = "0.3", features = ["client"] }
ab_glyph = "0.2"
x11rb = { version = "0.13", features = ["randr"] }
cpal = "0.18"
libc = "0.2"
zbus = "5"
""",
        """[target.'cfg(not(windows))'.dependencies]
ab_glyph = "0.2"
cpal = "0.18"
libc = "0.2"

[target.'cfg(not(any(windows, target_os = "macos")))'.dependencies]
arboard={version="3.7",default-features=false,features=["image-data","wayland-data-control"]}
wayland-client = "0.31"
wayland-protocols-wlr = { version = "0.3", features = ["client"] }
x11rb = { version = "0.13", features = ["randr"] }
zbus = "5"

[target.'cfg(target_os = "macos")'.dependencies]
trash = "5"
""",
    ),
)

edit(
    "src/system.rs",
    (
        "#[cfg(not(windows))]\nmod platform {",
        '#[cfg(target_os = "macos")]\n#[path = "macos/system.rs"]\nmod platform;\n\n'
        '#[cfg(not(any(windows, target_os = "macos")))]\nmod platform {',
    ),
)

edit(
    "src/engine.rs",
    (
        "        // Packages and AppImages are read-only, so optional tools and models\n",
        """        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Application Support/QUANT/tools");
        }
        // Packages and AppImages are read-only, so optional tools and models
""",
    ),
    (
        '            "libonnxruntime.so".into()\n',
        """            if cfg!(target_os = "macos") {
                "libonnxruntime.dylib".into()
            } else {
                "libonnxruntime.so".into()
            }
""",
    ),
    (
        "/// Bundled copy next to the executable first, otherwise whatever the system PATH provides.\n",
        """/// Homebrew keeps libraries outside PATH.
fn homebrew_lib(name: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") || !name.ends_with(".dylib") {
        return None;
    }
    ["/opt/homebrew/lib", "/usr/local/lib"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}
/// Bundled copy next to the executable first, otherwise whatever the system PATH provides.
""",
    ),
    (
        "        bundled\n    } else {\n        PathBuf::from(name)\n",
        "        bundled\n    } else if let Some(lib) = homebrew_lib(&name) {\n        lib\n"
        "    } else {\n        PathBuf::from(name)\n",
    ),
)

HOME = """    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {{
        return PathBuf::from(home).join("Library/{}/QUANT");
    }}
"""
edit(
    "src/linux_app.rs",
    (
        '#[path = "linux/colour.rs"]\n',
        '#[cfg_attr(target_os = "macos", path = "macos/colour.rs")]\n'
        '#[cfg_attr(not(target_os = "macos"), path = "linux/colour.rs")]\n',
    ),
    (
        '#[path = "linux/input.rs"]\n',
        '#[cfg_attr(target_os = "macos", path = "macos/input.rs")]\n'
        '#[cfg_attr(not(target_os = "macos"), path = "linux/input.rs")]\n',
    ),
    (
        "const BG: Color32 =",
        'const OS: &str = if cfg!(target_os = "macos") {\n    "macOS"\n} else {\n    "Linux"\n};\n'
        "const BG: Color32 =",
    ),
    ("fn config_dir() -> PathBuf {\n", "fn config_dir() -> PathBuf {\n" + HOME.format("Application Support")),
    ("fn cache_dir() -> PathBuf {\n", "fn cache_dir() -> PathBuf {\n" + HOME.format("Caches")),
    (
        "fn system_font(style: &str) -> Option<egui::FontData> {\n",
        """#[cfg(target_os = "macos")]
fn system_font(style: &str) -> Option<egui::FontData> {
    let bytes = fs::read("/System/Library/Fonts/Helvetica.ttc").ok()?;
    let index = u32::from(style == "semibold");
    // egui panics on fonts it cannot parse.
    ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
    let mut data = egui::FontData::from_owned(bytes);
    data.index = index;
    Some(data)
}

#[cfg(not(target_os = "macos"))]
fn system_font(style: &str) -> Option<egui::FontData> {
""",
    ),
    (
        "fn supported(t: &Tool) -> bool {\n",
        """/// These still depend on Linux programs or devices.
const NOT_ON_MACOS: [&str; 16] = [
    "capture", "clipping", "mixer", "microphone", "voice", "clicker", "display", "uninstall",
    "limiter", "restore", "cover", "wifimic", "wificam", "touchpad", "second", "speaker",
];

fn supported(t: &Tool) -> bool {
    if cfg!(target_os = "macos") && NOT_ON_MACOS.contains(&t.kind.as_str()) {
        return false;
    }
""",
    ),
    (
        '                    "Tento nástroj zatím není v linuxové verzi dostupný.",\n'
        '                    "This tool is not available in the Linux build yet.",\n',
        """                    if cfg!(target_os = "macos") {
                        "Tento nástroj zatím není na macOS dostupný."
                    } else {
                        "Tento nástroj zatím není v linuxové verzi dostupný."
                    },
                    if cfg!(target_os = "macos") {
                        "This tool is not available on macOS yet."
                    } else {
                        "This tool is not available in the Linux build yet."
                    },
""",
    ),
    ('"QUANT {} · Linux build\\n{}"', '"QUANT {} · {OS} build\\n{}"'),
    ('"QUANT {} (Linux)\\n\\', '"QUANT {} ({OS})\\n\\'),
    ("List catalog tools and Linux support status", "List catalog tools and their support status"),
    (
        'if supported(t) { "linux" } else { "win" }',
        'match (supported(t), cfg!(target_os = "macos")) {\n'
        '                (true, true) => "macos",\n'
        '                (true, false) => "linux",\n'
        '                (false, true) => "-",\n'
        '                (false, false) => "win",\n'
        '            }',
    ),
    ('"\\n{} tools, {} available on Linux"', '"\\n{} tools, {} available on {OS}"'),
    ("is not available in the Linux build\");", "is not available in the {OS} build\");"),
    (
        "pub fn run() -> eframe::Result {\n",
        """/// Apps opened from Finder only see the system PATH, not Homebrew.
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
""",
    ),
    (
        "    #[test]\n    fn every_catalog_tool_is_available() {\n",
        "    #[test]\n    #[cfg(not(target_os = \"macos\"))]\n    fn every_catalog_tool_is_available() {\n",
    ),
)

edit(
    "src/linux/screen.rs",
    (
        "    os::unix::{\n        net::{UnixListener, UnixStream},\n        process::CommandExt,\n    },\n",
        "    os::unix::net::{UnixListener, UnixStream},\n",
    ),
    (
        '    if on_path("gpu-screen-recorder") {\n        Some(Backend::Gsr)\n',
        '    if cfg!(target_os = "macos") {\n        None\n'
        '    } else if on_path("gpu-screen-recorder") {\n        Some(Backend::Gsr)\n',
    ),
    (
        "        unsafe {\n            cmd.pre_exec(|| {\n",
        '        #[cfg(target_os = "linux")]\n        unsafe {\n'
        "            use std::os::unix::process::CommandExt;\n            cmd.pre_exec(|| {\n",
    ),
    (
        "fn notify(title: &str, text: &str) {\n",
        """#[cfg(target_os = "macos")]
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
""",
    ),
    (
        "        ui.add_space(8.);\n        hub.shortcut(\n",
        """        ui.add_space(8.);
        // Global shortcuts are not ported to macOS yet.
        if cfg!(target_os = "macos") {
            hub.feedback(ui);
            return;
        }
        hub.shortcut(
""",
    ),
)

NOT_MAC = '#[cfg(not(target_os = "macos"))]\n'
edit(
    "src/linux/vision.rs",
    ("    collections::HashMap,\n", ""),
    ("static REQUEST_ID:", NOT_MAC + "static REQUEST_ID:"),
    (
        "fn portal_screenshot(interactive: bool) -> Result<image::DynamicImage> {\n",
        NOT_MAC
        + "fn portal_screenshot(interactive: bool) -> Result<image::DynamicImage> {\n"
        + "    use std::collections::HashMap;\n",
    ),
    ("fn grim() ->", NOT_MAC + "fn grim() ->"),
    (
        "pub fn capture(interactive: bool) -> Result<image::DynamicImage> {\n",
        NOT_MAC + "pub fn capture(interactive: bool) -> Result<image::DynamicImage> {\n",
    ),
    (
        "fn grab_screen() -> Result<image::RgbImage> {\n",
        """/// The main display. Interactive lets the user pick a window or an area.
#[cfg(target_os = "macos")]
pub fn capture(interactive: bool) -> Result<image::DynamicImage> {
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
""",
    ),
)
print("port applied")
