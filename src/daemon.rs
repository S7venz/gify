//! Background process: tray icon, global hotkey, and the launcher of the
//! capture and settings windows (each runs in its own short-lived process so
//! the daemon itself stays tiny and never draws anything).

use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    str::FromStr,
    time::{Duration, Instant, SystemTime},
};

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder},
};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu},
};

use crate::{
    clipboard,
    config::Config,
    icon_art::{IconStyle, render_icon},
    platform,
    settings::pretty_hotkey,
};

/// Local port used to keep a single instance and to forward commands to it.
const IPC_PORT: u16 = 47291;

enum UserEvent {
    Hotkey(u32),
    Tray(TrayIconEvent),
    Menu(MenuEvent),
    Command(String),
}

fn ipc_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], IPC_PORT))
}

/// Forward a command to an already running daemon. Returns false if none runs.
pub fn send_to_running(cmd: &str) -> bool {
    match TcpStream::connect_timeout(&ipc_addr(), Duration::from_millis(300)) {
        Ok(mut s) => s.write_all(format!("{cmd}\n").as_bytes()).is_ok(),
        Err(_) => false,
    }
}

struct Items {
    capture: MenuItem,
    repeat: MenuItem,
    recent: Submenu,
    recent_items: Vec<(MenuItem, PathBuf)>,
    folder: MenuId,
    settings: MenuId,
    quit: MenuId,
}

struct Daemon {
    config: Config,
    config_stamp: Option<SystemTime>,
    hotkeys: GlobalHotKeyManager,
    hotkey: Option<HotKey>,
    hotkey_repeat: Option<HotKey>,
    tray: Option<TrayIcon>,
    items: Option<Items>,
    capture: Option<Child>,
    settings: Option<Child>,
}

fn config_stamp() -> Option<SystemTime> {
    std::fs::metadata(Config::path()).and_then(|m| m.modified()).ok()
}

fn spawn_self(args: &[&str], piped: bool) -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.args(args);
    if piped {
        cmd.stdin(Stdio::piped());
    }
    cmd.spawn().ok()
}

fn alive(child: &mut Option<Child>) -> bool {
    match child {
        Some(c) => match c.try_wait() {
            Ok(None) => true,
            _ => {
                *child = None;
                false
            }
        },
        None => false,
    }
}

impl Daemon {
    /// Start a capture, or stop the one in progress. `repeat` records the
    /// previous region again.
    fn toggle_capture(&mut self, repeat: bool) {
        if alive(&mut self.capture) {
            if let Some(stdin) = self.capture.as_mut().and_then(|c| c.stdin.as_mut()) {
                let _ = stdin.write_all(b"stop\n");
                let _ = stdin.flush();
            }
        } else if repeat {
            self.capture = spawn_self(&["capture", "--last"], true);
        } else {
            self.capture = spawn_self(&["capture"], true);
        }
    }

    fn open_settings(&mut self) {
        if !alive(&mut self.settings) {
            self.settings = spawn_self(&["settings"], false);
        }
    }

    /// The five most recent captures, newest first.
    fn refresh_recent(&mut self) {
        let Some(items) = &mut self.items else { return };
        for (item, _) in items.recent_items.drain(..) {
            let _ = items.recent.remove(&item);
        }
        while items.recent.remove_at(0).is_some() {}
        let files = recent_files(&self.config.save_dir, 5);
        if files.is_empty() {
            let none = MenuItem::new("Aucune capture", false, None);
            let _ = items.recent.append(&none);
            return;
        }
        for path in files {
            let item = MenuItem::new(recent_label(&path), true, None);
            let _ = items.recent.append(&item);
            items.recent_items.push((item, path));
        }
    }

    fn open_folder(&self) {
        let _ = std::fs::create_dir_all(&self.config.save_dir);
        platform::open_path(&self.config.save_dir);
    }

    fn apply_hotkey(&mut self) {
        for old in [self.hotkey.take(), self.hotkey_repeat.take()].into_iter().flatten() {
            let _ = self.hotkeys.unregister(old);
        }
        let label = pretty_hotkey(&self.config.hotkey);
        match HotKey::from_str(&self.config.hotkey) {
            Ok(hk) if self.hotkeys.register(hk).is_ok() => {
                self.hotkey = Some(hk);
                self.set_labels(&format!("Nouvelle capture   {label}"), &format!("gify — {label}"));
            }
            _ => {
                self.set_labels("Nouvelle capture", "gify — raccourci indisponible");
            }
        }
        let repeat_label = match HotKey::from_str(&self.config.hotkey_repeat) {
            Ok(hk) if !self.config.hotkey_repeat.is_empty() && self.hotkeys.register(hk).is_ok() => {
                self.hotkey_repeat = Some(hk);
                format!("Refaire la dernière zone   {}", pretty_hotkey(&self.config.hotkey_repeat))
            }
            _ => "Refaire la dernière zone".to_string(),
        };
        if let Some(items) = &self.items {
            items.repeat.set_text(repeat_label);
        }
    }

    fn set_labels(&self, item: &str, tooltip: &str) {
        if let Some(items) = &self.items {
            items.capture.set_text(item);
        }
        if let Some(tray) = &self.tray {
            let _ = tray.set_tooltip(Some(tooltip));
        }
    }

    fn apply_autostart(&self) {
        let Ok(exe) = std::env::current_exe() else { return };
        let exe = exe.to_string_lossy().to_string();
        let Ok(auto) = auto_launch::AutoLaunchBuilder::new()
            .set_app_name("gify")
            .set_app_path(&exe)
            .set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent)
            .build()
        else {
            return;
        };
        let enabled = auto.is_enabled().unwrap_or(false);
        if self.config.launch_at_login && !enabled {
            let _ = auto.enable();
        } else if !self.config.launch_at_login && enabled {
            let _ = auto.disable();
        }
    }

    fn reload_if_changed(&mut self) {
        let stamp = config_stamp();
        if stamp == self.config_stamp {
            return;
        }
        self.config_stamp = stamp;
        let new = Config::load();
        let hotkey_changed = new.hotkey != self.config.hotkey || new.hotkey_repeat != self.config.hotkey_repeat;
        let folder_changed = new.save_dir != self.config.save_dir;
        let autostart_changed = new.launch_at_login != self.config.launch_at_login;
        self.config = new;
        if hotkey_changed {
            self.apply_hotkey();
        }
        if autostart_changed {
            self.apply_autostart();
        }
        if folder_changed {
            self.refresh_recent();
        }
    }

    fn build_tray(&mut self) {
        let capture = MenuItem::new("Nouvelle capture", true, None);
        let repeat = MenuItem::new("Refaire la dernière zone", true, None);
        let recent = Submenu::new("Récentes", true);
        let folder = MenuItem::new("Ouvrir le dossier", true, None);
        let settings = MenuItem::new("Réglages…", true, None);
        let quit = MenuItem::new("Quitter gify", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &capture,
            &repeat,
            &PredefinedMenuItem::separator(),
            &recent,
            &folder,
            &PredefinedMenuItem::separator(),
            &settings,
            &PredefinedMenuItem::separator(),
            &quit,
        ]);

        let (style, size) = if cfg!(target_os = "macos") {
            (IconStyle::Template, 44)
        } else {
            (IconStyle::Tray, 32)
        };
        let icon = Icon::from_rgba(render_icon(size, style), size, size).ok();

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("gify")
            .with_menu_on_left_click(cfg!(target_os = "macos"));
        if let Some(icon) = icon {
            #[cfg(target_os = "macos")]
            {
                builder = builder.with_icon_templated(icon);
            }
            #[cfg(not(target_os = "macos"))]
            {
                builder = builder.with_icon(icon);
            }
        }
        self.tray = builder.build().ok();
        self.items = Some(Items {
            folder: folder.id().clone(),
            settings: settings.id().clone(),
            quit: quit.id().clone(),
            capture,
            repeat,
            recent,
            recent_items: Vec::new(),
        });
        self.refresh_recent();
    }
}

fn recent_files(dir: &Path, n: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_str()?.to_ascii_lowercase();
            let ok = (name.ends_with(".gif") || name.ends_with(".mp4")) && !name.contains(".part.");
            ok.then(|| Some((e.metadata().ok()?.modified().ok()?, path)))?
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(n).map(|(_, p)| p).collect()
}

/// "Aujourd'hui 10:42 · GIF · 612 Ko"
fn recent_label(path: &Path) -> String {
    use chrono::{DateTime, Datelike, Local};
    const MONTHS: [&str; 12] = ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."];
    let meta = std::fs::metadata(path).ok();
    let when = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let t: DateTime<Local> = t.into();
            let today = Local::now().date_naive();
            let day = if t.date_naive() == today {
                "Aujourd'hui".to_string()
            } else if today.pred_opt() == Some(t.date_naive()) {
                "Hier".to_string()
            } else {
                format!("{} {}", t.day(), MONTHS[t.month0() as usize])
            };
            format!("{day} {}", t.format("%H:%M"))
        })
        .unwrap_or_default();
    let kind = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_uppercase();
    let size = meta.map(|m| crate::theme::format_bytes(m.len())).unwrap_or_default();
    format!("{when} · {kind} · {size}")
}

pub fn run() {
    let Ok(listener) = TcpListener::bind(ipc_addr()) else {
        // Already running: launching gify again starts a capture.
        send_to_running("capture");
        return;
    };

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state == HotKeyState::Pressed {
            let _ = proxy.send_event(UserEvent::Hotkey(e.id));
        }
    }));
    let proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UserEvent::Tray(e));
    }));
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        let _ = proxy.send_event(UserEvent::Menu(e));
    })));
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            if BufReader::new(stream).read_line(&mut line).is_ok() {
                let _ = proxy.send_event(UserEvent::Command(line.trim().to_string()));
            }
        }
    });

    let first_run = !Config::exists();
    let config = Config::load();
    if first_run {
        config.save();
    }
    let Ok(hotkeys) = GlobalHotKeyManager::new() else {
        eprintln!("gify: impossible d'initialiser les raccourcis globaux");
        return;
    };

    let mut daemon = Daemon {
        config,
        config_stamp: config_stamp(),
        hotkeys,
        hotkey: None,
        hotkey_repeat: None,
        tray: None,
        items: None,
        capture: None,
        settings: None,
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(800));
        match event {
            Event::NewEvents(StartCause::Init) => {
                daemon.build_tray();
                daemon.apply_hotkey();
                daemon.apply_autostart();
                if first_run {
                    daemon.open_settings();
                }
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                let was_capturing = daemon.capture.is_some();
                if was_capturing && !alive(&mut daemon.capture) {
                    daemon.refresh_recent();
                }
                alive(&mut daemon.settings);
                daemon.reload_if_changed();
            }
            Event::UserEvent(UserEvent::Hotkey(id)) => {
                let repeat = daemon.hotkey_repeat.is_some_and(|h| h.id() == id);
                daemon.toggle_capture(repeat);
            }
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) if !cfg!(target_os = "macos") => daemon.toggle_capture(false),
            Event::UserEvent(UserEvent::Menu(e)) => {
                let Some(items) = &daemon.items else { return };
                if e.id == *items.capture.id() {
                    daemon.toggle_capture(false);
                } else if e.id == *items.repeat.id() {
                    daemon.toggle_capture(true);
                } else if let Some((_, path)) = items.recent_items.iter().find(|(i, _)| *i.id() == e.id) {
                    let _ = clipboard::copy_file(path);
                } else if e.id == items.folder {
                    daemon.open_folder();
                } else if e.id == items.settings {
                    daemon.open_settings();
                } else if e.id == items.quit {
                    if alive(&mut daemon.capture) {
                        if let Some(c) = daemon.capture.as_mut() {
                            let _ = c.kill();
                        }
                    }
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Command(cmd)) => match cmd.as_str() {
                "capture" => daemon.toggle_capture(false),
                "last" => daemon.toggle_capture(true),
                "settings" => daemon.open_settings(),
                _ => {}
            },
            _ => {}
        }
    });
}
