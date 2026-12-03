#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod clipboard;
mod config;
mod daemon;
mod icon_art;
mod platform;
mod recorder;
mod settings;
mod theme;

use std::sync::Arc;

pub fn app_icon() -> Arc<eframe::egui::IconData> {
    let size = 128;
    Arc::new(eframe::egui::IconData {
        rgba: icon_art::render_icon(size, icon_art::IconStyle::App),
        width: size,
        height: size,
    })
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        // Internal: spawned by the daemon.
        "capture" => {
            let _ = capture::run();
        }
        "settings" => {
            let _ = settings::run();
        }
        // Public: forward to a running instance, or run once.
        "--capture" | "-c" => {
            if !daemon::send_to_running("capture") {
                let _ = capture::run();
            }
        }
        "--settings" | "-s" => {
            if !daemon::send_to_running("settings") {
                let _ = settings::run();
            }
        }
        "--version" | "-V" => println!("gify {}", env!("CARGO_PKG_VERSION")),
        "--help" | "-h" => {
            println!(
                "gify {}\n\nSans argument : démarre gify dans la barre système.\n  -c, --capture    lance une capture\n  -s, --settings   ouvre les paramètres",
                env!("CARGO_PKG_VERSION")
            );
        }
        _ => daemon::run(),
    }
}
