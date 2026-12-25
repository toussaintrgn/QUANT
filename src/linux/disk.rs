//! Disk map: scan folders, draw a zoomable treemap and inspect or trash files.
use super::{ACCENT, FIELD, LINE, MUTED, RED, TEXT, cache_dir, config_dir, tr};
use eframe::egui::{
    self, Align2, Button, Context, CursorIcon, FontId, Label, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, Ui, pos2, vec2,
};
use quant::{engine::err, system};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Instant,
};

pub fn human(n: u64) -> String {
    let mut x = n as f64;
    let mut u = 0;
    while x >= 1024. && u < 5 {
        x /= 1024.;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{x:.1} {}", ["B", "KB", "MB", "GB", "TB", "PB"][u])
    }
}

/// On macOS, sparse, compressed and cloud-only files take less space than their
/// length, and a file with several hard links is counted once.
fn file_size(meta: &fs::Metadata, linked: &mut HashSet<(u64, u64)>) -> u64 {
    if !cfg!(target_os = "macos") {
        return meta.len();
    }
    if meta.nlink() > 1 && !linked.insert((meta.dev(), meta.ino())) {
        return 0;
    }
    meta.len().min(meta.blocks().saturating_mul(512))
}

// Flat name storage and one child list per directory, not per file.
#[derive(Default)]
struct Entry {
    name_at: usize,
    parent: usize,
    group: usize,
    size: u64,
}
impl Entry {
    fn dir(&self) -> bool {
        self.group != 0
    }
}
#[derive(Default)]
struct Tree {
    root: PathBuf,
    nodes: Vec<Entry>,
    names: String,
    groups: Vec<Vec<usize>>,
    inaccessible: usize,
    links: usize,
    examples: Vec<PathBuf>,
    largest: Vec<usize>,
    removed: usize,
}
impl Tree {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            nodes: vec![Entry {
                group: 1,
                ..Default::default()
            }],
            groups: vec![vec![], vec![]],
            ..Default::default()
        }
    }
    fn add(&mut self, parent: usize, name: &str, dir: bool, size: u64) -> usize {
        let id = self.nodes.len();
        let group = if dir {
            self.groups.push(vec![]);
            self.groups.len() - 1
        } else {
            0
        };
        self.nodes.push(Entry {
            name_at: self.names.len(),
            parent,
            group,
            size,
        });
        self.names.push_str(name);
        self.groups[self.nodes[parent].group].push(id);
        id
    }
    fn name(&self, id: usize) -> &str {
        &self.names[self.nodes[id].name_at
            ..self
                .nodes
                .get(id + 1)
                .map_or(self.names.len(), |e| e.name_at)]
    }
    fn children(&self, id: usize) -> &[usize] {
        &self.groups[self.nodes[id].group]
    }
    fn path(&self, mut id: usize) -> PathBuf {
        let mut parts = Vec::new();
        while id != 0 {
            parts.push(self.name(id));
            id = self.nodes[id].parent;
        }
        let mut path = self.root.clone();
        for p in parts.into_iter().rev() {
            path.push(p);
        }
        path
    }
    fn denied(&mut self, path: &Path) {
        self.inaccessible += 1;
        if self.examples.len() < 50 {
            self.examples.push(path.to_owned());
        }
    }
    fn prune(&mut self, id: usize) {
        let size = self.nodes[id].size;
        let mut parent = self.nodes[id].parent;
        self.groups[self.nodes[parent].group].retain(|i| *i != id);
        loop {
            self.nodes[parent].size = self.nodes[parent].size.saturating_sub(size);
            if parent == 0 {
                break;
            }
            parent = self.nodes[parent].parent;
        }
        let mut stack = vec![id];
        while let Some(i) = stack.pop() {
            self.removed += 1;
            stack.extend_from_slice(self.children(i));
            self.nodes[i].size = 0;
        }
        self.largest.retain(|i| self.nodes[*i].size != 0);
    }
    fn scan_with_status(
        root: PathBuf,
        stop: &AtomicBool,
        progress: &AtomicUsize,
        status: &Mutex<Progress>,
    ) -> Result<Self, String> {
        let meta = fs::symlink_metadata(&root).map_err(err)?;
        if !root.is_dir() || meta.file_type().is_symlink() {
            return Err("root".into());
        }
        let disk = meta.dev();
        let mut linked = HashSet::new();
        let mut tree = Self::new(root);
        let mut stack = vec![0];
        let mut bytes = 0u64;
        while let Some(parent) = stack.pop() {
            if stop.load(SeqCst) {
                return Err("cancel".into());
            }
            let path = tree.path(parent);
            let entries = match fs::read_dir(&path) {
                Ok(v) => v,
                Err(_) if parent == 0 => return Err("access".into()),
                Err(_) => {
                    tree.denied(&path);
                    continue;
                }
            };
            for item in entries {
                if stop.load(SeqCst) {
                    return Err("cancel".into());
                }
                let Ok(e) = item else {
                    tree.denied(&path);
                    continue;
                };
                // On macOS these hold other disks and a second view of the same files.
                if cfg!(target_os = "macos")
                    && (path == Path::new("/") || path == Path::new("/System"))
                    && e.file_name() == "Volumes"
                {
                    tree.links += 1;
                    continue;
                }
                let Ok(ft) = e.file_type() else {
                    tree.denied(&e.path());
                    continue;
                };
                // Never follow symbolic links (mounts, loops, links to other disks).
                if ft.is_symlink() {
                    tree.links += 1;
                    continue;
                }
                let Ok(meta) = e.metadata() else {
                    tree.denied(&e.path());
                    continue;
                };
                // Simulator runtimes and other images are mounted inside system folders.
                if cfg!(target_os = "macos") && meta.is_dir() && meta.dev() != disk {
                    tree.links += 1;
                    continue;
                }
                let Ok(name) = e.file_name().into_string() else {
                    tree.denied(&e.path());
                    continue;
                };
                let size = if meta.is_file() {
                    file_size(&meta, &mut linked)
                } else {
                    0
                };
                let id = tree.add(parent, &name, meta.is_dir(), size);
                if meta.is_dir() {
                    stack.push(id);
                }
                bytes = bytes.saturating_add(tree.nodes[id].size);
                if id % 512 == 0 {
                    *status.lock().unwrap() = Progress {
                        bytes,
                        path: path.clone(),
                        skipped: tree.inaccessible + tree.links,
                        sorting: false,
                    };
                    progress.store(id, SeqCst);
                }
            }
        }
        progress.store(tree.nodes.len() - 1, SeqCst);
        *status.lock().unwrap() = Progress {
            bytes,
            path: tree.root.clone(),
            skipped: tree.inaccessible + tree.links,
            sorting: true,
        };
        tree.finish(stop)?;
        Ok(tree)
    }
    fn finish(&mut self, stop: &AtomicBool) -> Result<(), String> {
        let nodes = &mut self.nodes;
        let mut top = BinaryHeap::new();
        for i in (0..nodes.len()).rev() {
            if stop.load(SeqCst) {
                return Err("cancel".into());
            }
            if nodes[i].dir() {
                self.groups[nodes[i].group].sort_unstable_by_key(|&j| Reverse(nodes[j].size));
            } else if top.len() < 500
                || top
                    .peek()
                    .is_some_and(|&Reverse((size, _))| size < nodes[i].size)
            {
                top.push(Reverse((nodes[i].size, i)));
                if top.len() > 500 {
                    top.pop();
                }
            }
            if i != 0 {
                let parent = nodes[i].parent;
                nodes[parent].size = nodes[parent].size.saturating_add(nodes[i].size);
            }
        }
        self.largest = top
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse((_, id))| id)
            .collect();
        Ok(())
    }
    #[cfg(test)]
    fn scan(root: PathBuf, stop: &AtomicBool, progress: &AtomicUsize) -> Result<Self, String> {
        Self::scan_with_status(root, stop, progress, &Mutex::default())
    }
}
#[derive(Default)]
struct Progress {
    bytes: u64,
    path: PathBuf,
    skipped: usize,
    sorting: bool,
}
struct Scan {
    since: Instant,
    status: Arc<Mutex<Progress>>,
    stop: Arc<AtomicBool>,
    count: Arc<AtomicUsize>,
    rx: std::sync::mpsc::Receiver<Result<Tree, String>>,
}
impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst)
    }
}

fn tiles(
    ids: &[usize],
    sums: &[f64],
    rect: egui::Rect,
    visible: egui::Rect,
    draw: &mut impl FnMut(usize, egui::Rect),
) {
    if ids.is_empty() || !rect.intersects(visible) || rect.width() < 1. || rect.height() < 1. {
        return;
    }
    if ids.len() == 1 {
        draw(ids[0], rect);
        return;
    }
    let total = sums[ids.len()] - sums[0];
    if total <= 0. {
        return;
    }
    let cut = sums
        .partition_point(|s| *s - sums[0] < total * 0.5)
        .clamp(1, ids.len() - 1);
    let mut a = rect;
    let mut b = rect;
    let axis = usize::from(rect.height() > rect.width());
    let pos = rect.min[axis] + rect.size()[axis] * ((sums[cut] - sums[0]) / total) as f32;
    a.max[axis] = pos;
    b.min[axis] = pos;
    tiles(&ids[..cut], &sums[..=cut], a, visible, draw);
    tiles(&ids[cut..], &sums[cut..], b, visible, draw);
}
const COLORS: [[u8; 3]; 10] = [
    [29, 112, 89],
    [41, 85, 138],
    [108, 76, 151],
    [155, 83, 56],
    [37, 108, 132],
    [145, 63, 100],
    [74, 94, 153],
    [92, 110, 57],
    [74, 67, 119],
    [35, 103, 114],
];

fn elide(text: &str, size: f32, width: f32) -> String {
    let max_chars = ((width / (size * 0.58)).floor() as usize).max(1);
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else if max_chars <= 1 {
        "…".into()
    } else {
        let mut s: String = text.chars().take(max_chars - 1).collect();
        s.push('…');
        s
    }
}

#[derive(Default)]
struct Map {
    zoom: f32,
    offset: egui::Vec2,
    ids: Vec<usize>,
    sums: Vec<f64>,
    sub: HashMap<usize, Vec<f64>>,
}
impl Map {
    fn load(&mut self, tree: &Tree, id: usize) {
        self.sub.clear();
        self.zoom = 1.;
        self.offset = egui::Vec2::ZERO;
        self.ids.clear();
        self.sums.clear();
        self.sums.push(0.);
        let mut sum = 0.;
        for &i in tree.children(id) {
            let n = tree.nodes[i].size;
            if n == 0 {
                continue;
            }
            self.ids.push(i);
            sum += n as f64;
            self.sums.push(sum);
        }
    }
    fn scale(&mut self, factor: f32, at: egui::Vec2) {
        let zoom = (self.zoom * factor).clamp(1., 128.);
        self.offset = at - (at - self.offset) * zoom / self.zoom;
        self.zoom = zoom;
    }
    /// Returns (node, secondary click) when the user picked a tile.
    fn show(&mut self, ui: &mut Ui, tree: &Tree, here: usize, en: bool) -> Option<(usize, bool)> {
        let w = ui.available_width();
        let size = vec2(w, (ui.available_height() - 64.).max(150.));
        let (r, res) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let pointer = res.hover_pos();
        if let Some(at) = pointer {
            let delta = ui.input_mut(|i| std::mem::take(&mut i.smooth_scroll_delta.y));
            if delta != 0. {
                self.scale((delta * 0.005).exp(), at - r.center());
            }
        }
        if res.dragged() {
            self.offset += res.drag_delta();
        }
        let edge = size * (self.zoom - 1.) * 0.5;
        self.offset = self.offset.clamp(-edge, edge);
        let visible = r.intersect(ui.clip_rect());
        let canvas = egui::Rect::from_center_size(r.center() + self.offset, size * self.zoom);
        let p = ui.painter_at(r);
        p.rect_filled(r, 6, FIELD);
        let mut hover = None;
        let mut pending = Vec::new();
        tiles(&self.ids, &self.sums, canvas, visible, &mut |i, r| {
            pending.push((i, r, 0usize))
        });
        while let Some((id, tile, depth)) = pending.pop() {
            let node = &tree.nodes[id];
            if node.size == 0 {
                continue;
            }
            let hit = pointer.is_some_and(|point| tile.contains(point));
            if hit {
                hover = Some(id);
            }
            let [a, b, c] =
                COLORS[(id.wrapping_mul(7) + tree.name(id).len() + depth * 3) % COLORS.len()];
            let base = egui::Color32::from_rgb(a, b, c);
            let bg = if hit {
                base.lerp_to_gamma(TEXT, 0.12)
            } else {
                base
            };
            let block = tile.shrink(if tile.width().min(tile.height()) < 6. {
                0.15
            } else {
                1.
            });
            if !block.is_positive() {
                continue;
            }
            p.rect_filled(block, 4, bg);
            if hit {
                p.rect_stroke(block, 4, Stroke::new(1.3_f32, ACCENT), StrokeKind::Inside);
            }
            let children = tree.children(id);
            let area = block.intersect(visible);
            let split =
                block.width() > 88. && block.height() > 61. && !children.is_empty() && depth < 32;
            if split {
                let header = if block.width() > 148. { 24. } else { 19. };
                let inside = block.shrink(2.).with_min_y(block.top() + header);
                let wide = block.width() > 158.;
                let title = elide(
                    tree.name(id),
                    if wide { 13. } else { 11.5 },
                    block.width() - if wide { 86. } else { 10. },
                );
                p.with_clip_rect(block).text(
                    block.left_center() + vec2(5., (header - block.height()) * 0.5),
                    Align2::LEFT_CENTER,
                    title,
                    FontId::proportional(if wide { 13. } else { 11.5 }),
                    TEXT,
                );
                if wide {
                    p.text(
                        block.right_top() + vec2(-6., header / 2.),
                        Align2::RIGHT_CENTER,
                        human(node.size),
                        FontId::proportional(11.5),
                        TEXT,
                    );
                }
                let sums = self.sub.entry(id).or_insert_with(|| {
                    let mut v = Vec::with_capacity(children.len() + 1);
                    v.push(0.);
                    let mut sum = 0.;
                    for &j in children {
                        sum += tree.nodes[j].size as f64;
                        v.push(sum);
                    }
                    v
                });
                tiles(children, sums, inside, visible, &mut |child, r| {
                    pending.push((child, r, depth + 1))
                });
            } else if area.width() > 32. && area.height() > 17. {
                let tall = area.height() >= 42. && area.width() >= 66.;
                let size = if area.width() > 140. && area.height() > 75. {
                    16.
                } else {
                    12.
                };
                let title = elide(tree.name(id), size, area.width() - 8.);
                p.with_clip_rect(block).text(
                    area.center() - vec2(0., if tall { 8. } else { 0. }),
                    Align2::CENTER_CENTER,
                    title,
                    FontId::proportional(size),
                    TEXT,
                );
                if tall {
                    p.text(
                        area.center() + vec2(0., 10.),
                        Align2::CENTER_CENTER,
                        human(node.size),
                        FontId::proportional(12.),
                        TEXT,
                    );
                }
            }
        }
        if self.ids.is_empty() {
            p.text(
                r.center(),
                Align2::CENTER_CENTER,
                tr(en, "Žádná data. Zkus seznam.", "No data. Try List."),
                FontId::proportional(13.),
                MUTED,
            );
        }
        let mut picked = None;
        if let Some(i) = hover {
            let n = &tree.nodes[i];
            if res.clicked() || res.secondary_clicked() {
                picked = Some((i, res.secondary_clicked()));
            } else if !res.dragged() {
                res.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "{}\n{}  ·  {:.2} %",
                        tree.path(i).display(),
                        human(n.size),
                        n.size as f64 * 100. / tree.nodes[here].size.max(1) as f64
                    ));
            }
        }
        if picked.is_none() {
            let row = ui.allocate_space(vec2(w, 28.)).1;
            let z =
                |x: f32, len: f32| egui::Rect::from_min_size(row.min + vec2(x, 0.), vec2(len, 28.));
            if ui.put(z(0., 31.), Button::new("−")).clicked() {
                self.scale(0.625, egui::Vec2::ZERO)
            }
            if ui
                .put(
                    z(36., 72.),
                    Button::new(format!("{:.0}%", self.zoom * 100.)),
                )
                .clicked()
            {
                self.zoom = 1.;
                self.offset = egui::Vec2::ZERO;
            }
            if ui.put(z(113., 31.), Button::new("+")).clicked() {
                self.scale(1.6, egui::Vec2::ZERO)
            }
            ui.painter().text(
                row.right_center(),
                Align2::RIGHT_CENTER,
                human(tree.nodes[here].size),
                FontId::proportional(14.),
                ACCENT,
            );
        }
        picked
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_ns: i64,
}
fn path_is_direct(path: &Path) -> bool {
    path.ancestors()
        .all(|a| fs::symlink_metadata(a).is_ok_and(|m| !m.file_type().is_symlink()))
}
fn stamp_of(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path).ok()?;
    if !m.is_file() && !m.is_dir() {
        return None;
    }
    if m.file_type().is_symlink() {
        return None;
    }
    Some(FileStamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        mtime: m.mtime(),
        mtime_ns: m.mtime_nsec(),
    })
}
fn recycle_stamp(path: &Path) -> Option<FileStamp> {
    if !path.is_absolute() || path.parent().is_none() || !path_is_direct(path) {
        return None;
    }
    let lower = path.to_path_buf();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home.starts_with(&lower) {
            return None;
        }
    }
    if config_dir().starts_with(&lower)
        || cache_dir().starts_with(&lower)
        || std::env::current_exe().ok().is_some_and(|exe| {
            exe.starts_with(&lower) || lower.starts_with(exe.parent().unwrap_or(Path::new("/")))
        })
    {
        return None;
    }
    for system_dir in [
        "/usr", "/etc", "/var", "/boot", "/bin", "/sbin", "/lib", "/lib64", "/opt", "/proc",
        "/sys", "/dev", "/run", "/snap", "/System", "/Library", "/private", "/cores",
    ] {
        if lower.starts_with(system_dir) {
            return None;
        }
    }
    stamp_of(path)
}

struct ScanLoc {
    path: PathBuf,
    detail: String,
    usage: Option<(u64, u64)>,
}
fn usage(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut v: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut v) } != 0 {
        return None;
    }
    let total = (v.f_blocks as u128) * (v.f_frsize as u128);
    let free = (v.f_bfree as u128) * (v.f_frsize as u128);
    if total == 0 || total > u64::MAX as u128 {
        return None;
    }
    Some((total.saturating_sub(free) as u64, total as u64))
}
fn unescape_mount(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\134", "\\")
}
fn scan_locations(en: bool) -> Vec<ScanLoc> {
    let mut out = Vec::new();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    out.push(ScanLoc {
        detail: tr(en, "Domovská složka", "Home folder").into(),
        usage: usage(&home),
        path: home,
    });
    let mut seen = vec![PathBuf::from("/")];
    if let Some(u) = usage(Path::new("/")) {
        out.push(ScanLoc {
            detail: tr(en, "Systémový disk", "System disk").into(),
            usage: Some(u),
            path: PathBuf::from("/"),
        });
    }
    if cfg!(target_os = "macos") {
        // The system disk is only a symbolic link here.
        for e in fs::read_dir("/Volumes").into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.push(ScanLoc {
                    detail: tr(en, "Připojený disk", "Connected disk").into(),
                    usage: usage(&e.path()),
                    path: e.path(),
                });
            }
        }
    }
    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let mut parts = line.split_whitespace();
            let Some(dev) = parts.next() else { continue };
            let Some(mp) = parts.next() else { continue };
            let Some(fs_type) = parts.next() else {
                continue;
            };
            let real = matches!(
                fs_type,
                "ext2"
                    | "ext3"
                    | "ext4"
                    | "btrfs"
                    | "xfs"
                    | "vfat"
                    | "exfat"
                    | "ntfs"
                    | "ntfs3"
                    | "f2fs"
                    | "fuseblk"
                    | "zfs"
            );
            if !real {
                continue;
            }
            let path = PathBuf::from(unescape_mount(mp));
            if seen.contains(&path) || out.iter().any(|l| l.path == path) {
                continue;
            }
            seen.push(path.clone());
            let detail = format!("{} · {}", unescape_mount(dev), path.display());
            out.push(ScanLoc {
                detail,
                usage: usage(&path),
                path,
            });
        }
    }
    out
}

fn list_line(ui: &mut Ui, name: &str, size: &str) -> bool {
    let (r, res) = ui.allocate_exact_size(vec2(ui.available_width(), 31.), Sense::click());
    if res.hovered() {
        ui.painter().rect_filled(r, 6, FIELD);
    }
    ui.painter().text(
        r.left_center() + vec2(6., 0.),
        Align2::LEFT_CENTER,
        elide(name, 13., r.width() - 100.),
        FontId::proportional(13.),
        TEXT,
    );
    ui.painter().text(
        r.right_center() - vec2(6., 0.),
        Align2::RIGHT_CENTER,
        size,
        FontId::proportional(12.),
        MUTED,
    );
    res.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

#[derive(Default)]
pub struct Panel {
    tab: usize,
    tree: Option<Tree>,
    map: Map,
    scan: Option<Scan>,
    scan_error: Option<&'static str>,
    here: usize,
    selected: Option<usize>,
    recycle: Option<(usize, FileStamp)>,
    recycling: Option<(usize, std::sync::mpsc::Receiver<bool>)>,
    query: String,
    big: bool,
    notice: String,
    choose: bool,
}
impl Panel {
    pub fn recycling(&self) -> bool {
        self.recycling.is_some()
    }
    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }
    pub fn poll(&mut self, en: bool) {
        if let Some((id, rx)) = &self.recycling {
            match rx.try_recv() {
                Ok(true) => {
                    if let Some(tree) = &mut self.tree {
                        tree.prune(*id);
                    }
                    self.enter(self.here);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                _ => {
                    self.notice = tr(
                        en,
                        "Přesun se nezdařil. Obnov mapu.",
                        "Could not move to trash. Refresh the map.",
                    )
                    .into()
                }
            }
            self.recycling = None;
        }
        let Some(scan) = &self.scan else { return };
        match scan.rx.try_recv() {
            Ok(Ok(tree)) => {
                self.map.load(&tree, 0);
                self.tree = Some(tree);
                self.here = 0;
                self.selected = None;
                self.scan_error = None;
                self.choose = false;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            _ => {
                self.scan_error = Some(tr(
                    en,
                    "Složka není přístupná.",
                    "Cannot access this folder.",
                ))
            }
        }
        self.scan = None;
    }
    fn reset(&mut self) {
        self.selected = None;
        self.recycle = None;
        self.query.clear();
        self.notice.clear();
        self.choose = false;
        self.big = false;
    }
    fn enter(&mut self, id: usize) {
        self.selected = None;
        self.recycle = None;
        self.recycling = None;
        self.notice.clear();
        self.here = id;
        if let Some(t) = &self.tree {
            self.map.load(t, id)
        }
    }
    fn start(&mut self, root: PathBuf, ctx: &Context) {
        self.reset();
        self.tree = None;
        self.scan_error = None;
        self.map = Map::default();
        self.here = 0;
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(Mutex::new(Progress {
            path: root.clone(),
            ..Default::default()
        }));
        self.scan = Some(Scan {
            since: Instant::now(),
            status: status.clone(),
            count: count.clone(),
            stop: stop.clone(),
            rx,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Tree::scan_with_status(root, &stop, &count, &status));
            ctx.request_repaint();
        });
    }
    fn choose_root(&mut self, ui: &mut Ui, en: bool) {
        let t = |a: &'static str, b: &'static str| tr(en, a, b);
        if self.tree.is_some() && ui.button(t("Zpět na mapu", "Return to scan")).clicked() {
            self.choose = false;
            return;
        }
        if ui.button(t("Vybrat složku", "Choose folder")).clicked()
            && let Some(root) = rfd::FileDialog::new().pick_folder()
        {
            self.start(root, ui.ctx());
            return;
        }
        ui.add_space(4.);
        let locations = scan_locations(en);
        let width = ui.available_width();
        ScrollArea::vertical()
            .id_salt("disk-roots")
            .max_height((ui.available_height() - if self.tree.is_some() { 70. } else { 30. }).max(80.))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, loc) in locations.iter().enumerate() {
                    let (r, res) = ui.allocate_exact_size(vec2(width, 60.), Sense::click());
                    let p = ui.painter();
                    p.rect_filled(r, 8, if res.hovered() { LINE } else { FIELD });
                    let title = if i == 0 {
                        format!("~ · {}", loc.path.display())
                    } else {
                        loc.path.display().to_string()
                    };
                    p.text(
                        r.min + vec2(10., 7.),
                        Align2::LEFT_TOP,
                        title,
                        FontId::proportional(14.),
                        TEXT,
                    );
                    if let Some((used, total)) = loc.usage {
                        p.text(
                            r.right_top() + vec2(-10., 7.),
                            Align2::RIGHT_TOP,
                            format!("{} / {}", human(used), human(total)),
                            FontId::proportional(13.),
                            MUTED,
                        );
                        let track = egui::Rect::from_min_size(
                            r.left_bottom() + vec2(10., -13.),
                            vec2(r.width() - 20., 6.),
                        );
                        p.rect_filled(track, 3, LINE);
                        p.rect_filled(
                            track.with_max_x(
                                track.left() + track.width() * used as f32 / total as f32,
                            ),
                            3,
                            ACCENT,
                        );
                    }
                    if !loc.detail.is_empty() {
                        p.text(
                            r.min + vec2(10., 26.),
                            Align2::LEFT_TOP,
                            elide(&loc.detail, 11., r.width() - 180.),
                            FontId::proportional(11.),
                            MUTED,
                        );
                    }
                    if res.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        self.start(loc.path.clone(), ui.ctx());
                        return;
                    }
                }
            });
        ui.label(
            RichText::new(t(
                "Vyber disk nebo složku. Skenování soubory nemění.",
                "Pick a drive or folder. Scanning does not change files.",
            ))
            .size(12.)
            .color(MUTED),
        );
        if self.tree.is_some()
            && ui
                .button(t("Zahodit sken z paměti", "Discard scan from memory"))
                .clicked()
        {
            self.reset();
            self.tree = None;
            self.map = Map::default();
            self.here = 0;
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, en: bool) {
        let t = |a: &'static str, b: &'static str| tr(en, a, b);
        if self.recycling() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(t("Přesouvám do koše…", "Moving to trash…"));
            });
            return;
        }
        if let Some(error) = self.scan_error.take() {
            self.notice = error.into();
        }
        if let Some(scan) = &self.scan {
            let info = scan.status.lock().unwrap();
            let elapsed = scan.since.elapsed().as_secs();
            let count = scan.count.load(SeqCst);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.strong(if info.sorting {
                    t("Sestavuji mapu", "Building map")
                } else {
                    t("Procházím disk", "Scanning disk")
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("{}:{:02}", elapsed / 60, elapsed % 60));
                });
            });
            ui.add_space(4.);
            egui::Frame::new()
                .fill(FIELD)
                .corner_radius(9)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.small(t("Položky", "Entries"));
                            ui.label(RichText::new(count.to_string()).size(19.).strong());
                        });
                        ui.add_space(20.);
                        ui.vertical(|ui| {
                            ui.small(t("Velikost", "Size"));
                            ui.label(
                                RichText::new(human(info.bytes))
                                    .size(19.)
                                    .color(ACCENT)
                                    .strong(),
                            );
                        });
                    });
                    ui.separator();
                    ui.add(
                        Label::new(
                            RichText::new(info.path.to_string_lossy())
                                .size(12.)
                                .color(MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(info.path.to_string_lossy());
                    ui.small(format!(
                        "{} {}   ·   {} {}",
                        count / elapsed.max(1) as usize,
                        t("položek/s", "entries/s"),
                        info.skipped,
                        t("přeskočeno", "skipped")
                    ));
                });
            drop(info);
            ui.add_space(4.);
            if ui.button(t("Zastavit", "Cancel")).clicked() {
                self.scan = None;
                return;
            }
            ui.label(
                RichText::new(t(
                    "Klidně přepni nástroj. Ke skenu se vrátíš z přehledu nástrojů.",
                    "You can switch tools. Return to this scan from Tools.",
                ))
                .size(12.)
                .color(MUTED),
            );
            return;
        }
        ui.horizontal(|ui| {
            let before = self.tab;
            ui.selectable_value(&mut self.tab, 0, t("Mapa", "Map"));
            ui.selectable_value(&mut self.tab, 1, t("Seznam", "List"));
            if before != self.tab {
                self.reset();
            }
        });
        ui.add_space(4.);
        if !self.notice.is_empty() {
            ui.colored_label(RED, &self.notice);
        }
        if self.choose || self.tree.is_none() {
            self.choose_root(ui, en);
            return;
        }
        if self.selected.is_some() {
            self.details(ui, en);
            return;
        }
        let Some(tree) = &self.tree else { return };
        let path = tree.path(self.here);
        // Header with root label and refresh button.
        let (hdr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.), Sense::hover());
        let refresh = egui::Rect::from_min_size(hdr.max - vec2(76., 30.), vec2(76., 30.));
        let back = egui::Rect::from_min_size(hdr.min, vec2(36., 30.));
        if ui.put(back, Button::new("↑")).clicked() {
            if self.here == 0 {
                self.choose = true;
            } else {
                let parent = self.tree.as_ref().unwrap().nodes[self.here].parent;
                self.enter(parent);
            }
            return;
        }
        if ui
            .put(refresh, Button::new(t("Obnovit", "Refresh")))
            .clicked()
        {
            let root = self.tree.as_ref().unwrap().root.clone();
            self.start(root, ui.ctx());
            return;
        }
        let tree = self.tree.as_ref().unwrap();
        let label = if self.here == 0 {
            path.to_string_lossy().into_owned()
        } else {
            tree.name(self.here).to_owned()
        };
        let g = elide(&label, 13., hdr.width() - 130.);
        ui.painter()
            .with_clip_rect(egui::Rect::from_min_max(
                pos2(hdr.left() + 42., hdr.top()),
                pos2(refresh.left() - 4., hdr.bottom()),
            ))
            .text(
                hdr.left_center() + vec2(42., 0.),
                Align2::LEFT_CENTER,
                g,
                FontId::proportional(13.),
                TEXT,
            );
        if self.tab == 0 {
            if let Some((id, secondary)) = self.map.show(ui, tree, self.here, en) {
                if tree.nodes[id].dir() && !secondary {
                    self.enter(id);
                } else {
                    self.selected = Some(id);
                }
                return;
            }
            ui.label(
                RichText::new(t(
                    "Kliknutím otevři složku. Pravé tlačítko otevře detail a koš. Kolečkem přibliž, tažením posuň.",
                    "Click to open a folder. Right-click for details and trash. Scroll to zoom, drag to pan.",
                ))
                .size(12.)
                .color(MUTED),
            );
        } else {
            ui.checkbox(
                &mut self.big,
                t(
                    "Největší soubory v celém skenu",
                    "Largest files in the scan",
                ),
            );
            ui.add(
                TextEdit::singleline(&mut self.query).margin(eframe::egui::Margin::symmetric(9, 7))
                    .hint_text(t("Hledat…", "Search…"))
                    .desired_width(f32::INFINITY),
            );
            let q = self.query.to_lowercase();
            let ids: Vec<usize> = if self.big {
                tree.largest.clone()
            } else {
                tree.children(self.here).to_vec()
            };
            let ids: Vec<usize> = ids
                .into_iter()
                .filter(|&i| q.is_empty() || tree.name(i).to_lowercase().contains(&q))
                .collect();
            let mut picked = None;
            ScrollArea::vertical()
                .id_salt(("disk-list", self.here, self.big))
                .auto_shrink([false, false])
                .show_rows(ui, 31., ids.len(), |ui, range| {
                    for &i in &ids[range] {
                        let n = &tree.nodes[i];
                        let label = if n.dir() {
                            format!("{}  /", tree.name(i))
                        } else {
                            tree.name(i).to_owned()
                        };
                        if list_line(ui, &label, &human(n.size)) {
                            picked = Some(i);
                        }
                    }
                });
            if let Some(i) = picked {
                self.selected = Some(i);
                return;
            }
            if ids.is_empty() {
                ui.label(t("Žádné položky", "No entries"));
            }
        }
        let tree = self.tree.as_ref().unwrap();
        ui.label(
            RichText::new(format!(
                "{} · {} {}",
                t("Logická velikost", "Logical size"),
                tree.nodes.len() - 1 - tree.removed,
                t("položek", "entries")
            ))
            .color(MUTED)
            .size(12.),
        );
        if tree.inaccessible + tree.links > 0 {
            ui.collapsing(
                format!(
                    "{} {} · {} {}",
                    tree.inaccessible,
                    t("nepřístupných", "unreadable"),
                    tree.links,
                    t("odkazů", "links")
                ),
                |ui| {
                    ui.label(t(
                        "Odkazy a připojené svazky se nesledují. Prvních 50 nedostupných cest:",
                        "Links and mounts are skipped. First 50 unreadable paths:",
                    ));
                    for path in &tree.examples {
                        ui.add(Label::new(path.to_string_lossy()).wrap());
                    }
                },
            );
        }
    }

    fn details(&mut self, ui: &mut Ui, en: bool) {
        let t = |a: &'static str, b: &'static str| tr(en, a, b);
        let id = self.selected.unwrap();
        let Some(tree) = &self.tree else { return };
        let n = &tree.nodes[id];
        let path = tree.path(id);
        let size = human(n.size);
        let is_dir = n.dir();
        let parent = n.parent;
        if ui.horizontal(|ui| ui
            .add(Button::new(t("← Zpět", "← Back")).min_size(vec2(ui.available_width(), 30.)))).inner
            .clicked()
        {
            self.selected = None;
            self.recycle = None;
            return;
        }
        ui.add(
            Label::new(RichText::new(path.to_string_lossy()).strong())
                .wrap()
                .selectable(true),
        );
        ui.label(format!("{} · {size}", t("Velikost", "Size")));
        if let Some((selected, stamp)) = self.recycle.clone().filter(|(i, _)| *i == id) {
            ui.colored_label(
                RED,
                if is_dir {
                    t(
                        "Přesunout celou složku včetně obsahu do koše?",
                        "Move the entire folder and its contents to the trash?",
                    )
                } else {
                    t("Přesunout soubor do koše?", "Move this file to the trash?")
                },
            );
            ui.horizontal(|ui| {
                if ui.button(t("Zrušit", "Cancel")).clicked() {
                    self.recycle = None;
                }
                if ui.button(t("Do koše", "Move to trash")).clicked() {
                    self.recycle = None;
                    let (tx, rx) = std::sync::mpsc::channel();
                    self.recycling = Some((selected, rx));
                    let ctx = ui.ctx().clone();
                    let path = path.clone();
                    std::thread::spawn(move || {
                        let ok = stamp_of(&path) == Some(stamp) && system::trash(&path).is_ok();
                        let _ = tx.send(ok);
                        ctx.request_repaint();
                    });
                }
            });
            return;
        }
        if id != 0 && ui.button(t("Přesunout do koše", "Move to trash")).clicked() {
            if let Some(stamp) = recycle_stamp(&path) {
                self.recycle = Some((id, stamp));
                self.notice.clear();
            } else {
                self.notice = t(
                    "Chráněná nebo nedostupná cesta.",
                    "Protected or unavailable path.",
                )
                .into();
            }
            return;
        }
        if is_dir
            && ui
                .button(t("Prozkoumat složku", "Explore folder"))
                .clicked()
        {
            self.enter(id);
            return;
        }
        ui.horizontal(|ui| {
            if ui.button(t("Ukázat ve složce", "Show in folder")).clicked()
                && system::explore(&path, true).is_err()
            {
                self.notice = t("Cesta není dostupná.", "Path unavailable.").into();
            }
            if ui.button(t("Kopírovat cestu", "Copy path")).clicked() {
                ui.ctx().copy_text(path.to_string_lossy().into_owned());
            }
        });
        if !is_dir
            && ui
                .button(t("Zobrazit nadřazenou složku", "View parent folder"))
                .clicked()
        {
            self.enter(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_sizes_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("test");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("example"), [8u8; 500]).unwrap();
        fs::write(tmp.path().join("tiny"), [1u8; 200]).unwrap();
        let scan = |cancel| {
            Tree::scan(
                tmp.path().into(),
                &AtomicBool::new(cancel),
                &AtomicUsize::new(0),
            )
        };
        assert!(scan(true).is_err());
        let tree = scan(false).unwrap();
        assert_eq!(tree.nodes[0].size, 700);
        assert_eq!(tree.path(tree.largest[0]), folder.join("example"));
        assert_eq!(tree.path(tree.children(0)[0]), folder);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sizes_match_the_space_used() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("one"), [1u8; 300]).unwrap();
        fs::hard_link(tmp.path().join("one"), tmp.path().join("two")).unwrap();
        fs::File::create(tmp.path().join("sparse"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let tree = Tree::scan(
            tmp.path().into(),
            &AtomicBool::new(false),
            &AtomicUsize::new(0),
        )
        .unwrap();
        assert!((300..1 << 20).contains(&tree.nodes[0].size));
    }

    /// QUANT_SCAN=/some/folder prints the total, to compare it with du.
    #[test]
    #[ignore]
    fn print_folder_size() {
        let root = std::env::var_os("QUANT_SCAN").unwrap();
        let tree = Tree::scan(root.into(), &AtomicBool::new(false), &AtomicUsize::new(0)).unwrap();
        println!("scan bytes: {}", tree.nodes[0].size);
    }

    #[test]
    fn symlinks_are_skipped() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("real"), [1u8; 100]).unwrap();
        symlink(tmp.path(), tmp.path().join("loop")).unwrap();
        let tree = Tree::scan(
            tmp.path().into(),
            &AtomicBool::new(false),
            &AtomicUsize::new(0),
        )
        .unwrap();
        assert_eq!(tree.nodes[0].size, 100);
        assert_eq!(tree.links, 1);
    }

    #[test]
    fn layout_ratios() {
        let r = egui::Rect::from_min_size(pos2(0., 0.), vec2(600., 400.));
        let mut sizes = [0.; 3];
        tiles(&[0, 1, 2], &[0., 3., 5., 6.], r, r, &mut |i, t| {
            sizes[i] = t.area()
        });
        for (size, expected) in sizes.into_iter().zip([120000., 80000., 40000.]) {
            assert!((size - expected).abs() < 0.05, "area {size} vs {expected}");
        }
    }

    #[test]
    fn prune_updates_sizes_and_recycle_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("folder");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a"), [1u8; 60]).unwrap();
        let mut tree = Tree::scan(
            tmp.path().into(),
            &AtomicBool::new(false),
            &AtomicUsize::new(0),
        )
        .unwrap();
        let folder_id = tree.children(0)[0];
        tree.prune(folder_id);
        assert_eq!(tree.nodes[0].size, 0);
        let file = tmp.path().join("folder").join("a");
        // Temporary folders on macOS are inside the protected /private.
        let allowed = !cfg!(target_os = "macos");
        assert_eq!(recycle_stamp(&dir).is_some(), allowed);
        assert_eq!(recycle_stamp(&file).is_some(), allowed);
        assert!(recycle_stamp(Path::new("/Library")).is_none());
        assert!(recycle_stamp(Path::new("/")).is_none());
        assert!(recycle_stamp(Path::new("/usr/bin/env")).is_none());
    }
}
