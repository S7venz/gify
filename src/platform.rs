//! Small OS-specific helpers.

use std::{path::Path, process::Command};

use xcap::Monitor;

/// Make coordinates consistent with xcap (physical pixels) on Windows.
pub fn init_dpi_awareness() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Mouse position in the same space as xcap's monitor bounds.
fn cursor_position(_monitors: &[Monitor]) -> Option<(f64, f64)> {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
        let mut p = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut p) != 0 {
            return Some((p.x as f64, p.y as f64));
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        // Cocoa uses a bottom-left origin anchored on the primary screen.
        let p = objc2_app_kit::NSEvent::mouseLocation();
        let primary_h = _monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .and_then(|m| m.height().ok())? as f64;
        Some((p.x, primary_h - p.y))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

/// Index of the monitor under the mouse, falling back to the primary one.
pub fn monitor_under_cursor(monitors: &[Monitor]) -> usize {
    if let Some((cx, cy)) = cursor_position(monitors) {
        for (i, m) in monitors.iter().enumerate() {
            let (Ok(x), Ok(y), Ok(w), Ok(h)) = (m.x(), m.y(), m.width(), m.height()) else {
                continue;
            };
            let (x, y, w, h) = (x as f64, y as f64, w as f64, h as f64);
            if cx >= x && cx < x + w && cy >= y && cy < y + h {
                return i;
            }
        }
    }
    monitors
        .iter()
        .position(|m| m.is_primary().unwrap_or(false))
        .unwrap_or(0)
}

/// On macOS, lift a borderless window above the menu bar and the Dock so the
/// selection overlay truly covers the whole screen.
#[allow(unused_variables)]
pub fn raise_overlay(frame: &eframe::Frame) {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSView, NSWindowCollectionBehavior};
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let Ok(handle) = frame.window_handle() else { return };
        let RawWindowHandle::AppKit(h) = handle.as_raw() else { return };
        // SAFETY: the handle comes from a live winit window on the main thread.
        let view: &NSView = unsafe { h.ns_view.cast().as_ref() };
        if let Some(window) = view.window() {
            // NSScreenSaverWindowLevel
            window.setLevel(1000);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Stationary,
            );
        }
    }
}

/// Open a file or folder with the system's default handler.
pub fn open_path(path: &Path) {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    let _ = cmd.spawn();
}

/// Show a file selected in the system file manager.
pub fn reveal_path(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(dir) = path.parent() {
            open_path(dir);
        }
    }
}
