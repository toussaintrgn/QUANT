"""Entry point: importing port.py applies the main port, the rest follows here."""
from port import edit

edit(
    "src/linux_app.rs",
    ("const NOT_ON_MACOS: [&str; 16]", "const NOT_ON_MACOS: [&str; 15]"),
    ('"wifimic", "wificam", "touchpad", "second", "speaker",\n];', '"wifimic", "touchpad", "second", "speaker",\n];'),
)

edit(
    "src/linux/disk.rs",
    (
        '        "/sys", "/dev", "/run", "/snap",\n',
        '        "/sys", "/dev", "/run", "/snap", "/System", "/Library", "/private", "/cores",\n',
    ),
    (
        "                let Ok(ft) = e.file_type() else {\n",
        """                // On macOS these hold other disks and a second view of the same files.
                if cfg!(target_os = "macos")
                    && (path == Path::new("/") || path == Path::new("/System"))
                    && e.file_name() == "Volumes"
                {
                    tree.links += 1;
                    continue;
                }
                let Ok(ft) = e.file_type() else {
""",
    ),
    (
        '    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {\n',
        """    if cfg!(target_os = "macos") {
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
""",
    ),
    (
        "        assert!(recycle_stamp(&dir).is_some());\n        assert!(recycle_stamp(&file).is_some());\n",
        """        // Temporary folders on macOS are inside the protected /private.
        let allowed = !cfg!(target_os = "macos");
        assert_eq!(recycle_stamp(&dir).is_some(), allowed);
        assert_eq!(recycle_stamp(&file).is_some(), allowed);
        assert!(recycle_stamp(Path::new("/Library")).is_none());
""",
    ),
)
print("extra edits applied")
