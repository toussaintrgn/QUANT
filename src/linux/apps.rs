//! Uninstaller for desktop apps from pacman, apt, dnf/zypper and Flatpak.
//! Packages are removed by their own manager after an administrator prompt.
use super::{ACCENT, MUTED, RED, TEXT, size_label, tr};
use eframe::egui::{Button, RichText, ScrollArea, TextEdit, Ui};
use quant::{
    engine::{self, Result, err},
    system,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

#[path = "../macos/bundles.rs"]
mod bundles;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Manager {
    /// A macOS app, its id is the path.
    Bundle,
    Pacman,
    Apt,
    Rpm,
    Flatpak {
        user: bool,
    },
}
#[derive(Clone, Debug, PartialEq)]
struct App {
    manager: Manager,
    /// Package or Flatpak id.
    id: String,
    name: String,
    size: u64,
    /// Names its data folders may have.
    traces: BTreeSet<String>,
}

fn has(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}
fn output(name: &str, args: &[&str], more: &[String]) -> Result<String> {
    let out = engine::hidden(Command::new(name))
        .env("LC_ALL", "C.UTF-8")
        .args(args)
        .args(more)
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("{name}: {e}"))?;
    // Package queries exit with an error when just one file has no owner.
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

struct Entry {
    path: String,
    name: String,
    traces: BTreeSet<String>,
}
const LAUNCHERS: &[&str] = &[
    "env",
    "sh",
    "bash",
    "python",
    "python3",
    "java",
    "flatpak",
    "electron",
    "wine",
    "steam",
    "gtk-launch",
    "pkexec",
    "node",
    "perl",
];
fn entry(path: &Path, text: &str) -> Option<Entry> {
    let mut values = HashMap::new();
    let main = text
        .lines()
        .skip_while(|l| l.trim() != "[Desktop Entry]")
        .skip(1);
    for line in main.take_while(|l| !l.starts_with('[')) {
        if let Some((k, v)) = line.split_once('=') {
            values.entry(k.trim()).or_insert(v.trim());
        }
    }
    let on = |k: &str| values.get(k).is_some_and(|v| *v == "true");
    if on("NoDisplay") || on("Hidden") || *values.get("Type")? != "Application" {
        return None;
    }
    let mut traces = BTreeSet::new();
    let command = values
        .get("Exec")
        .and_then(|e| e.split_whitespace().next())
        .and_then(|c| Path::new(c.trim_matches('"')).file_name())
        .map(|c| c.to_string_lossy().into_owned());
    traces.extend(command.filter(|c| !LAUNCHERS.contains(&c.as_str())));
    traces.extend(values.get("StartupWMClass").map(|s| s.to_string()));
    traces.extend(path.file_stem().map(|s| s.to_string_lossy().into_owned()));
    Some(Entry {
        path: path.to_string_lossy().into_owned(),
        name: values.get("Name")?.to_string(),
        traces,
    })
}
fn entries() -> Vec<Entry> {
    std::fs::read_dir("/usr/share/applications")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "desktop"))
        .filter_map(|e| entry(&e.path(), &std::fs::read_to_string(e.path()).ok()?))
        .collect()
}

/// `/file is owned by package version`
fn pacman_owners(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let (file, rest) = l.split_once(" is owned by ")?;
            Some((file.to_owned(), rest.split_whitespace().next()?.to_owned()))
        })
        .collect()
}
/// `package:amd64, other: /file`
fn dpkg_owners(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|l| !l.starts_with("diversion "))
        .filter_map(|l| {
            let (packages, file) = l.split_once(": /")?;
            let first = packages.split(", ").next()?;
            Some((format!("/{file}"), first.to_owned()))
        })
        .collect()
}
fn bytes(text: &str) -> u64 {
    let mut parts = text.split_whitespace();
    let n: f64 = parts
        .next()
        .and_then(|s| s.replace(',', ".").parse().ok())
        .unwrap_or(0.);
    let unit = match parts.next().unwrap_or("B").chars().next() {
        Some('k' | 'K') => 1024.,
        Some('M') => 1048576.,
        Some('G') => 1073741824.,
        _ => 1.,
    };
    (n * unit) as u64
}
fn pacman_sizes(text: &str) -> HashMap<String, u64> {
    let mut name = String::new();
    let mut map = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(" : ") {
            match k.trim() {
                "Name" => name = v.trim().to_owned(),
                "Installed Size" => {
                    map.insert(name.clone(), bytes(v));
                }
                _ => {}
            }
        }
    }
    map
}

fn scan() -> Result<Vec<App>> {
    if cfg!(target_os = "macos") {
        return Ok(bundles::scan());
    }
    let entries = entries();
    let files: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    let (manager, owners) = if files.is_empty() {
        (Manager::Rpm, HashMap::new())
    } else if has("pacman") {
        (
            Manager::Pacman,
            pacman_owners(&output("pacman", &["-Qo"], &files)?),
        )
    } else if has("dpkg-query") {
        (
            Manager::Apt,
            dpkg_owners(&output("dpkg-query", &["-S"], &files)?),
        )
    } else if has("rpm") {
        let mut owners = HashMap::new();
        for f in &files {
            let one = output(
                "rpm",
                &["-qf", "--qf", "%{NAME}\\n"],
                std::slice::from_ref(f),
            )?;
            if let Some(p) = one.lines().next().filter(|p| !p.contains(' ')) {
                owners.insert(f.clone(), p.to_owned());
            }
        }
        (Manager::Rpm, owners)
    } else {
        (Manager::Rpm, HashMap::new())
    };
    let mut apps = BTreeMap::<String, App>::new();
    for e in entries {
        let Some(id) = owners.get(&e.path) else {
            continue;
        };
        let app = apps.entry(id.clone()).or_insert_with(|| App {
            manager,
            id: id.clone(),
            name: e.name.clone(),
            size: 0,
            traces: BTreeSet::from([id.split(':').next().unwrap().to_owned()]),
        });
        app.traces.extend(e.traces);
    }
    let ids: Vec<String> = apps.keys().cloned().collect();
    if !ids.is_empty() {
        let sizes: HashMap<String, u64> = match manager {
            Manager::Pacman => pacman_sizes(&output("pacman", &["-Qi"], &ids)?),
            Manager::Apt => output(
                "dpkg-query",
                &["-W", "-f", "${binary:Package}\\t${Installed-Size}\\n"],
                &ids,
            )?
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(n, kb)| (n.to_owned(), kb.parse::<u64>().unwrap_or(0) * 1024))
            .collect(),
            _ => output("rpm", &["-q", "--qf", "%{NAME}\\t%{SIZE}\\n"], &ids)?
                .lines()
                .filter_map(|l| l.split_once('\t'))
                .map(|(n, b)| (n.to_owned(), b.parse().unwrap_or(0)))
                .collect(),
        };
        for app in apps.values_mut() {
            app.size = sizes.get(&app.id).copied().unwrap_or(0);
        }
    }
    let mut list: Vec<App> = apps.into_values().collect();
    if has("flatpak") {
        let text = output(
            "flatpak",
            &[
                "list",
                "--app",
                "--columns=application,name,size,installation",
            ],
            &[],
        )?;
        list.extend(text.lines().filter_map(flatpak));
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.size));
    Ok(list)
}
fn flatpak(line: &str) -> Option<App> {
    let mut p = line.split('\t');
    let id = p.next()?.trim().to_owned();
    let name = p.next()?.trim().to_owned();
    if !id.contains('.') {
        return None;
    }
    // Flatpak separates the number and unit with a no-break space.
    let size = bytes(&p.next()?.replace('\u{a0}', " "));
    Some(App {
        manager: Manager::Flatpak {
            user: p.next()?.trim() == "user",
        },
        traces: BTreeSet::from([id.clone()]),
        id,
        name,
        size,
    })
}

/// Everything the package manager would take along, for the confirmation.
fn preview(app: &App) -> Result<Vec<String>> {
    let list: Vec<String> = match app.manager {
        Manager::Pacman => output(
            "pacman",
            &["-Rs", "--print", "--print-format", "%n", "--"],
            std::slice::from_ref(&app.id),
        )?
        .lines()
        .map(str::to_owned)
        .collect(),
        Manager::Apt => output(
            "apt-get",
            &["-s", "remove", "--"],
            std::slice::from_ref(&app.id),
        )?
        .lines()
        .filter_map(|l| {
            l.strip_prefix("Remv ")?
                .split(' ')
                .next()
                .map(str::to_owned)
        })
        .collect(),
        Manager::Rpm => output(
            "rpm",
            &["-q", "--qf", "%{NAME}\\n", "--whatrequires"],
            std::slice::from_ref(&app.id),
        )?
        .lines()
        .filter(|l| !l.contains(' '))
        .map(str::to_owned)
        .chain([app.id.clone()])
        .collect(),
        Manager::Bundle | Manager::Flatpak { .. } => vec![app.id.clone()],
    };
    if list.is_empty() {
        return Err("needed".into());
    }
    Ok(list)
}
fn removal(app: &App) -> Vec<&str> {
    let id = app.id.as_str();
    match app.manager {
        Manager::Bundle => unreachable!("apps go to the Trash"),
        Manager::Pacman => vec!["pkexec", "pacman", "-Rs", "--noconfirm", "--", id],
        Manager::Apt => vec!["pkexec", "apt-get", "remove", "-y", "--", id],
        Manager::Rpm if has("zypper") => {
            vec!["pkexec", "zypper", "--non-interactive", "remove", "--", id]
        }
        Manager::Rpm => vec!["pkexec", "dnf", "remove", "-y", "--", id],
        Manager::Flatpak { user } => vec![
            "flatpak",
            "uninstall",
            "-y",
            if user { "--user" } else { "--system" },
            id,
        ],
    }
}
fn remove(app: &App) -> Result<()> {
    if app.manager == Manager::Bundle {
        return bundles::remove(app);
    }
    let args = removal(app);
    let out = engine::hidden(Command::new(args[0]))
        .args(&args[1..])
        .output()
        .map_err(err)?;
    if out.status.success() {
        return Ok(());
    }
    // pkexec: 126 is a dismissed prompt, 127 a failed authorization.
    if args[0] == "pkexec" && matches!(out.status.code(), Some(126 | 127)) {
        return Err("denied".into());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let last = text.lines().rev().find(|l| !l.trim().is_empty());
    Err(last.unwrap_or("uninstall").to_owned())
}

/// Shared folders that must never be offered, whatever an app is called.
const SHARED: &[&str] = &[
    "applications",
    "autostart",
    "fonts",
    "icons",
    "themes",
    "mime",
    "systemd",
    "dconf",
    "trash",
    "flatpak",
    "pulse",
    "gtk-3.0",
    "gtk-4.0",
    "menus",
    "keyrings",
    "quant",
    "containers",
];
fn leftovers(app: &App, home: &Path) -> Vec<PathBuf> {
    let traces: BTreeSet<String> = app.traces.iter().map(|t| t.to_lowercase()).collect();
    let mut found = Vec::new();
    for base in [
        ".config",
        ".cache",
        ".local/share",
        ".local/state",
        ".var/app",
        "Library/Application Support",
        "Library/Caches",
        "Library/Logs",
        "Library/HTTPStorages",
        "Library/WebKit",
    ] {
        for e in std::fs::read_dir(home.join(base))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name().to_string_lossy().to_lowercase();
            // A symlink may lead anywhere, so only real folders are offered.
            if e.file_type().is_ok_and(|t| t.is_dir())
                && name.len() > 2
                && !SHARED.contains(&name.as_str())
                && traces.contains(&name)
            {
                found.push(e.path());
            }
        }
    }
    found.sort();
    found
}

enum Event {
    List(Result<Vec<App>>),
    Preview(App, Result<Vec<String>>),
    Removed(App, Result<()>),
}
#[derive(Default)]
pub struct Panel {
    rx: Option<mpsc::Receiver<Event>>,
    apps: Option<Vec<App>>,
    search: String,
    confirm: Option<(App, Vec<String>)>,
    left: Vec<(PathBuf, bool)>,
    message: Option<(bool, String)>,
}
impl Panel {
    pub fn active(&self) -> bool {
        self.rx.is_some()
    }
    fn work(&mut self, ui: &Ui, f: impl FnOnce() -> Event + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ui.ctx().clone();
        thread::spawn(move || {
            let _ = tx.send(f());
            ctx.request_repaint();
        });
    }
    fn poll(&mut self, ui: &Ui, en: bool) {
        let Some(event) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        self.rx = None;
        let explain = |e: String| match e.as_str() {
            "needed" => tr(
                en,
                "Aplikaci potřebuje jiný balíček, proto ji nelze odebrat.",
                "Another package needs this app, so it cannot be removed.",
            )
            .to_owned(),
            "running" => tr(
                en,
                "Aplikace běží. Nejdřív ji ukonči.",
                "The app is running. Quit it first.",
            )
            .into(),
            "denied" => tr(
                en,
                "Odinstalace nebyla povolena.",
                "Uninstall was not approved.",
            )
            .into(),
            _ => e,
        };
        match event {
            Event::List(Ok(list)) => self.apps = Some(list),
            Event::List(Err(e)) => {
                self.apps = Some(Vec::new());
                self.message = Some((false, e));
            }
            Event::Preview(app, Ok(list)) => self.confirm = Some((app, list)),
            Event::Preview(_, Err(e)) | Event::Removed(_, Err(e)) => {
                self.message = Some((false, explain(e)))
            }
            Event::Removed(app, Ok(())) => {
                self.message = Some((
                    true,
                    format!("{} {}", app.name, tr(en, "odebráno", "removed")),
                ));
                let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
                self.left = leftovers(&app, &home)
                    .into_iter()
                    .map(|p| (p, false))
                    .collect();
                self.work(ui, || Event::List(scan()));
            }
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool) {
        let t = |cs: &'static str, eng: &'static str| tr(en, cs, eng);
        self.poll(ui, en);
        if self.apps.is_none() && self.rx.is_none() && !cfg!(test) {
            self.work(ui, || Event::List(scan()));
        }
        if let Some((good, text)) = &self.message {
            ui.colored_label(if *good { ACCENT } else { RED }, text);
        }
        if let Some((app, list)) = self.confirm.clone() {
            ui.label(
                RichText::new(format!("{} {}?", t("Odinstalovat", "Uninstall"), app.name)).strong(),
            );
            ui.label(format!(
                "{} ({}):",
                t("Odebere se", "This removes"),
                list.len()
            ));
            ScrollArea::vertical().max_height(180.).show(ui, |ui| {
                ui.colored_label(MUTED, list.join(", "));
            });
            ui.horizontal(|ui| {
                if ui.button(t("Odinstalovat", "Uninstall")).clicked() {
                    self.confirm = None;
                    self.message = None;
                    self.work(ui, move || {
                        let result = remove(&app);
                        Event::Removed(app, result)
                    });
                }
                if ui.button(t("Zrušit", "Cancel")).clicked() {
                    self.confirm = None;
                }
            });
            return;
        }
        if !self.left.is_empty() {
            ui.label(RichText::new(t("Zbylá data aplikace", "Leftover app data")).strong());
            for (path, on) in &mut self.left {
                ui.checkbox(on, path.to_string_lossy());
            }
            ui.horizontal(|ui| {
                let chosen = self.left.iter().any(|l| l.1);
                if ui
                    .add_enabled(chosen, Button::new(t("Přesunout do koše", "Move to trash")))
                    .clicked()
                {
                    let mut failed = None;
                    self.left.retain(|(p, on)| {
                        *on && system::trash(p).map_err(|e| failed = Some(e)).is_err() || !*on
                    });
                    self.message = failed.map(|e| (false, e));
                }
                if ui.button(t("Ponechat", "Keep")).clicked() {
                    self.left.clear();
                }
            });
            ui.separator();
        }
        let busy = self.rx.is_some();
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.search)
                    .margin(eframe::egui::Margin::symmetric(9, 7))
                    .desired_width(240.)
                    .hint_text(t("Hledat aplikaci", "Find an app")),
            );
            if ui
                .add_enabled(!busy, Button::new(t("Obnovit", "Refresh")))
                .clicked()
            {
                self.apps = None;
                self.message = None;
            }
            if busy {
                ui.spinner();
            }
        });
        let query = self.search.to_lowercase();
        let mut chosen = None;
        ScrollArea::vertical().id_salt("apps").show(ui, |ui| {
            for app in self.apps.iter().flatten() {
                if !app.name.to_lowercase().contains(&query) && !app.id.contains(&query) {
                    continue;
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!busy, Button::new(t("Odebrat", "Remove")))
                        .clicked()
                    {
                        chosen = Some(app.clone());
                    }
                    ui.label(RichText::new(&app.name).color(TEXT));
                    ui.colored_label(MUTED, size_label(app.size));
                    ui.colored_label(MUTED, &app.id);
                });
            }
        });
        if let Some(app) = chosen {
            self.message = None;
            self.work(ui, move || {
                let list = preview(&app);
                Event::Preview(app, list)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_queries() {
        let o = pacman_owners("/usr/share/applications/a b.desktop is owned by app 1.2-1\nerror\n");
        assert_eq!(o["/usr/share/applications/a b.desktop"], "app");
        let o = dpkg_owners("gimp:amd64, x: /usr/share/applications/gimp.desktop\n");
        assert_eq!(o["/usr/share/applications/gimp.desktop"], "gimp:amd64");
        let s = pacman_sizes("Name            : app\nInstalled Size  : 1.50 MiB\n");
        assert_eq!(s["app"], 1572864);
        let f = flatpak("org.app.One\tOne\t2.0\u{a0}GB\tuser").unwrap();
        assert_eq!(
            (f.size, f.manager),
            (2 << 30, Manager::Flatpak { user: true })
        );
        assert_eq!(removal(&f)[3], "--user");
    }

    #[test]
    fn desktop_entries() {
        let text = "[Desktop Entry]\nType=Application\nName=Foo\nExec=/usr/bin/foo-bin %U\n[Desktop Action x]\nName=Other\n";
        let e = entry(Path::new("/x/org.foo.desktop"), text).unwrap();
        assert_eq!(e.name, "Foo");
        assert!(e.traces.contains("foo-bin") && e.traces.contains("org.foo"));
        assert!(entry(Path::new("/x"), &text.replace("Name=Foo", "NoDisplay=true")).is_none());
        let sh = text.replace("/usr/bin/foo-bin", "sh");
        assert!(!entry(Path::new("/x"), &sh).unwrap().traces.contains("sh"));
    }

    #[test]
    fn leftovers_skip_shared_and_linked_folders() {
        let d = tempfile::tempdir().unwrap();
        for p in [
            ".config/Foo",
            ".config/other",
            ".cache/foo",
            ".local/share/icons",
        ] {
            std::fs::create_dir_all(d.path().join(p)).unwrap();
        }
        std::os::unix::fs::symlink("/usr", d.path().join(".config/bar")).unwrap();
        let app = App {
            manager: Manager::Apt,
            id: "foo".into(),
            name: "Foo".into(),
            size: 0,
            traces: ["foo", "icons", "bar"].map(str::to_owned).into(),
        };
        let found = leftovers(&app, d.path());
        assert_eq!(
            found,
            [d.path().join(".cache/foo"), d.path().join(".config/Foo")]
        );
    }

    #[test]
    #[ignore = "Reads the package database of this computer"]
    fn scans_installed_apps() {
        let apps = scan().unwrap();
        assert!(!apps.is_empty() && apps.iter().any(|a| a.size > 0));
        println!("{} apps, largest {:?}", apps.len(), apps[0]);
        println!("{:?}", preview(&apps[0]));
    }
}
