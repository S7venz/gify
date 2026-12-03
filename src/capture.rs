//! The capture process: one window that turns into, in order, the region
//! selector, the recording HUD and the result toast.

use std::{
    io::BufRead,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Key, Pos2, Rect, Stroke, StrokeKind, Vec2,
    ViewportBuilder, ViewportCommand, ViewportId,
};
use xcap::Monitor;

use crate::{
    clipboard,
    config::{Config, StopMode},
    platform,
    recorder::{Options, Recording, Region, Stats},
    theme::{self, Icon, Kind, REC},
};

/// Transparent margin around floating surfaces so their shadow fits inside
/// the window.
const M: f32 = 12.0;
const HUD_H: f32 = 44.0;
const TOAST_W: f32 = 320.0;
const TOAST_LIFETIME: f32 = 8.0;
/// Time given to the window to leave the selected area before frames are taken.
const ARM_DELAY: Duration = Duration::from_millis(160);

#[derive(Clone, Copy)]
struct MonitorGeo {
    index: usize,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    /// Size of one egui point in monitor units.
    unit: f32,
}

impl MonitorGeo {
    fn rect_points(&self) -> Rect {
        Rect::from_min_size(
            Pos2::new(self.x / self.unit, self.y / self.unit),
            Vec2::new(self.w / self.unit, self.h / self.unit),
        )
    }
}

enum Phase {
    Select {
        start: Option<Pos2>,
    },
    Arming {
        region: Region,
        area: Rect,
        since: Instant,
    },
    Recording {
        rec: Recording,
        area: Rect,
    },
    Finishing {
        rec: Recording,
    },
    Done {
        stats: Stats,
        copied: Option<Result<(), String>>,
        last_hover: Instant,
    },
    Failed {
        message: String,
        last_hover: Instant,
    },
    Closing,
}

struct CaptureApp {
    config: Config,
    geo: MonitorGeo,
    screen: Option<(egui::TextureHandle, [usize; 2])>,
    phase: Phase,
    external_stop: Arc<AtomicBool>,
    monitor_points: Rect,
    first_frame: bool,
}

pub fn run() -> eframe::Result<()> {
    platform::init_dpi_awareness();
    let config = Config::load();

    let monitors = Monitor::all().unwrap_or_default();
    let index = platform::monitor_under_cursor(&monitors);
    let monitor = monitors.get(index);

    let geo = monitor
        .map(|m| {
            let scale = m.scale_factor().unwrap_or(1.0).max(0.5);
            MonitorGeo {
                index,
                x: m.x().unwrap_or(0) as f32,
                y: m.y().unwrap_or(0) as f32,
                w: m.width().unwrap_or(1280) as f32,
                h: m.height().unwrap_or(800) as f32,
                unit: if cfg!(target_os = "macos") { 1.0 } else { scale },
            }
        })
        .unwrap_or(MonitorGeo {
            index: 0,
            x: 0.0,
            y: 0.0,
            w: 1280.0,
            h: 800.0,
            unit: 1.0,
        });

    // Freeze the screen before any window exists.
    let shot = monitor.ok_or_else(|| "Aucun écran détecté".to_string()).and_then(|m| {
        m.capture_image().map_err(|e| e.to_string())
    });

    let mon = geo.rect_points();
    let mut viewport = ViewportBuilder::default()
        .with_title("gify")
        .with_app_id("gify")
        .with_decorations(false)
        .with_resizable(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_has_shadow(false)
        .with_transparent(true)
        .with_icon(crate::app_icon());

    let initial_phase;
    match &shot {
        Ok(_) => {
            initial_phase = Phase::Select { start: None };
            viewport = viewport.with_position(mon.min).with_inner_size(mon.size());
            if !cfg!(target_os = "macos") {
                viewport = viewport.with_monitor(geo.index);
            }
        }
        Err(e) => {
            let message = if cfg!(target_os = "macos") {
                "gify n'a pas accès à l'écran. Autorisez-le dans Réglages Système, Confidentialité et sécurité, Enregistrement de l'écran.".to_string()
            } else {
                format!("Capture d'écran impossible : {e}")
            };
            let size = error_toast_size(&message);
            initial_phase = Phase::Failed {
                message,
                last_hover: Instant::now(),
            };
            viewport = viewport
                .with_position(toast_position(mon, size))
                .with_inner_size(size);
        }
    }

    let external_stop = Arc::new(AtomicBool::new(false));
    let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::default();
    listen_stdin(external_stop.clone(), ctx_slot.clone());

    let mut options = eframe::NativeOptions {
        viewport,
        persist_window: false,
        ..Default::default()
    };
    accessory_app(&mut options);

    eframe::run_native(
        "gify-capture",
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx, config.appearance);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            *ctx_slot.lock().unwrap() = Some(cc.egui_ctx.clone());

            let screen = shot.ok().map(|img| {
                let size = [img.width() as usize, img.height() as usize];
                let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
                let tex = cc
                    .egui_ctx
                    .load_texture("screen", color, egui::TextureOptions::LINEAR);
                (tex, size)
            });

            Ok(Box::new(CaptureApp {
                config,
                geo,
                screen,
                phase: initial_phase,
                external_stop,
                monitor_points: mon,
                first_frame: true,
            }))
        }),
    )
}

/// Keep helper processes out of the Dock / app switcher on macOS.
pub fn accessory_app(options: &mut eframe::NativeOptions) {
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_activation_policy(ActivationPolicy::Accessory);
        }));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = options;
}


/// The tray daemon talks to this process through stdin: one line per command.
fn listen_stdin(stop: Arc<AtomicBool>, ctx: Arc<Mutex<Option<egui::Context>>>) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim() == "stop" {
                stop.store(true, Ordering::Release);
                if let Some(ctx) = ctx.lock().unwrap().as_ref() {
                    ctx.request_repaint();
                }
            }
        }
    });
}

fn toast_position(mon: Rect, size: Vec2) -> Pos2 {
    let bottom = if cfg!(target_os = "windows") {
        64.0
    } else if cfg!(target_os = "macos") {
        24.0
    } else {
        48.0
    };
    Pos2::new(mon.max.x - size.x - 24.0 + M, mon.max.y - size.y - bottom + M)
}

/// Window size of the HUD: the pill plus its shadow margin.
fn hud_size(auto: bool) -> Vec2 {
    Vec2::new(if auto { 244.0 } else { 196.0 }, HUD_H) + Vec2::splat(2.0 * M)
}

/// Centred under the recorded area, or above it / inside it when there is no
/// room. The window itself is excluded from the capture.
fn hud_position(area: Rect, mon: Rect, size: Vec2) -> Pos2 {
    let gap = 14.0;
    let pill = size - Vec2::splat(2.0 * M);
    let mut y = area.max.y + gap;
    if y + pill.y > mon.max.y - 8.0 {
        y = area.min.y - gap - pill.y;
    }
    if y < mon.min.y + 8.0 {
        y = area.max.y - pill.y - 28.0;
    }
    let x = (area.center().x - pill.x / 2.0).clamp(mon.min.x + 8.0, mon.max.x - pill.x - 8.0);
    Pos2::new(x - M, y - M)
}

fn output_path(config: &Config) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let dir = &config.save_dir;
    let mut path = dir.join(format!("gify_{stamp}.gif"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("gify_{stamp}_{n}.gif"));
        n += 1;
    }
    path
}

impl eframe::App for CaptureApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.first_frame {
            self.first_frame = false;
            if matches!(self.phase, Phase::Select { .. }) {
                platform::raise_overlay(frame);
            }
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        let phase = std::mem::replace(&mut self.phase, Phase::Closing);
        self.phase = match phase {
            Phase::Select { start } => self.select(ui, start),
            Phase::Arming {
                region,
                area,
                since,
            } => self.arming(ui, region, area, since),
            Phase::Recording { rec, area } => self.recording(ui, rec, area),
            Phase::Finishing { rec } => self.finishing(ui, rec),
            Phase::Done {
                stats,
                copied,
                last_hover,
            } => self.done(ui, stats, copied, last_hover),
            Phase::Failed {
                message,
                last_hover,
            } => self.failed(ui, message, last_hover),
            Phase::Closing => Phase::Closing,
        };

        if matches!(self.phase, Phase::Closing) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }
}

impl CaptureApp {
    fn auto(&self) -> bool {
        self.config.stop_mode == StopMode::Auto
    }

    // -- 1. Region selection -------------------------------------------------

    fn select(&mut self, ui: &mut egui::Ui, mut start: Option<Pos2>) -> Phase {
        let ctx = ui.ctx().clone();
        let full = ctx.content_rect();
        let painter = ui.painter().clone();

        if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
            if outer.width() > 100.0 {
                self.monitor_points = outer;
            }
        }

        let (pos, pressed, released, cancel) = ctx.input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.key_pressed(Key::Escape) || i.pointer.secondary_pressed(),
            )
        });
        if cancel || self.external_stop.swap(false, Ordering::AcqRel) {
            return Phase::Closing;
        }
        ctx.set_cursor_icon(CursorIcon::Crosshair);

        if pressed {
            start = pos;
        }
        let selection = match (start, pos) {
            (Some(a), Some(b)) => Some(Rect::from_two_pos(a, b).intersect(full)),
            _ => None,
        };

        // Frozen screen, dimmed everywhere but the selection.
        if let Some((tex, _)) = &self.screen {
            painter.image(
                tex.id(),
                full,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        let dim = Color32::from_black_alpha(128);
        match selection {
            Some(sel) if sel.width() >= 1.0 && sel.height() >= 1.0 => {
                for r in [
                    Rect::from_min_max(full.min, Pos2::new(full.max.x, sel.min.y)),
                    Rect::from_min_max(Pos2::new(full.min.x, sel.max.y), full.max),
                    Rect::from_min_max(Pos2::new(full.min.x, sel.min.y), Pos2::new(sel.min.x, sel.max.y)),
                    Rect::from_min_max(Pos2::new(sel.max.x, sel.min.y), Pos2::new(full.max.x, sel.max.y)),
                ] {
                    painter.rect_filled(r, 0, dim);
                }
                self.paint_selection(&painter, sel, full);
            }
            _ => {
                painter.rect_filled(full, 0, dim);
                if let Some(p) = pos {
                    let guide = Stroke::new(1.0, Color32::from_white_alpha(56));
                    painter.line_segment([Pos2::new(full.min.x, p.y), Pos2::new(full.max.x, p.y)], guide);
                    painter.line_segment([Pos2::new(p.x, full.min.y), Pos2::new(p.x, full.max.y)], guide);
                }
                self.paint_hint(&painter, full);
            }
        }

        if released && start.is_some() {
            let sel = selection.unwrap_or(full);
            let sel = if sel.width() < 6.0 || sel.height() < 6.0 { full } else { sel };
            return self.arm(&ctx, sel, full);
        }

        Phase::Select { start }
    }

    /// Pill at the top of the screen: what each gesture does.
    fn paint_hint(&self, painter: &egui::Painter, full: Rect) {
        let p = theme::palette(painter.ctx());
        let parts = [("Glisser", "une zone"), ("Clic", "plein écran"), ("Échap", "annuler")];
        let galleys: Vec<_> = parts
            .iter()
            .map(|(k, v)| {
                (
                    painter.layout_no_wrap(k.to_string(), theme::medium(13.0), p.text),
                    painter.layout_no_wrap(v.to_string(), theme::sans(13.0), p.text2),
                )
            })
            .collect();
        let inner: f32 = galleys.iter().map(|(a, b)| a.size().x + 6.0 + b.size().x).sum::<f32>()
            + 16.0 * (parts.len() as f32 - 1.0);
        let rect = Rect::from_center_size(Pos2::new(full.center().x, full.min.y + 60.0), Vec2::new(inner + 28.0, 32.0));
        theme::floating(painter, p, rect, 16, p.hud);
        let mut x = rect.min.x + 14.0;
        for (k, v) in galleys {
            let y = rect.center().y - k.size().y / 2.0;
            let kw = k.size().x;
            let vw = v.size().x;
            painter.galley(Pos2::new(x, y), k, p.text);
            painter.galley(Pos2::new(x + kw + 6.0, y), v, p.text2);
            x += kw + 6.0 + vw + 16.0;
        }
    }

    fn paint_selection(&self, painter: &egui::Painter, sel: Rect, full: Rect) {
        let white = Color32::WHITE;
        painter.rect_stroke(sel, 0, Stroke::new(1.0, white), StrokeKind::Outside);
        // Corner marks, 14 pt long, 3 pt thick, sitting on the frame.
        let len = 14.0_f32.min(sel.width() / 2.0).min(sel.height() / 2.0);
        let t = 3.0;
        for (c, dx, dy) in [
            (sel.left_top(), 1.0, 1.0),
            (sel.right_top(), -1.0, 1.0),
            (sel.left_bottom(), 1.0, -1.0),
            (sel.right_bottom(), -1.0, -1.0),
        ] {
            let o = c - Vec2::new(dx, dy) * (t - 1.0);
            painter.rect_filled(Rect::from_two_pos(o, o + Vec2::new(dx * len, dy * t)), 0, white);
            painter.rect_filled(Rect::from_two_pos(o, o + Vec2::new(dx * t, dy * len)), 0, white);
        }

        // Size in real pixels, above the top-left corner.
        let px = self
            .screen
            .as_ref()
            .map(|(_, s)| (s[0] as f32 / full.width(), s[1] as f32 / full.height()))
            .unwrap_or((1.0, 1.0));
        let label = format!(
            "{} × {}",
            (sel.width() * px.0).round() as u32,
            (sel.height() * px.1).round() as u32
        );
        let galley = painter.layout_no_wrap(label, theme::mono(12.0), white);
        let size = galley.size() + Vec2::new(12.0, 6.0);
        let mut at = Pos2::new(sel.min.x, sel.min.y - size.y - 10.0);
        if at.y < full.min.y + 4.0 {
            at = Pos2::new(sel.min.x + 8.0, sel.min.y + 8.0);
        }
        let rect = Rect::from_min_size(at, size);
        painter.rect_filled(rect, CornerRadius::same(4), Color32::from_black_alpha(184));
        painter.galley(rect.center() - galley.size() / 2.0, galley, white);
    }

    fn arm(&mut self, ctx: &egui::Context, sel: Rect, full: Rect) -> Phase {
        let g = self.geo;
        let fx = ((sel.min.x - full.min.x) / full.width()).clamp(0.0, 1.0);
        let fy = ((sel.min.y - full.min.y) / full.height()).clamp(0.0, 1.0);
        let fw = (sel.width() / full.width()).clamp(0.0, 1.0);
        let fh = (sel.height() / full.height()).clamp(0.0, 1.0);
        let x = ((fx * g.w).round() as u32).min(g.w as u32 - 1);
        let y = ((fy * g.h).round() as u32).min(g.h as u32 - 1);
        let width = ((fw * g.w).round() as u32).clamp(2, g.w as u32 - x);
        let height = ((fh * g.h).round() as u32).clamp(2, g.h as u32 - y);
        let region = Region {
            monitor: g.index,
            x,
            y,
            width,
            height,
        };

        let mon = self.monitor_points;
        let area = sel.translate(mon.min.to_vec2() - full.min.to_vec2());

        // The frozen screen is no longer needed.
        self.screen = None;

        let size = hud_size(self.auto());
        if !cfg!(target_os = "macos") {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
        ctx.send_viewport_cmd(ViewportCommand::ContentProtected(true));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(hud_position(area, mon, size)));
        ctx.request_repaint();

        Phase::Arming {
            region,
            area,
            since: Instant::now(),
        }
    }

    // -- 2. Recording ----------------------------------------------------------

    fn arming(&mut self, ui: &mut egui::Ui, region: Region, area: Rect, since: Instant) -> Phase {
        let limit = self.auto().then(|| self.config.time_limit() as f32);
        self.paint_hud(ui, 0.0, limit, HudState::Arming);
        if since.elapsed() < ARM_DELAY {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
            return Phase::Arming {
                region,
                area,
                since,
            };
        }
        let c = &self.config;
        let options = Options {
            fps: c.fps.clamp(5, 50),
            max_width: c.max_width,
            downscale_hidpi: c.downscale_hidpi,
            speed: c.quality.speed(),
            show_cursor: c.show_cursor,
        };
        match Recording::start(region, options, output_path(c)) {
            Ok(rec) => Phase::Recording { rec, area },
            Err(message) => self.fail(ui.ctx(), message),
        }
    }

    fn recording(&mut self, ui: &mut egui::Ui, rec: Recording, area: Rect) -> Phase {
        let ctx = ui.ctx().clone();
        let paused = rec.is_paused();
        self.show_frame(&ctx, area, paused);

        let limit = self.config.time_limit() as f32;
        let elapsed = rec.elapsed().as_secs_f32();
        let state = if paused { HudState::Paused } else { HudState::Live };
        let action = self.paint_hud(ui, elapsed, Some(limit).filter(|_| self.auto()), state);

        let (enter, space, esc) = ctx.input(|i| {
            (
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Space),
                i.key_pressed(Key::Escape),
            )
        });

        if esc || action == HudAction::Cancel {
            rec.cancel();
            return Phase::Closing;
        }
        if space || action == HudAction::TogglePause {
            rec.set_paused(!paused);
            ctx.request_repaint();
            return Phase::Recording { rec, area };
        }
        if enter
            || action == HudAction::Stop
            || elapsed >= limit
            || self.external_stop.swap(false, Ordering::AcqRel)
        {
            rec.stop();
            ctx.request_repaint();
            return Phase::Finishing { rec };
        }

        ctx.request_repaint_after(Duration::from_millis(50));
        Phase::Recording { rec, area }
    }

    /// Dashed frame around the recorded area, made of four click-through
    /// windows placed just outside of it so they never end up in the GIF.
    /// A dark underlay keeps it visible on light content.
    fn show_frame(&self, ctx: &egui::Context, area: Rect, paused: bool) {
        let t = 2.0;
        let gap = 2.0;
        let o = area.expand(gap);
        let mon = self.monitor_points;
        let strips = [
            Rect::from_min_max(Pos2::new(o.min.x - t, o.min.y - t), Pos2::new(o.max.x + t, o.min.y)),
            Rect::from_min_max(Pos2::new(o.min.x - t, o.max.y), Pos2::new(o.max.x + t, o.max.y + t)),
            Rect::from_min_max(Pos2::new(o.min.x - t, o.min.y), Pos2::new(o.min.x, o.max.y)),
            Rect::from_min_max(Pos2::new(o.max.x, o.min.y), Pos2::new(o.max.x + t, o.max.y)),
        ];
        let dash_alpha = if paused { 130 } else { 230 };
        for (i, strip) in strips.iter().enumerate() {
            if !mon.contains_rect(*strip) {
                continue;
            }
            let builder = ViewportBuilder::default()
                .with_title("gify")
                .with_decorations(false)
                .with_resizable(false)
                .with_always_on_top()
                .with_taskbar(false)
                .with_has_shadow(false)
                .with_active(false)
                .with_mouse_passthrough(true)
                .with_position(strip.min)
                .with_inner_size(strip.size());
            let horizontal = i < 2;
            ctx.show_viewport_immediate(ViewportId::from_hash_of(("frame", i)), builder, move |ui, _| {
                let r = ui.ctx().content_rect();
                let painter = ui.painter();
                painter.rect_filled(r, 0, Color32::from_black_alpha(110));
                let (len, step) = (6.0, 10.0);
                let span = if horizontal { r.width() } else { r.height() };
                let mut d = 0.0;
                while d < span {
                    let seg = if horizontal {
                        Rect::from_min_max(Pos2::new(r.min.x + d, r.min.y), Pos2::new((r.min.x + d + len).min(r.max.x), r.max.y))
                    } else {
                        Rect::from_min_max(Pos2::new(r.min.x, r.min.y + d), Pos2::new(r.max.x, (r.min.y + d + len).min(r.max.y)))
                    };
                    painter.rect_filled(seg, 0, Color32::from_white_alpha(dash_alpha));
                    d += step;
                }
            });
        }
    }

    fn finishing(&mut self, ui: &mut egui::Ui, mut rec: Recording) -> Phase {
        let ctx = ui.ctx().clone();
        self.paint_finishing(ui, &rec);

        if !rec.is_finished() {
            ctx.request_repaint_after(Duration::from_millis(33));
            return Phase::Finishing { rec };
        }
        match rec.finish() {
            Ok(stats) => {
                let copied = self
                    .config
                    .copy_to_clipboard
                    .then(|| clipboard::copy_file(&stats.path));
                if !self.config.show_preview {
                    return Phase::Closing;
                }
                let size = toast_size(&stats);
                ctx.send_viewport_cmd(ViewportCommand::ContentProtected(false));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(toast_position(
                    self.monitor_points,
                    size,
                )));
                Phase::Done {
                    stats,
                    copied,
                    last_hover: Instant::now(),
                }
            }
            Err(message) => self.fail(&ctx, message),
        }
    }

    fn fail(&mut self, ctx: &egui::Context, message: String) -> Phase {
        let size = error_toast_size(&message);
        ctx.send_viewport_cmd(ViewportCommand::ContentProtected(false));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(toast_position(
            self.monitor_points,
            size,
        )));
        Phase::Failed {
            message,
            last_hover: Instant::now(),
        }
    }

    /// The recording pill: dot, clock (and limit), pause/resume, stop, cancel.
    fn paint_hud(&self, ui: &mut egui::Ui, elapsed: f32, limit: Option<f32>, state: HudState) -> HudAction {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        let pill = ctx.content_rect().shrink(M);
        let painter = ui.painter().clone();
        theme::floating(&painter, p, pill, 22, p.hud);

        let cy = pill.center().y;
        let live = state == HudState::Live;

        // Recording dot: filled and breathing while live, an empty ring when paused.
        let dot = Pos2::new(pill.min.x + 16.0 + 3.5, cy);
        match state {
            HudState::Live => {
                let t = ctx.input(|i| i.time) as f32;
                let a = 0.7 + 0.3 * (t * 2.6).cos().abs();
                painter.circle_filled(dot, 3.5, REC.gamma_multiply(a));
            }
            HudState::Arming => {
                painter.circle_filled(dot, 3.5, REC.gamma_multiply(0.5));
            }
            HudState::Paused => {
                painter.circle_stroke(dot, 2.9, Stroke::new(1.5, p.text3));
            }
        }

        // Clock and limit, baseline-aligned.
        let clock_color = if state == HudState::Paused { p.text2 } else { p.text };
        let clock = painter.layout_no_wrap(theme::format_clock(elapsed), theme::mono_medium(15.0), clock_color);
        let clock_pos = Pos2::new(dot.x + 3.5 + 10.0, cy - clock.size().y / 2.0);
        let clock_w = clock.size().x;
        let clock_h = clock.size().y;
        painter.galley(clock_pos, clock, clock_color);
        if let Some(limit) = limit {
            let lim = painter.layout_no_wrap(format!("/ {}", theme::format_clock(limit)), theme::mono(12.0), p.text3);
            let at = Pos2::new(clock_pos.x + clock_w + 6.0, clock_pos.y + clock_h - lim.size().y - 1.0);
            painter.galley(at, lim, p.text3);
        }

        // Buttons from the right: cancel, stop, pause/resume; then a hairline.
        let b = 28.0;
        let close = Rect::from_center_size(Pos2::new(pill.max.x - 8.0 - b / 2.0, cy), Vec2::splat(b));
        let stop = close.translate(Vec2::new(-(b + 2.0), 0.0));
        let pause = stop.translate(Vec2::new(-(b + 2.0), 0.0));
        let sep_x = pause.min.x - 10.0;
        painter.line_segment([Pos2::new(sep_x, cy - 10.0), Pos2::new(sep_x, cy + 10.0)], Stroke::new(1.0, p.hairline));

        let pause_icon = if state == HudState::Paused { Icon::Play } else { Icon::Pause };
        let pause_r = theme::icon_button(ui, pause, "pause", pause_icon, false);
        let stop_r = theme::icon_button(ui, stop, "stop", Icon::Stop, true);
        let close_r = theme::icon_button(ui, close, "cancel", Icon::Close, false);

        if state == HudState::Arming {
            HudAction::None
        } else if stop_r.clicked() {
            HudAction::Stop
        } else if close_r.clicked() {
            HudAction::Cancel
        } else if pause_r.clicked() {
            HudAction::TogglePause
        } else {
            let _ = live;
            HudAction::None
        }
    }

    fn paint_finishing(&self, ui: &mut egui::Ui, rec: &Recording) {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        let pill = ctx.content_rect().shrink(M);
        let painter = ui.painter().clone();
        theme::floating(&painter, p, pill, 22, p.hud);
        let cy = pill.center().y;
        let t = ctx.input(|i| i.time) as f32;

        // Spinner.
        let c = Pos2::new(pill.min.x + 16.0 + 7.0, cy);
        let start = t * 5.0;
        let pts: Vec<Pos2> = (0..=24)
            .map(|i| c + Vec2::angled(start + i as f32 / 24.0 * std::f32::consts::PI * 1.4) * 6.5)
            .collect();
        painter.add(egui::Shape::line(pts, Stroke::new(1.5, p.text2)));

        let label = painter.text(
            Pos2::new(c.x + 7.0 + 10.0, cy),
            Align2::LEFT_CENTER,
            "Finalisation",
            theme::sans(13.0),
            p.text,
        );
        let done = rec.frames_out.load(Ordering::Relaxed);
        let total = rec.frames_in.load(Ordering::Relaxed).max(done);
        painter.text(
            Pos2::new(label.max.x + 10.0, cy),
            Align2::LEFT_CENTER,
            format!("{done} / {total}"),
            theme::mono(12.0),
            p.text3,
        );
        ctx.request_repaint_after(Duration::from_millis(16));
    }

    // -- 3. Result -------------------------------------------------------------

    fn done(
        &mut self,
        ui: &mut egui::Ui,
        stats: Stats,
        copied: Option<Result<(), String>>,
        mut last_hover: Instant,
    ) -> Phase {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        let card = ctx.content_rect().shrink(M);
        let painter = ui.painter().clone();
        theme::floating(&painter, p, card, 14, p.window);

        if ctx.input(|i| i.pointer.has_pointer()) {
            last_hover = Instant::now();
        }
        if last_hover.elapsed().as_secs_f32() > TOAST_LIFETIME || ctx.input(|i| i.key_pressed(Key::Escape)) {
            return Phase::Closing;
        }

        // The GIF, edge to edge at the top of the card.
        let img_h = toast_image_height(&stats);
        let img_rect = Rect::from_min_size(card.min + Vec2::splat(1.0), Vec2::new(card.width() - 2.0, img_h));
        let top_only = CornerRadius { nw: 13, ne: 13, sw: 0, se: 0 };
        painter.rect_filled(img_rect, top_only, p.control);
        let uri = format!("file://{}", stats.path.display());
        let image = egui::Image::new(uri)
            .maintain_aspect_ratio(true)
            .fit_to_exact_size(img_rect.size())
            .corner_radius(top_only)
            .sense(egui::Sense::click());
        let img_resp = ui.put(img_rect, image);
        if img_resp.clicked() {
            platform::open_path(&stats.path);
            return Phase::Closing;
        }
        if img_resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }

        // Title row with the close button.
        let x0 = card.min.x + 14.0;
        let mut y = img_rect.max.y + 12.0;
        let title = match &copied {
            Some(Ok(())) => "Copié dans le presse-papiers",
            Some(Err(_)) => "Enregistré, copie impossible",
            None => "GIF enregistré",
        };
        painter.text(Pos2::new(x0, y + 12.0), Align2::LEFT_CENTER, title, theme::medium(13.0), p.text);
        let close = Rect::from_center_size(Pos2::new(card.max.x - 14.0 - 12.0, y + 12.0), Vec2::splat(24.0));
        if theme::icon_button(ui, close, "close", Icon::Close, false).clicked() {
            return Phase::Closing;
        }
        y += 24.0 + 2.0;
        let meta = format!(
            "{} × {} · {:.1} s · {}",
            stats.width,
            stats.height,
            stats.duration.as_secs_f32(),
            theme::format_bytes(stats.bytes),
        )
        .replace('.', ",");
        painter.text(Pos2::new(x0, y), Align2::LEFT_TOP, meta, theme::mono(12.0), p.text2);
        y += 16.0 + 10.0;

        // Actions.
        let mut action = None;
        let need_copy = copied.as_ref().is_none_or(|r| r.is_err());
        let row = Rect::from_min_max(Pos2::new(x0, y), Pos2::new(card.max.x - 14.0, y + 28.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if need_copy {
                    if theme::button(ui, "Copier", Kind::Secondary).clicked() {
                        action = Some(2);
                    }
                    if theme::button(ui, "Ouvrir", Kind::Ghost).clicked() {
                        action = Some(0);
                    }
                    if theme::button(ui, "Dossier", Kind::Ghost).clicked() {
                        action = Some(1);
                    }
                } else {
                    if theme::button(ui, "Ouvrir", Kind::Secondary).clicked() {
                        action = Some(0);
                    }
                    if theme::button(ui, "Afficher dans le dossier", Kind::Ghost).clicked() {
                        action = Some(1);
                    }
                }
            });
        });
        let mut copied = copied;
        match action {
            Some(0) => {
                platform::open_path(&stats.path);
                return Phase::Closing;
            }
            Some(1) => {
                platform::reveal_path(&stats.path);
                return Phase::Closing;
            }
            Some(2) => copied = Some(clipboard::copy_file(&stats.path)),
            _ => {}
        }

        ctx.request_repaint_after(Duration::from_millis(100));
        Phase::Done {
            stats,
            copied,
            last_hover,
        }
    }

    fn failed(&mut self, ui: &mut egui::Ui, message: String, mut last_hover: Instant) -> Phase {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        let card = ctx.content_rect().shrink(M);
        let painter = ui.painter().clone();
        theme::floating(&painter, p, card, 14, p.window);
        if ctx.input(|i| i.pointer.has_pointer()) {
            last_hover = Instant::now();
        }
        if last_hover.elapsed().as_secs_f32() > 15.0 || ctx.input(|i| i.key_pressed(Key::Escape)) {
            return Phase::Closing;
        }

        let x0 = card.min.x + 14.0;
        let y = card.min.y + 12.0;
        painter.text(Pos2::new(x0, y + 12.0), Align2::LEFT_CENTER, "L'enregistrement a échoué", theme::medium(13.0), p.text);
        let close = Rect::from_center_size(Pos2::new(card.max.x - 14.0 - 12.0, y + 12.0), Vec2::splat(24.0));
        if theme::icon_button(ui, close, "close", Icon::Close, false).clicked() {
            return Phase::Closing;
        }
        let body = painter.layout(message.clone(), theme::sans(13.0), p.text2, TOAST_W - 28.0);
        let body_h = body.size().y;
        painter.galley(Pos2::new(x0, y + 26.0), body, p.text2);

        let permission = cfg!(target_os = "macos") && message.contains("Réglages Système");
        let row = Rect::from_min_size(Pos2::new(x0, y + 26.0 + body_h + 10.0), Vec2::new(TOAST_W - 28.0, 28.0));
        let mut close_now = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
            ui.horizontal(|ui| {
                if permission {
                    if theme::button(ui, "Ouvrir les réglages", Kind::Secondary).clicked() {
                        platform::open_path(std::path::Path::new(
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
                        ));
                        close_now = true;
                    }
                } else if theme::button(ui, "Fermer", Kind::Secondary).clicked() {
                    close_now = true;
                }
            });
        });
        if close_now {
            return Phase::Closing;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        Phase::Failed {
            message,
            last_hover,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudState {
    /// Window is moving out of the way; buttons are inert.
    Arming,
    Live,
    Paused,
}

#[derive(PartialEq, Eq)]
enum HudAction {
    None,
    TogglePause,
    Stop,
    Cancel,
}

fn toast_image_height(stats: &Stats) -> f32 {
    let w = TOAST_W - 2.0;
    (w * stats.height as f32 / stats.width.max(1) as f32).clamp(120.0, 220.0)
}

/// Window size of the result toast (card + shadow margin).
fn toast_size(stats: &Stats) -> Vec2 {
    let card_h = 1.0 + toast_image_height(stats) + 12.0 + 24.0 + 2.0 + 16.0 + 10.0 + 28.0 + 14.0;
    Vec2::new(TOAST_W, card_h) + Vec2::splat(2.0 * M)
}

/// Window size of the error toast. The message wraps at ~44 characters per
/// line in 13 pt Geist on a 292 pt measure.
fn error_toast_size(message: &str) -> Vec2 {
    let lines = message
        .split('\n')
        .map(|l| (l.chars().count() as f32 / 44.0).ceil().max(1.0))
        .sum::<f32>();
    let card_h = 12.0 + 26.0 + lines * 18.0 + 10.0 + 28.0 + 14.0;
    Vec2::new(TOAST_W, card_h) + Vec2::splat(2.0 * M)
}

/// Off-screen renders of every capture surface, for visual review:
/// `GIFY_PREVIEW_DIR=/tmp/gify cargo test previews -- --ignored`
#[cfg(test)]
mod previews {
    use super::*;
    use crate::config::Appearance;
    use egui_kittest::Harness;

    fn out(name: &str, img: image::RgbaImage) {
        let dir = PathBuf::from(std::env::var("GIFY_PREVIEW_DIR").unwrap_or_else(|_| "target/previews".into()));
        std::fs::create_dir_all(&dir).unwrap();
        img.save(dir.join(format!("{name}.png"))).unwrap();
    }

    /// A quiet grey mock of a chat window, standing in for the user's screen.
    pub(crate) fn mock_screen(w: u32, h: u32) -> image::RgbaImage {
        let mut img = image::RgbaImage::from_pixel(w, h, image::Rgba([92, 92, 92, 255]));
        let mut fill = |x0: u32, y0: u32, ww: u32, hh: u32, v: u8| {
            for y in y0..(y0 + hh).min(h) {
                for x in x0..(x0 + ww).min(w) {
                    img.put_pixel(x, y, image::Rgba([v, v, v, 255]));
                }
            }
        };
        fill(0, 0, w, 26, 56);
        fill(110, 70, w - 220, h - 130, 48);
        fill(110, 70, 72, h - 130, 33);
        fill(182, 70, 240, h - 130, 41);
        for (i, ww) in [320u32, 520, 400, 260, 560, 360].iter().enumerate() {
            let y = 140 + i as u32 * 66;
            fill(450, y, 36, 36, 77);
            fill(502, y + 2, 120, 10, 97);
            fill(502, y + 20, *ww, 10, 72);
        }
        fill(610, 250, 420, 240, 69);
        img
    }

    fn app(appearance: Appearance) -> CaptureApp {
        let config = Config { appearance, ..Config::default() };
        CaptureApp {
            config,
            geo: MonitorGeo { index: 0, x: 0.0, y: 0.0, w: 1440.0, h: 900.0, unit: 1.0 },
            screen: None,
            phase: Phase::Closing,
            external_stop: Arc::default(),
            monitor_points: Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0)),
            first_frame: false,
        }
    }

    fn harness<'a>(size: Vec2, appearance: Appearance, mut f: impl FnMut(&mut egui::Ui) + 'a) -> Harness<'a> {
        let mut installed = false;
        Harness::builder()
            .with_size(size)
            .with_pixels_per_point(2.0)
            .wgpu()
            .build_ui(move |ui| {
                if !installed {
                    theme::install(ui.ctx(), appearance);
                    egui_extras::install_image_loaders(ui.ctx());
                    installed = true;
                    // Fonts apply from the next frame.
                    return;
                }
                f(ui)
            })
    }

    fn sample_gif() -> PathBuf {
        let path = std::env::temp_dir().join("gify-preview.gif");
        let img = image::imageops::resize(&mock_screen(1440, 900), 640, 400, image::imageops::FilterType::Triangle);
        img.save(&path).unwrap();
        path
    }

    #[test]
    #[ignore]
    fn previews() {
        for (tag, appearance) in [("dark", Appearance::Dark), ("light", Appearance::Light)] {
            // HUD: live, paused, finishing.
            for (name, state) in [("hud-live", HudState::Live), ("hud-paused", HudState::Paused)] {
                let a = app(appearance);
                let mut h = harness(hud_size(true), appearance, |ui| {
                    a.paint_hud(ui, 4.2, Some(10.0), state);
                });
                h.run_steps(4);
                out(&format!("{name}-{tag}"), h.render().unwrap());
            }
            let a = app(appearance);
            let mut h = harness(hud_size(false), appearance, |ui| {
                a.paint_hud(ui, 72.0, None, HudState::Live);
            });
            h.run_steps(4);
            out(&format!("hud-manual-{tag}"), h.render().unwrap());

            // Result toast.
            let stats = Stats {
                path: sample_gif(),
                width: 640,
                height: 400,
                frames: 84,
                duration: Duration::from_millis(4200),
                bytes: 612 * 1024,
            };
            let mut a = app(appearance);
            let st = stats.clone();
            let mut h = harness(toast_size(&stats), appearance, move |ui| {
                let _ = a.done(ui, st.clone(), Some(Ok(())), Instant::now());
            });
            h.run_steps(10);
            out(&format!("toast-{tag}"), h.render().unwrap());

            // Error toast.
            let msg = "gify n'a pas accès à l'écran. Autorisez-le dans Réglages Système, Confidentialité et sécurité, Enregistrement de l'écran.".to_string();
            let mut a = app(appearance);
            let m = msg.clone();
            let mut h = harness(error_toast_size(&msg), appearance, move |ui| {
                let _ = a.failed(ui, m.clone(), Instant::now());
            });
            h.run_steps(4);
            out(&format!("toast-error-{tag}"), h.render().unwrap());
        }

        // Selection overlay on a mock screen, mid-drag.
        let mut a = app(Appearance::Dark);
        let mut tex_set = false;
        let mut h = harness(Vec2::new(1440.0, 900.0), Appearance::Dark, move |ui| {
            if !tex_set {
                let img = mock_screen(1440, 900);
                let color = egui::ColorImage::from_rgba_unmultiplied([1440, 900], img.as_raw());
                let tex = ui.ctx().load_texture("screen", color, egui::TextureOptions::LINEAR);
                a.screen = Some((tex, [1440, 900]));
                tex_set = true;
            }
            let _ = a.select(ui, Some(Pos2::new(520.0, 200.0)));
        });
        h.hover_at(Pos2::new(1160.0, 600.0));
        h.run_steps(4);
        out("overlay-selection", h.render().unwrap());
    }
}
