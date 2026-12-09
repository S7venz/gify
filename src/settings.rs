//! Settings window. Every change is written to disk immediately; the tray
//! daemon notices the file changed and applies it (hotkey, launch at login).

use std::str::FromStr;

use eframe::egui::{self, CornerRadius, Event, Key, Margin, RichText, Stroke, Vec2, ViewportBuilder};
use global_hotkey::hotkey::HotKey;

use crate::{
    config::{Appearance, Config, Format, MANUAL_CAP_SECS, Quality, StopMode},
    platform,
    theme::{self, Kind},
};

pub fn run() -> eframe::Result<()> {
    let mut viewport = ViewportBuilder::default()
        .with_title("Réglages")
        .with_app_id("gify")
        .with_inner_size([480.0, 820.0])
        .with_min_inner_size([440.0, 480.0])
        .with_icon(crate::app_icon());
    if cfg!(target_os = "macos") {
        viewport = viewport
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false);
    }
    let mut options = eframe::NativeOptions {
        viewport,
        centered: true,
        persist_window: false,
        ..Default::default()
    };
    crate::capture::accessory_app(&mut options);

    eframe::run_native(
        "gify-settings",
        options,
        Box::new(|cc| {
            let config = Config::load();
            theme::install(&cc.egui_ctx, config.appearance);
            Ok(Box::new(SettingsApp {
                saved: config.clone(),
                config,
                recording_hotkey: None,
                hotkey_error: None,
            }))
        }),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    Main,
    Repeat,
}

struct SettingsApp {
    config: Config,
    saved: Config,
    /// Which hotkey is being recorded, if any.
    recording_hotkey: Option<HotkeyField>,
    hotkey_error: Option<String>,
}

impl eframe::App for SettingsApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl SettingsApp {
    fn draw(&mut self, ui: &mut egui::Ui) {
        if self.recording_hotkey.is_some() {
            self.capture_hotkey(ui.ctx());
        }
        let p = theme::palette(ui.ctx());

        // On macOS the content runs under the transparent title bar, so leave
        // room for the window buttons.
        let top = if cfg!(target_os = "macos") { 44 } else { 20 };
        egui::Frame::new().fill(p.window).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(Margin { left: 20, right: 20, top, bottom: 20 })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(RichText::new("Réglages").font(theme::semibold(20.0)).color(p.text));
                        ui.add_space(20.0);
                        self.capture_group(ui);
                        ui.add_space(20.0);
                        self.render_group(ui);
                        ui.add_space(20.0);
                        self.after_group(ui);
                        ui.add_space(20.0);
                        self.system_group(ui);
                        ui.add_space(16.0);
                        egui::Frame::new().inner_margin(Margin::symmetric(14, 0)).show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("gify {}", env!("CARGO_PKG_VERSION")))
                                    .font(theme::sans(12.0))
                                    .color(p.text3),
                            );
                        });
                    });
            });
        });

        if self.config.appearance != self.saved.appearance {
            theme::set_appearance(ui.ctx(), self.config.appearance);
        }
        if self.config != self.saved {
            self.config.save();
            self.saved = self.config.clone();
        }
    }
}

impl SettingsApp {
    fn capture_group(&mut self, ui: &mut egui::Ui) {
        theme::group(ui, |ui| {
            theme::row(ui, "Raccourci", Some("Démarre la capture, puis l'arrête."), |ui| {
                self.hotkey_button(ui, HotkeyField::Main);
            });
            theme::divider(ui);
            theme::row(ui, "Refaire la dernière zone", Some("Relance sur la même zone, sans la choisir."), |ui| {
                self.hotkey_button(ui, HotkeyField::Repeat);
            });
            theme::divider(ui);
            theme::row(ui, "Arrêt", None, |ui| {
                theme::segmented(
                    ui,
                    &mut self.config.stop_mode,
                    &[(StopMode::Auto, "Auto"), (StopMode::Manual, "Manuel")],
                );
            });
            theme::divider(ui);
            match self.config.stop_mode {
                StopMode::Auto => {
                    theme::row(ui, "Durée maximale", None, |ui| {
                        let p = theme::palette(ui.ctx());
                        ui.add_sized(
                            [36.0, 16.0],
                            egui::Label::new(
                                RichText::new(format!("{} s", self.config.duration_secs))
                                    .font(theme::mono(12.0))
                                    .color(p.text2),
                            ),
                        );
                        theme::slider(ui, &mut self.config.duration_secs, 1..=60);
                    });
                }
                StopMode::Manual => {
                    let desc = format!("Vous arrêtez quand vous voulez, au plus {} min.", MANUAL_CAP_SECS / 60);
                    theme::row(ui, "Durée maximale", Some(&desc), |_| {});
                }
            }
            theme::divider(ui);
            theme::row(ui, "Compte à rebours", None, |ui| {
                theme::segmented(ui, &mut self.config.countdown_secs, &[(0, "Aucun"), (3, "3 s"), (5, "5 s")]);
            });
            theme::divider(ui);
            theme::row(ui, "Ajuster la zone avant de lancer", Some("Poignées sur la zone, puis Entrée."), |ui| {
                theme::toggle(ui, &mut self.config.confirm_region)
            });
        });
        if let Some(err) = &self.hotkey_error {
            theme::footnote(ui, err);
        } else if self.recording_hotkey.is_some() {
            theme::footnote(ui, "Appuyez sur la combinaison voulue. Échap pour annuler.");
        } else if cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some() {
            theme::footnote(
                ui,
                "Sous Wayland, les raccourcis globaux ne sont pas disponibles. Associez « gify --capture » et « gify --last » à des raccourcis dans les réglages du bureau.",
            );
        }
    }

    fn render_group(&mut self, ui: &mut egui::Ui) {
        let gif = self.config.format == Format::Gif;
        theme::group(ui, |ui| {
            theme::row(
                ui,
                "Format",
                Some(if gif { "Animé partout, plus lourd." } else { "Vidéo H.264, bien plus légère." }),
                |ui| {
                    theme::segmented(ui, &mut self.config.format, &[(Format::Gif, "GIF"), (Format::Mp4, "MP4")]);
                },
            );
            theme::divider(ui);
            theme::row(ui, "Images par seconde", None, |ui| {
                theme::segmented(ui, &mut self.config.fps, &[(10, "10"), (15, "15"), (20, "20"), (30, "30")]);
            });
            theme::divider(ui);
            theme::row(ui, "Largeur maximale", None, |ui| {
                theme::segmented(
                    ui,
                    &mut self.config.max_width,
                    &[(0, "Originale"), (1280, "1280"), (960, "960"), (640, "640")],
                );
            });
            if gif {
                theme::divider(ui);
                theme::row(ui, "Couleurs", None, |ui| {
                    theme::segmented(
                        ui,
                        &mut self.config.quality,
                        &[(Quality::Fast, "Rapide"), (Quality::Balanced, "Équilibré"), (Quality::Fine, "Fin")],
                    );
                });
                theme::divider(ui);
                theme::row(ui, "Tramage", Some("Dégradés plus doux, fichier plus lourd."), |ui| {
                    theme::toggle(ui, &mut self.config.dither)
                });
            }
            theme::divider(ui);
            let (label, desc) = if cfg!(target_os = "macos") {
                ("Taille 1× sur écran Retina", "Fichier quatre fois plus léger.")
            } else {
                ("Taille 1× sur écran haute densité", "Écrans à 200 %. Fichier quatre fois plus léger.")
            };
            theme::row(ui, label, Some(desc), |ui| {
                theme::toggle(ui, &mut self.config.downscale_hidpi)
            });
            if cfg!(target_os = "macos") {
                theme::divider(ui);
                theme::row(ui, "Afficher le curseur", None, |ui| theme::toggle(ui, &mut self.config.show_cursor));
            }
            theme::divider(ui);
            theme::row(ui, "Afficher les clics", None, |ui| theme::toggle(ui, &mut self.config.show_clicks));
            theme::divider(ui);
            theme::row(ui, "Afficher les raccourcis clavier", Some("Seulement les raccourcis, jamais la saisie."), |ui| {
                theme::toggle(ui, &mut self.config.show_keys)
            });
        });
        if cfg!(target_os = "macos") && (self.config.show_clicks || self.config.show_keys) {
            theme::footnote(ui, "macOS demandera l'accès Accessibilité au premier enregistrement.");
        }
    }

    fn after_group(&mut self, ui: &mut egui::Ui) {
        theme::group(ui, |ui| {
            theme::row(
                ui,
                "Copier dans le presse-papiers",
                Some("Le fichier, prêt à coller dans Discord ou Slack."),
                |ui| theme::toggle(ui, &mut self.config.copy_to_clipboard),
            );
            theme::divider(ui);
            theme::row(ui, "Afficher l'aperçu", None, |ui| theme::toggle(ui, &mut self.config.show_preview));
            theme::divider(ui);
            theme::row(ui, "Taille maximale", None, |ui| {
                theme::segmented(
                    ui,
                    &mut self.config.size_limit_mb,
                    &[(0, "Libre"), (10, "10 Mo"), (25, "25 Mo"), (50, "50 Mo")],
                );
            });
        });
        theme::footnote(ui, "Au-delà, le fichier est réduit. 10 Mo : la limite d'envoi de Discord sans Nitro.");
    }

    fn system_group(&mut self, ui: &mut egui::Ui) {
        theme::group(ui, |ui| {
            let path = self.config.save_dir.display().to_string();
            let mut open = false;
            let mut change = false;
            theme::row(ui, "Dossier", None, |ui| {
                change = theme::button(ui, "Changer…", Kind::Secondary).clicked();
                open = theme::button(ui, "Ouvrir", Kind::Ghost).clicked();
            });
            let p = theme::palette(ui.ctx());
            ui.add_space(-6.0);
            egui::Frame::new().inner_margin(Margin { left: 14, right: 14, top: 0, bottom: 10 }).show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(tilde(&path)).font(theme::mono(12.0)).color(p.text2))
                        .truncate(),
                );
            });
            if open {
                let _ = std::fs::create_dir_all(&self.config.save_dir);
                platform::open_path(&self.config.save_dir);
            }
            if change {
                if let Some(dir) = rfd::FileDialog::new().set_directory(&self.config.save_dir).pick_folder() {
                    self.config.save_dir = dir;
                }
            }
            theme::divider(ui);
            theme::row(ui, "Apparence", None, |ui| {
                theme::segmented(
                    ui,
                    &mut self.config.appearance,
                    &[(Appearance::System, "Système"), (Appearance::Dark, "Sombre"), (Appearance::Light, "Clair")],
                );
            });
            theme::divider(ui);
            theme::row(ui, "Lancer à l'ouverture de session", None, |ui| {
                theme::toggle(ui, &mut self.config.launch_at_login)
            });
        });
    }

    fn hotkey_button(&mut self, ui: &mut egui::Ui, field: HotkeyField) {
        let p = theme::palette(ui.ctx());
        let recording = self.recording_hotkey == Some(field);
        let value = match field {
            HotkeyField::Main => &self.config.hotkey,
            HotkeyField::Repeat => &self.config.hotkey_repeat,
        };
        let (text, color) = if recording {
            ("…".to_string(), p.text2)
        } else if value.is_empty() {
            ("Aucun".to_string(), p.text2)
        } else {
            (pretty_hotkey(value), p.text)
        };
        let button = egui::Button::new(RichText::new(text).font(theme::mono(12.0)).color(color))
            .fill(if recording { p.group } else { p.control })
            .stroke(Stroke::new(1.0, if recording { p.focus } else { p.hairline }))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(64.0, 26.0));
        if ui.add(button).clicked() {
            self.recording_hotkey = if recording { None } else { Some(field) };
            self.hotkey_error = None;
        }
    }

    fn capture_hotkey(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        for e in events {
            let Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = e
            else {
                continue;
            };
            let Some(field) = self.recording_hotkey else { return };
            if key == Key::Escape && modifiers.is_none() {
                self.recording_hotkey = None;
                return;
            }
            let mut parts: Vec<&str> = Vec::new();
            if modifiers.ctrl {
                parts.push("Ctrl");
            }
            if modifiers.mac_cmd || (cfg!(target_os = "macos") && modifiers.command && !modifiers.ctrl) {
                parts.push("Super");
            }
            if modifiers.alt {
                parts.push("Alt");
            }
            if modifiers.shift {
                parts.push("Shift");
            }
            let name = key.name();
            let is_fn = name.starts_with('F') && name.len() > 1 && name[1..].chars().all(|c| c.is_ascii_digit());
            if parts.is_empty() && !is_fn {
                self.hotkey_error = Some("Ajoutez au moins une touche de modification (Ctrl, Alt, Maj…)".into());
                continue;
            }
            let combo = if parts.is_empty() {
                name.to_string()
            } else {
                format!("{}+{}", parts.join("+"), name)
            };
            match HotKey::from_str(&combo) {
                Ok(_) => {
                    let other = match field {
                        HotkeyField::Main => &self.config.hotkey_repeat,
                        HotkeyField::Repeat => &self.config.hotkey,
                    };
                    if HotKey::from_str(other).ok() == HotKey::from_str(&combo).ok() {
                        self.hotkey_error = Some("Ce raccourci est déjà utilisé par l'autre action.".into());
                    } else {
                        match field {
                            HotkeyField::Main => self.config.hotkey = combo,
                            HotkeyField::Repeat => self.config.hotkey_repeat = combo,
                        }
                        self.hotkey_error = None;
                    }
                }
                Err(_) => self.hotkey_error = Some(format!("Touche non prise en charge : {name}")),
            }
            self.recording_hotkey = None;
            return;
        }
        ctx.request_repaint();
    }
}

pub fn pretty_hotkey(s: &str) -> String {
    let parts: Vec<String> = s
        .split('+')
        .map(|p| {
            let p = p.trim();
            if cfg!(target_os = "macos") {
                match p.to_ascii_lowercase().as_str() {
                    "alt" | "option" => "⌥".into(),
                    "shift" => "⇧".into(),
                    "super" | "cmd" | "command" | "meta" => "⌘".into(),
                    "ctrl" | "control" => "⌃".into(),
                    _ => p.to_string(),
                }
            } else {
                match p.to_ascii_lowercase().as_str() {
                    "shift" => "Maj".into(),
                    "super" | "meta" => "Win".into(),
                    _ => p.to_string(),
                }
            }
        })
        .collect();
    if cfg!(target_os = "macos") {
        parts.join(" ")
    } else {
        parts.join(" + ")
    }
}

/// Shorten the home directory to `~` for display.
fn tilde(path: &str) -> String {
    match dirs::home_dir().map(|h| h.display().to_string()) {
        Some(home) if !home.is_empty() && path.starts_with(&home) => format!("~{}", &path[home.len()..]),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod previews {
    use super::*;
    use egui_kittest::Harness;

    /// `GIFY_PREVIEW_DIR=/tmp/gify cargo test previews -- --ignored`
    #[test]
    #[ignore]
    fn previews() {
        let dir = std::path::PathBuf::from(std::env::var("GIFY_PREVIEW_DIR").unwrap_or_else(|_| "target/previews".into()));
        std::fs::create_dir_all(&dir).unwrap();
        for (tag, appearance) in [("dark", Appearance::Dark), ("light", Appearance::Light)] {
            let config = Config { appearance, ..Config::default() };
            let mut app = SettingsApp { saved: config.clone(), config, recording_hotkey: None, hotkey_error: None };
            let mut installed = false;
            let mut h = Harness::builder()
                .with_size(Vec2::new(480.0, 1500.0))
                .with_pixels_per_point(2.0)
                .wgpu()
                .build_ui(move |ui| {
                    if !installed {
                        theme::install(ui.ctx(), appearance);
                        installed = true;
                        return;
                    }
                    // Draw without saving to the user's real config file.
                    let saved = app.config.clone();
                    app.saved = saved;
                    app.draw(ui);
                });
            h.run_steps(4);
            h.render().unwrap().save(dir.join(format!("settings-{tag}.png"))).unwrap();
        }
    }
}
