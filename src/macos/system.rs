//! macOS side of `system.rs`: Finder, Trash, login items and the clipboard.
use super::*;
use crate::engine::Result;
use std::process::{Command, Stdio};

fn agent_file(name: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(
        home.join("Library/LaunchAgents")
            .join(format!("io.github.noqter.{name}.plist")),
    )
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn agent(name: &str, command: &str) -> String {
    let (name, command) = (escape(name), escape(command));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>io.github.noqter.{name}</string>
  <key>ProgramArguments</key>
  <array><string>/bin/sh</string><string>-c</string><string>{command}</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#
    )
}

fn agent_command(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("<string>-c</string><string>")?;
    Some(unescape(rest.split_once("</string>")?.0))
}

/// Command started at login by a LaunchAgent, if any.
pub fn autostart(name: &str) -> Option<String> {
    agent_command(&std::fs::read_to_string(agent_file(name)?).ok()?)
}

pub fn set_autostart(name: &str, command: Option<&str>) -> Result<()> {
    let file = agent_file(name).ok_or("folder")?;
    match command {
        Some(cmd) => {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(err)?;
            }
            std::fs::write(&file, agent(name, cmd)).map_err(err)
        }
        None => match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(err(e)),
            _ => Ok(()),
        },
    }
}

/// NSFileManager needs no permission to control Finder and keeps "Put Back".
pub fn trash(path: &Path) -> Result<()> {
    use ::trash::{
        TrashContext,
        macos::{DeleteMethod, TrashContextExtMacos},
    };
    let mut context = TrashContext::default();
    context.set_delete_method(DeleteMethod::NsFileManager);
    context
        .delete(path)
        .map_err(|_| "Soubor se nepodařilo přesunout do koše.".into())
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
    let mut cmd = Command::new("/usr/bin/open");
    if select && p.exists() {
        cmd.arg("-R").arg(p);
    } else if select {
        cmd.arg(p.parent().ok_or("folder")?);
    } else {
        cmd.arg(p);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "folder")?;
    std::thread::spawn(move || child.wait());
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

/// Puts the files themselves on the clipboard, so Finder can paste them.
pub fn copy_files(_hwnd: isize, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() || paths.iter().any(|p| !p.is_absolute() || !p.is_file()) {
        return Err("missing".into());
    }
    arboard::Clipboard::new()
        .and_then(|mut c| c.set().file_list(paths))
        .map_err(|_| "clipboard".into())
}

/// macOS keeps no list of games.
pub fn known_games() -> Vec<String> {
    Vec::new()
}

#[test]
fn login_item_keeps_the_command() {
    let command = "'/Applications/QUANT.app/Contents/MacOS/QUANT' --a && echo <b>";
    let text = agent("QUANT", command);
    assert_eq!(agent_command(&text).as_deref(), Some(command));
}
