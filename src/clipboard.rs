//! Put the finished GIF on the clipboard *as a file*, the same way a file
//! manager does when you press copy. Chat apps (Discord, Slack, Teams...) then
//! upload the original animated file on paste, instead of a flattened bitmap.

use std::path::Path;

#[cfg(target_os = "windows")]
pub fn copy_file(path: &Path) -> Result<(), String> {
    use clipboard_win::{Clipboard, options::DoClear, raw};

    let path = path.to_string_lossy().to_string();
    let _clip = Clipboard::new_attempts(20).map_err(|e| e.to_string())?;
    raw::set_file_list_with(&[path], DoClear).map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
pub fn copy_file(path: &Path) -> Result<(), String> {
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSString, NSURL};

    let path = path.to_string_lossy();
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path));
    let item: objc2::rc::Retained<ProtocolObject<dyn NSPasteboardWriting>> =
        ProtocolObject::from_retained(url);
    let items = NSArray::from_retained_slice(&[item]);
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    if pasteboard.writeObjects(&items) {
        Ok(())
    } else {
        Err("NSPasteboard a refusé le fichier".into())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn copy_file(path: &Path) -> Result<(), String> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    // X11 and Wayland clipboards are owned by a live process, so hand the data
    // to the standard helpers which keep serving it after gify exits.
    let uri = format!("file://{}\r\n", path.to_string_lossy());
    let candidates: &[(&str, &[&str])] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-copy", &["--type", "text/uri-list"]), ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"])]
    } else {
        &[("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]), ("wl-copy", &["--type", "text/uri-list"])]
    };
    for (bin, args) in candidates {
        let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(uri.as_bytes());
        }
        return Ok(());
    }
    Err("Installez wl-clipboard ou xclip pour la copie automatique".into())
}
