//! Background process: tray icon, global hotkey, and the launcher of the
//! capture and settings windows (each runs in its own short-lived process so
//! the daemon itself stays tiny and never draws anything).

use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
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
    menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
};

use crate::{
    config::Config,
    icon_art::{IconStyle, render_icon},
    platform,
    settings::pretty_hotkey,
};

/// Local port used to keep a single instance and to forward commands to it.
const IPC_PORT: u16 = 47291;

enum UserEvent {
    Hotkey,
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
    folder: MenuId,
    settings: MenuId,
    quit: MenuId,
}

struct Daemon {
    config: Config,
    config_stamp: Option<SystemTime>,
    hotkeys: GlobalHotKeyManager,
    hotkey: Option<HotKey>,
    tray: Option<TrayIcon>,
    items: Option<Items>,
    capture: Option<Child>,
    settings: Option<Child>,
}

fn config_stamp() -> Option<SystemTime> {
    std::fs::metadata(Config::path()).and_then(|m| m.modified()).ok()
}

fn spawn_self(arg: &str, piped: bool) -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.arg(arg);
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
    fn toggle_capture(&mut self) {
        if alive(&mut self.capture) {
            if let Some(stdin) = self.capture.as_mut().and_then(|c| c.stdin.as_mut()) {
                let _ = stdin.write_all(b"stop\n");
                let _ = stdin.flush();
            }
        } else {
            self.capture = spawn_self("capture", true);
        }
    }

    fn open_settings(&mut self) {
        if !alive(&mut self.settings) {
            self.settings = spawn_self("settings", false);
        }
    }

    fn open_folder(&self) {
        let _ = std::fs::create_dir_all(&self.config.save_dir);
        platform::open_path(&self.config.save_dir);
    }

    fn apply_hotkey(&mut self) {
        if let Some(old) = self.hotkey.take() {
            let _ = self.hotkeys.unregister(old);
        }
        let label = pretty_hotkey(&self.config.hotkey);
        match HotKey::from_str(&self.config.hotkey) {
            Ok(hk) if self.hotkeys.register(hk).is_ok() => {
                self.hotkey = Some(hk);
                self.set_labels(&format!("Nouveau GIF   {label}"), &format!("gify — {label}"));
            }
            _ => {
                self.set_labels("Nouveau GIF", "gify — raccourci indisponible");
            }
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
        let hotkey_changed = new.hotkey != self.config.hotkey;
        let autostart_changed = new.launch_at_login != self.config.launch_at_login;
        self.config = new;
        if hotkey_changed {
            self.apply_hotkey();
        }
        if autostart_changed {
            self.apply_autostart();
        }
    }

    fn build_tray(&mut self) {
        let capture = MenuItem::new("Nouveau GIF", true, None);
        let folder = MenuItem::new("Ouvrir le dossier", true, None);
        let settings = MenuItem::new("Réglages…", true, None);
        let quit = MenuItem::new("Quitter gify", true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &capture,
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
        });
    }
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
            let _ = proxy.send_event(UserEvent::Hotkey);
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
                alive(&mut daemon.capture);
                alive(&mut daemon.settings);
                daemon.reload_if_changed();
            }
            Event::UserEvent(UserEvent::Hotkey) => daemon.toggle_capture(),
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) if !cfg!(target_os = "macos") => daemon.toggle_capture(),
            Event::UserEvent(UserEvent::Menu(e)) => {
                let Some(items) = &daemon.items else { return };
                if e.id == *items.capture.id() {
                    daemon.toggle_capture();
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
                "capture" => daemon.toggle_capture(),
                "settings" => daemon.open_settings(),
                _ => {}
            },
            _ => {}
        }
    });
}
