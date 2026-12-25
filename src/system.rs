use crate::engine::err;
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::engine::Result;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{Foundation::ERROR_SUCCESS, System::Registry::*};

    const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Command line stored under HKCU\...\Run, if any.
    pub fn autostart(name: &str) -> Option<String> {
        let (key, value) = (wide(RUN), wide(name));
        let mut buf = [0u16; 2048];
        let mut size = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS)
            .then(|| String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]))
    }

    pub fn set_autostart(name: &str, command: Option<&str>) -> Result<()> {
        let (key, value) = (wide(RUN), wide(name));
        let status = unsafe {
            match command {
                Some(cmd) => {
                    let data = wide(cmd);
                    RegSetKeyValueW(
                        HKEY_CURRENT_USER,
                        key.as_ptr(),
                        value.as_ptr(),
                        REG_SZ,
                        data.as_ptr().cast(),
                        (data.len() * 2) as u32,
                    )
                }
                None => match RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) {
                    2 => ERROR_SUCCESS,
                    s => s,
                },
            }
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(err(std::io::Error::from_raw_os_error(status as i32)))
        }
    }

    /// Ask the Windows shell for a recyclable operation on a dedicated STA thread.
    pub fn trash(path: &Path) -> Result<()> {
        use windows::{
            Win32::{System::Com::*, UI::Shell::*},
            core::PCWSTR,
        };
        let file = shell_path(path);
        std::thread::spawn(move || -> Result<()> {
            let full: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                    .ok()
                    .map_err(err)?;
                let result = (|| -> windows::core::Result<bool> {
                    let op: IFileOperation =
                        CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
                    op.SetOperationFlags(
                        FOFX_RECYCLEONDELETE
                            | FOFX_EARLYFAILURE
                            | FOFX_ADDUNDORECORD
                            | FOF_NOERRORUI
                            | FOF_SILENT
                            | FOF_NOCONFIRMATION
                            | FOF_WANTNUKEWARNING,
                    )?;
                    let item: IShellItem =
                        SHCreateItemFromParsingName(PCWSTR(full.as_ptr()), None)?;
                    op.DeleteItem(&item, None)?;
                    op.PerformOperations()?;
                    Ok(!op.GetAnyOperationsAborted()?.as_bool())
                })();
                CoUninitialize();
                if result.unwrap_or(false) && !file.exists() {
                    Ok(())
                } else {
                    Err("Soubor se nepodařilo přesunout do koše.".into())
                }
            }
        })
        .join()
        .map_err(|_| "Koš není k dispozici.")?
    }

    /// Windows Shell APIs do not accept mixed separators even when std::fs does.
    pub fn shell_path(p: &Path) -> PathBuf {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(
            &p.as_os_str()
                .encode_wide()
                .map(|c| if c == 47 { 92 } else { c })
                .collect::<Vec<_>>(),
        )
        .into()
    }

    pub fn explore(p: &Path, select: bool) -> Result<()> {
        use windows_sys::Win32::UI::{Shell::*, WindowsAndMessaging::SW_SHOWNORMAL};
        let p = shell_path(p);
        if !p.is_absolute() {
            return Err("folder".into());
        }
        if !select && !p.is_file() {
            std::fs::create_dir_all(&p).map_err(err)?;
        }
        let path: Vec<_> = p.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            if select && p.is_file() {
                let item = ILCreateFromPathW(path.as_ptr());
                if !item.is_null() {
                    let hr = SHOpenFolderAndSelectItems(item, 0, std::ptr::null(), 0);
                    ILFree(item);
                    if hr >= 0 {
                        return Ok(());
                    }
                }
            }
            if select {
                return explore(p.parent().ok_or("folder")?, false);
            }
            let status = ShellExecuteW(
                std::ptr::null_mut(),
                wide("open").as_ptr(),
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
            if status as isize > 32 {
                Ok(())
            } else {
                Err("folder".into())
            }
        }
    }
    pub fn move_without_overwrite(from: &Path, to: &Path) -> Result<()> {
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;
        let path = |p: &Path| {
            shell_path(p)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        if unsafe { MoveFileW(path(from).as_ptr(), path(to).as_ptr()) } == 0 {
            let error = std::io::Error::last_os_error();
            return Err(match error.kind() {
                std::io::ErrorKind::AlreadyExists => "exists".into(),
                _ => "renameFailed".into(),
            });
        }
        Ok(())
    }
    fn file_drop(paths: &[PathBuf]) -> Vec<u8> {
        let mut bytes = vec![0; 20]; // DROPFILES with fWide set, followed by a double-NUL path list
        bytes[0] = 20;
        bytes[16] = 1;
        for path in paths {
            let name = shell_path(path);
            bytes.extend(name.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
        }
        bytes.extend([0, 0]);
        bytes
    }
    /// CF_HDROP lets Explorer and file-aware chat clients paste the files directly.
    pub fn copy_files(hwnd: isize, paths: &[PathBuf]) -> Result<()> {
        use windows_sys::Win32::{
            Foundation::GlobalFree,
            System::{DataExchange::*, Memory::*},
        };
        if paths.is_empty() || paths.iter().any(|p| !p.is_absolute() || !p.is_file()) {
            return Err("missing".into());
        }
        let bytes = file_drop(paths);
        unsafe {
            let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if block.is_null() {
                return Err("clipboard".into());
            }
            let dst = GlobalLock(block);
            if dst.is_null() {
                GlobalFree(block);
                return Err("clipboard".into());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast(), bytes.len());
            GlobalUnlock(block);
            if OpenClipboard(hwnd as _) == 0 {
                GlobalFree(block);
                return Err("clipboard".into());
            }
            let ok = EmptyClipboard() != 0 && !SetClipboardData(15, block).is_null();
            CloseClipboard();
            if !ok {
                GlobalFree(block);
                return Err("clipboard".into());
            }
        }
        Ok(())
    }
    #[test]
    fn shell_clipboard_payload() {
        let bytes = file_drop(&["C:/A/č a.mp4".into(), "D:/b.png".into()]);
        let name: Vec<u16> = bytes[20..]
            .chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        assert_eq!(String::from_utf16(&name).unwrap(), "C:\\A\\č a.mp4\0D:\\b.png\0\0");
        assert_eq!((bytes[0], bytes[16]), (20, 1));
    }

    /// Executables the Windows Game Bar recognized as games, lowercase.
    pub fn known_games() -> Vec<String> {
        let mut games = Vec::new();
        let path = wide("System\\GameConfigStore\\Children");
        let value = wide("MatchedExeFullPath");
        unsafe {
            let mut key = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut key)
                != ERROR_SUCCESS
            {
                return games;
            }
            let mut name = [0u16; 256];
            for i in 0.. {
                let mut len = name.len() as u32;
                let status = RegEnumKeyExW(
                    key,
                    i,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if status != ERROR_SUCCESS {
                    break;
                }
                name[len as usize] = 0;
                let mut buf = [0u16; 1024];
                let mut size = (buf.len() * 2) as u32;
                if RegGetValueW(
                    key,
                    name.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut size,
                ) == ERROR_SUCCESS
                {
                    let s = String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]);
                    games.push(s.to_lowercase());
                }
            }
            RegCloseKey(key);
        }
        games
    }
}

#[cfg(target_os = "macos")]
#[path = "macos/system.rs"]
mod platform;

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;
    use crate::engine::Result;
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    use std::process::{Command, Stdio};

    /// Autostart entries on Linux live in `$XDG_CONFIG_HOME/autostart` as
    /// freedesktop `.desktop` files.
    fn autostart_file(name: &str) -> PathBuf {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from(".config"));
        config.join("autostart").join(format!("{name}.desktop"))
    }

    pub fn autostart(name: &str) -> Option<String> {
        let text = std::fs::read_to_string(autostart_file(name)).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .map(str::to_owned)
    }

    pub fn set_autostart(name: &str, command: Option<&str>) -> Result<()> {
        let file = autostart_file(name);
        match command {
            Some(cmd) => {
                if let Some(dir) = file.parent() {
                    std::fs::create_dir_all(dir).map_err(err)?;
                }
                let body = format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec={cmd}\nX-GNOME-Autostart-enabled=true\n"
                );
                std::fs::write(&file, body).map_err(err)
            }
            None => match std::fs::remove_file(&file) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(err(e)),
            },
        }
    }

    fn data_home() -> PathBuf {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from(".local/share"))
    }

    /// Move a file or folder to the freedesktop.org home trash. It records the
    /// original absolute path so file managers can restore it.
    pub fn trash(path: &Path) -> Result<()> {
        if !path.exists() {
            return Err("Soubor se nepodařilo přesunout do koše.".into());
        }
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().map_err(err)?.join(path)
        };
        let trash = data_home().join("Trash");
        let files = trash.join("files");
        let info = trash.join("info");
        std::fs::create_dir_all(&files).map_err(err)?;
        std::fs::create_dir_all(&info).map_err(err)?;
        let name = absolute
            .file_name()
            .ok_or("Soubor se nepodařilo přesunout do koše.")?
            .to_string_lossy()
            .into_owned();
        let mut dest_name = name.clone();
        let mut n = 1u32;
        while files.join(&dest_name).exists()
            || info.join(format!("{dest_name}.trashinfo")).exists()
        {
            dest_name = format!("{name}.{n}");
            n += 1;
            if n > 10_000 {
                return Err("Soubor se nepodařilo přesunout do koše.".into());
            }
        }
        const KEEP: &AsciiSet = &NON_ALPHANUMERIC
            .remove(b'-')
            .remove(b'.')
            .remove(b'_')
            .remove(b'~')
            .remove(b'/');
        let encoded: String = utf8_percent_encode(&absolute.to_string_lossy(), KEEP).to_string();
        let date = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
        let info_file = info.join(format!("{dest_name}.trashinfo"));
        let body = format!("[Trash Info]\nPath={encoded}\nDeletionDate={date}\n");
        std::fs::write(&info_file, body).map_err(err)?;
        let dest = files.join(&dest_name);
        if let Err(e) = std::fs::rename(&absolute, &dest) {
            // /tmp and $HOME are often on different filesystems (EXDEV).
            let moved = if e.raw_os_error() == Some(18) {
                copy_recursive(&absolute, &dest).and_then(|_| {
                    if absolute.is_dir() {
                        std::fs::remove_dir_all(&absolute)
                    } else {
                        std::fs::remove_file(&absolute)
                    }
                })
            } else {
                Err(e)
            };
            if let Err(e) = moved {
                let _ = std::fs::remove_file(&info_file);
                let _ = if dest.is_dir() {
                    std::fs::remove_dir_all(&dest)
                } else {
                    std::fs::remove_file(&dest)
                };
                return Err(err(e));
            }
        }
        Ok(())
    }

    fn copy_recursive(from: &Path, to: &Path) -> std::io::Result<()> {
        if from.is_dir() {
            std::fs::create_dir_all(to)?;
            for entry in std::fs::read_dir(from)? {
                let entry = entry?;
                copy_recursive(&entry.path(), &to.join(entry.file_name()))?;
            }
            Ok(())
        } else {
            std::fs::copy(from, to).map(|_| ())
        }
    }

    /// Unix paths use `/` directly; kept for parity with the Windows helper.
    pub fn shell_path(p: &Path) -> PathBuf {
        p.to_path_buf()
    }

    pub fn explore(p: &Path, select: bool) -> Result<()> {
        if !p.is_absolute() {
            return Err("folder".into());
        }
        if !select && !p.is_file() {
            std::fs::create_dir_all(p).map_err(err)?;
        }
        if select && p.is_file() {
            let file = p.to_owned();
            // The file manager may have to start first, so do not hold up the UI.
            std::thread::spawn(move || {
                if show_item(&file).is_err()
                    && let Some(dir) = file.parent()
                {
                    let _ = open_folder(dir);
                }
            });
            return Ok(());
        }
        open_folder(p)
    }

    /// Asks the desktop's file manager to open the folder with the file selected.
    fn show_item(p: &Path) -> Result<()> {
        let uri = url::Url::from_file_path(p).map_err(|()| "folder")?;
        zbus::blocking::Connection::session()
            .and_then(|bus| {
                bus.call_method(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    Some("org.freedesktop.FileManager1"),
                    "ShowItems",
                    &(vec![uri.as_str()], ""),
                )
            })
            .map_err(err)?;
        Ok(())
    }

    fn open_folder(p: &Path) -> Result<()> {
        Command::new("xdg-open")
            .arg(p)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "folder".to_string())?;
        Ok(())
    }

    pub fn move_without_overwrite(from: &Path, to: &Path) -> Result<()> {
        if to.exists() {
            return Err("exists".into());
        }
        std::fs::rename(from, to).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => "exists".into(),
            _ => "renameFailed".into(),
        })
    }

    /// Put `file://` URIs on the clipboard, one per line; file managers and chat
    /// apps accept them as pasted files.
    pub fn copy_files(_hwnd: isize, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() || paths.iter().any(|p| !p.is_absolute() || !p.is_file()) {
            return Err("missing".into());
        }
        let uris = paths
            .iter()
            .map(|p| url::Url::from_file_path(p).map(String::from))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| "clipboard".to_string())?;
        let mut clipboard = arboard::Clipboard::new().map_err(|_| "clipboard".to_string())?;
        clipboard
            .set_text(uris.join("\n"))
            .map_err(|_| "clipboard".to_string())
    }

    /// No registry of Game Bar games; launchers report their own foreground apps.
    pub fn known_games() -> Vec<String> {
        Vec::new()
    }
}

pub use platform::*;
