//! Installed macOS apps for the Uninstaller. They are moved to the Trash, so a
//! mistake can be undone.
use super::{App, Manager};
use quant::{
    engine::{self, Result, err},
    system,
};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

/// QUANT itself and the only system app that shows up in /Applications.
const HIDDEN: [&str; 2] = ["io.github.noqter.quant", "com.apple.Safari"];

fn info(app: &Path, key: &str) -> Option<String> {
    let out = engine::hidden(Command::new("/usr/bin/plutil"))
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// Apps in a folder and in its direct subfolders. Links are not followed.
fn find(dir: &Path, deeper: bool, found: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let path = e.path();
        if path.extension().is_some_and(|x| x == "app") {
            found.push(path);
        } else if deeper {
            find(&path, false, found);
        }
    }
}

fn size(app: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![app.to_owned()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                stack.push(e.path());
            } else {
                total += meta.blocks() * 512;
            }
        }
    }
    total
}

fn describe(path: &Path) -> Option<App> {
    let bundle = info(path, "CFBundleIdentifier")?;
    if HIDDEN.contains(&bundle.as_str()) {
        return None;
    }
    let name = path.file_stem()?.to_string_lossy().into_owned();
    Some(App {
        manager: Manager::Bundle,
        id: path.to_str()?.to_owned(),
        size: size(path),
        traces: BTreeSet::from([bundle, name.clone()]),
        name,
    })
}

pub fn scan() -> Vec<App> {
    let mut found = Vec::new();
    find(Path::new("/Applications"), true, &mut found);
    if let Some(home) = std::env::var_os("HOME") {
        find(&PathBuf::from(home).join("Applications"), true, &mut found);
    }
    let mut apps: Vec<App> = found.iter().filter_map(|p| describe(p)).collect();
    apps.sort_by_key(|a| std::cmp::Reverse(a.size));
    apps
}

/// Reads the output of `ps -axo comm=`, one executable path per line.
fn running(processes: &str, app: &str) -> bool {
    let inside = format!("{app}/");
    processes.lines().any(|l| l.trim().starts_with(&inside))
}

pub fn remove(app: &App) -> Result<()> {
    let path = Path::new(&app.id);
    let real = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if !real || path.extension().is_none_or(|x| x != "app") {
        return Err("The app was not found".into());
    }
    let out = engine::hidden(Command::new("/bin/ps"))
        .args(["-axo", "comm="])
        .output()
        .map_err(err)?;
    if running(&String::from_utf8_lossy(&out.stdout), &app.id) {
        return Err("running".into());
    }
    system::trash(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_apps_match_the_whole_bundle_name() {
        let ps = "/sbin/launchd\n/Applications/Foo Bar.app/Contents/MacOS/Foo\n";
        assert!(running(ps, "/Applications/Foo Bar.app"));
        assert!(!running(ps, "/Applications/Foo.app"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_bundles_in_subfolders() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("Tools/Foo.app");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::write(
     app.join("Contents/Info.plist"),
     "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>org.foo</string></dict></plist>",
        )
        .unwrap();
        std::os::unix::fs::symlink(&app, d.path().join("Link.app")).unwrap();
        let mut found = Vec::new();
        find(d.path(), true, &mut found);
        assert_eq!(found, [app]);
        let app = describe(&found[0]).unwrap();
        assert_eq!(app.name, "Foo");
        assert!(app.size > 0 && app.traces.contains("org.foo"));
    }
}
