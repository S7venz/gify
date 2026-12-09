//! The capture process: one window that turns into, in order, the region
//! selector, the recording HUD and the result toast.

use std::{
    io::BufRead,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Key, Pos2, Rect, Sense, Stroke, StrokeKind,
    Vec2, ViewportBuilder, ViewportCommand, ViewportId,
};
use xcap::{Monitor, Window};

use crate::{
    clipboard,
    config::{Config, Format, LastRegion, StopMode},
    encode::{self, Edit},
    platform,
    recorder::{Options, Recording, Region, Stats},
    theme::{self, Icon, Kind, REC},
};

/// Transparent margin around floating surfaces so their shadow fits inside
/// the window.
const M: f32 = 12.0;
const HUD_H: f32 = 44.0;
const TOAST_W: f32 = 320.0;
/// Seconds the result toast stays without being hovered, fade included.
const TOAST_LIFETIME: f32 = 15.0;
/// Length of the fade-out at the end of the toast's life.
const TOAST_FADE: f32 = 0.6;
/// Time given to the window to leave the selected area before frames are taken.
const ARM_DELAY: Duration = Duration::from_millis(160);
/// Height of the trim bar in the result toast, spacing included.
const TRIM_H: f32 = 34.0;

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
    fn of(m: &Monitor, index: usize) -> Self {
        let scale = m.scale_factor().unwrap_or(1.0).max(0.5);
        Self {
            index,
            x: m.x().unwrap_or(0) as f32,
            y: m.y().unwrap_or(0) as f32,
            w: m.width().unwrap_or(1280) as f32,
            h: m.height().unwrap_or(800) as f32,
            unit: if cfg!(target_os = "macos") { 1.0 } else { scale },
        }
    }

    fn fallback() -> Self {
        Self {
            index: 0,
            x: 0.0,
            y: 0.0,
            w: 1280.0,
            h: 800.0,
            unit: 1.0,
        }
    }

    fn rect_points(&self) -> Rect {
        Rect::from_min_size(
            Pos2::new(self.x / self.unit, self.y / self.unit),
            Vec2::new(self.w / self.unit, self.h / self.unit),
        )
    }
}

/// Visible windows on a monitor, front to back, in points relative to the
/// monitor's top-left corner. Used to record a window with a single click.
fn window_rects(geo: &MonitorGeo) -> Vec<Rect> {
    const SYSTEM: &[&str] = &[
        "Dock",
        "Window Server",
        "Control Center",
        "Centre de contrôle",
        "Notification Center",
        "Centre de notifications",
        "SystemUIServer",
        "Spotlight",
        "WindowManager",
        "gify",
    ];
    let me = std::process::id();
    let mon = Rect::from_min_size(Pos2::ZERO, Vec2::new(geo.w / geo.unit, geo.h / geo.unit));
    Window::all()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| {
            if w.is_minimized().unwrap_or(true) || w.pid().ok()? == me {
                return None;
            }
            if SYSTEM.contains(&w.app_name().unwrap_or_default().as_str()) {
                return None;
            }
            let (x, y) = (w.x().ok()? as f32, w.y().ok()? as f32);
            let (ww, hh) = (w.width().ok()? as f32, w.height().ok()? as f32);
            let r = Rect::from_min_size(
                Pos2::new((x - geo.x) / geo.unit, (y - geo.y) / geo.unit),
                Vec2::new(ww / geo.unit, hh / geo.unit),
            )
            .intersect(mon);
            (r.width() >= 60.0 && r.height() >= 40.0).then_some(r)
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Handle {
    Move,
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl Handle {
    fn cursor(self) -> CursorIcon {
        match self {
            Handle::Move => CursorIcon::Grab,
            Handle::N | Handle::S => CursorIcon::ResizeVertical,
            Handle::E | Handle::W => CursorIcon::ResizeHorizontal,
            Handle::NE | Handle::SW => CursorIcon::ResizeNeSw,
            Handle::NW | Handle::SE => CursorIcon::ResizeNwSe,
        }
    }
}

#[derive(Clone, Copy)]
struct Drag {
    handle: Handle,
    origin: Pos2,
    start: Rect,
}

/// Background work on a finished file (trim, shrink).
struct Job {
    handle: JoinHandle<Result<Stats, String>>,
    progress: Arc<AtomicUsize>,
    label: String,
}

impl Job {
    fn spawn(label: String, work: impl FnOnce(Arc<AtomicUsize>) -> Result<Stats, String> + Send + 'static) -> Self {
        let progress = Arc::new(AtomicUsize::new(0));
        let p = progress.clone();
        Self {
            handle: std::thread::spawn(move || work(p)),
            progress,
            label,
        }
    }
}

struct DoneState {
    stats: Stats,
    copied: Option<Result<(), String>>,
    last_hover: Instant,
    /// Kept part, as fractions of the duration.
    trim: (f32, f32),
    job: Option<Job>,
    error: Option<String>,
    poster: Option<egui::TextureHandle>,
}

enum Phase {
    Select {
        start: Option<Pos2>,
    },
    Adjust {
        sel: Rect,
        drag: Option<Drag>,
    },
    Arming {
        region: Region,
        area: Rect,
        /// When the window reached the HUD size (or when it was asked to).
        since: Instant,
        /// False while the window is still at its previous (full screen) size:
        /// nothing is drawn until then, so the HUD never flashes in large.
        sized: bool,
    },
    Recording {
        rec: Recording,
        area: Rect,
    },
    Finishing {
        rec: Recording,
    },
    Shrinking {
        job: Job,
    },
    Done(Box<DoneState>),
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
    windows: Vec<Rect>,
    phase: Phase,
    external_stop: Arc<AtomicBool>,
    monitor_points: Rect,
    first_frame: bool,
    last_monitor_poll: Instant,
}

fn screen_error(e: impl std::fmt::Display) -> String {
    if cfg!(target_os = "macos") {
        "gify n'a pas accès à l'écran. Autorisez-le dans Réglages Système, Confidentialité et sécurité, Enregistrement de l'écran.".to_string()
    } else {
        format!("Capture d'écran impossible : {e}")
    }
}

/// `repeat`: record the previous region again, without selecting.
pub fn run(repeat: bool) -> eframe::Result<()> {
    platform::init_dpi_awareness();
    let config = Config::load();
    let monitors = Monitor::all().unwrap_or_default();

    // Repeat: the saved region, if it still fits on that monitor.
    let last = repeat.then(LastRegion::load).flatten().filter(|r| {
        monitors.get(r.monitor).is_some_and(|m| {
            r.x + r.width <= m.width().unwrap_or(0) && r.y + r.height <= m.height().unwrap_or(0)
        })
    });

    let index = last.map(|r| r.monitor).unwrap_or_else(|| platform::monitor_under_cursor(&monitors));
    let monitor = monitors.get(index);
    let geo = monitor.map(|m| MonitorGeo::of(m, index)).unwrap_or_else(MonitorGeo::fallback);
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

    let mut shot = None;
    let mut windows = Vec::new();
    let initial_phase = if let Some(r) = last {
        let area = Rect::from_min_size(
            mon.min + Vec2::new(r.x as f32 / geo.unit, r.y as f32 / geo.unit),
            Vec2::new(r.width as f32 / geo.unit, r.height as f32 / geo.unit),
        );
        let size = hud_size(config.stop_mode == StopMode::Auto);
        viewport = viewport.with_position(hud_position(area, mon, size)).with_inner_size(size);
        Phase::Arming {
            region: Region {
                monitor: r.monitor,
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            },
            area,
            since: Instant::now(),
            sized: true,
        }
    } else {
        // Freeze the screen and list windows before any window of ours exists.
        match monitor.ok_or_else(|| "Aucun écran détecté".to_string()).and_then(|m| m.capture_image().map_err(|e| e.to_string())) {
            Ok(img) => {
                shot = Some(img);
                windows = window_rects(&geo);
                viewport = viewport.with_position(mon.min).with_inner_size(mon.size());
                if !cfg!(target_os = "macos") {
                    viewport = viewport.with_monitor(geo.index);
                }
                Phase::Select { start: None }
            }
            Err(e) => {
                let message = screen_error(e);
                let size = error_toast_size(&message);
                viewport = viewport.with_position(toast_position(mon, size)).with_inner_size(size);
                Phase::Failed {
                    message,
                    last_hover: Instant::now(),
                }
            }
        }
    };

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
            let screen = shot.map(|img| load_screen(&cc.egui_ctx, &img));
            Ok(Box::new(CaptureApp {
                config,
                geo,
                screen,
                windows,
                phase: initial_phase,
                external_stop,
                monitor_points: mon,
                first_frame: true,
                last_monitor_poll: Instant::now(),
            }))
        }),
    )
}

fn load_screen(ctx: &egui::Context, img: &image::RgbaImage) -> (egui::TextureHandle, [usize; 2]) {
    let size = [img.width() as usize, img.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    (ctx.load_texture("screen", color, egui::TextureOptions::LINEAR), size)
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

/// Centred under `area`, or above it / inside it when there is no room.
fn pill_position(area: Rect, bounds: Rect, pill: Vec2) -> Pos2 {
    let gap = 14.0;
    let mut y = area.max.y + gap;
    if y + pill.y > bounds.max.y - 8.0 {
        y = area.min.y - gap - pill.y;
    }
    if y < bounds.min.y + 8.0 {
        y = area.max.y - pill.y - 28.0;
    }
    let x = (area.center().x - pill.x / 2.0).clamp(bounds.min.x + 8.0, bounds.max.x - pill.x - 8.0);
    Pos2::new(x, y)
}

/// HUD window position. The window itself is excluded from the capture.
fn hud_position(area: Rect, mon: Rect, size: Vec2) -> Pos2 {
    pill_position(area, mon, size - Vec2::splat(2.0 * M)) - Vec2::splat(M)
}

fn output_path(config: &Config) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let dir = &config.save_dir;
    let ext = config.format.ext();
    let mut path = dir.join(format!("gify_{stamp}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("gify_{stamp}_{n}.{ext}"));
        n += 1;
    }
    path
}

fn limit_label(bytes: u64) -> String {
    format!("Réduction sous {} Mo", bytes / 1_000_000)
}

impl eframe::App for CaptureApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.first_frame {
            self.first_frame = false;
            match self.phase {
                Phase::Select { .. } => platform::raise_overlay(frame),
                Phase::Arming { .. } => ctx.send_viewport_cmd(ViewportCommand::ContentProtected(true)),
                _ => {}
            }
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }

        let phase = std::mem::replace(&mut self.phase, Phase::Closing);
        self.phase = match phase {
            Phase::Select { start } => self.select(ui, start),
            Phase::Adjust { sel, drag } => self.adjust(ui, sel, drag),
            Phase::Arming { region, area, since, sized } => self.arming(ui, region, area, since, sized),
            Phase::Recording { rec, area } => self.recording(ui, rec, area),
            Phase::Finishing { rec } => self.finishing(ui, rec),
            Phase::Shrinking { job } => self.shrinking(ui, job),
            Phase::Done(state) => self.done(ui, *state),
            Phase::Failed { message, last_hover } => self.failed(ui, message, last_hover),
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

    /// Points in the overlay for a rect in monitor-local points.
    fn to_overlay(&self, r: Rect, full: Rect) -> Rect {
        let k = full.width() / (self.geo.w / self.geo.unit);
        Rect::from_min_size(full.min + r.min.to_vec2() * k, r.size() * k)
    }

    /// The overlay follows the mouse to another screen while nothing is selected.
    fn follow_cursor(&mut self, ctx: &egui::Context) {
        if self.last_monitor_poll.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_monitor_poll = Instant::now();
        let monitors = Monitor::all().unwrap_or_default();
        let index = platform::monitor_under_cursor(&monitors);
        if index == self.geo.index {
            return;
        }
        let Some(m) = monitors.get(index) else { return };
        let Ok(img) = m.capture_image() else { return };
        self.geo = MonitorGeo::of(m, index);
        self.windows = window_rects(&self.geo);
        self.screen = Some(load_screen(ctx, &img));
        let mon = self.geo.rect_points();
        self.monitor_points = mon;
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(mon.min));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(mon.size()));
    }

    fn paint_screen(&self, painter: &egui::Painter, full: Rect) {
        if let Some((tex, _)) = &self.screen {
            painter.image(tex.id(), full, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        }
    }

    fn dim_around(painter: &egui::Painter, full: Rect, sel: Rect) {
        let dim = Color32::from_black_alpha(128);
        for r in [
            Rect::from_min_max(full.min, Pos2::new(full.max.x, sel.min.y)),
            Rect::from_min_max(Pos2::new(full.min.x, sel.max.y), full.max),
            Rect::from_min_max(Pos2::new(full.min.x, sel.min.y), Pos2::new(sel.min.x, sel.max.y)),
            Rect::from_min_max(Pos2::new(sel.max.x, sel.min.y), Pos2::new(full.max.x, sel.max.y)),
        ] {
            if r.is_positive() {
                painter.rect_filled(r, 0, dim);
            }
        }
    }

    fn select(&mut self, ui: &mut egui::Ui, mut start: Option<Pos2>) -> Phase {
        let ctx = ui.ctx().clone();
        let full = ctx.content_rect();
        let painter = ui.painter().clone();

        if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
            if outer.width() > 100.0 {
                self.monitor_points = outer;
            }
        }

        let (pos, pressed, released, cancel, enter) = ctx.input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.key_pressed(Key::Escape) || i.pointer.secondary_pressed(),
                i.key_pressed(Key::Enter),
            )
        });
        if cancel || self.external_stop.swap(false, Ordering::AcqRel) {
            return Phase::Closing;
        }
        if start.is_none() {
            self.follow_cursor(&ctx);
        }
        ctx.set_cursor_icon(CursorIcon::Crosshair);

        if pressed {
            start = pos;
        }
        let selection = match (start, pos) {
            (Some(a), Some(b)) => Some(Rect::from_two_pos(a, b).intersect(full)),
            _ => None,
        };
        let dragging = selection.is_some_and(|s| s.width() >= 6.0 && s.height() >= 6.0);
        let hovered = if dragging {
            None
        } else {
            pos.and_then(|p| self.windows.iter().map(|w| self.to_overlay(*w, full)).find(|w| w.contains(p)))
        };

        self.paint_screen(&painter, full);
        if let (true, Some(sel)) = (dragging, selection) {
            Self::dim_around(&painter, full, sel);
            self.paint_selection(&painter, sel, full);
        } else if let Some(win) = hovered {
            Self::dim_around(&painter, full, win);
            painter.rect_stroke(win, 0, Stroke::new(2.0, Color32::WHITE), StrokeKind::Inside);
            self.paint_size(&painter, win, full);
            self.paint_hint(&painter, full);
        } else {
            painter.rect_filled(full, 0, Color32::from_black_alpha(128));
            if let Some(p) = pos {
                let guide = Stroke::new(1.0, Color32::from_white_alpha(56));
                painter.line_segment([Pos2::new(full.min.x, p.y), Pos2::new(full.max.x, p.y)], guide);
                painter.line_segment([Pos2::new(p.x, full.min.y), Pos2::new(p.x, full.max.y)], guide);
            }
            self.paint_hint(&painter, full);
        }

        let chosen = if enter && start.is_none() {
            Some(full)
        } else if released && start.is_some() {
            Some(match (dragging, selection, hovered) {
                (true, Some(sel), _) => sel,
                (_, _, Some(win)) => win,
                _ => full,
            })
        } else {
            None
        };
        if let Some(sel) = chosen {
            if self.config.confirm_region {
                return Phase::Adjust { sel, drag: None };
            }
            return self.arm(&ctx, sel, full);
        }

        ctx.request_repaint_after(Duration::from_millis(200));
        Phase::Select { start }
    }

    /// Pill at the top of the screen: what each gesture does.
    fn paint_hint(&self, painter: &egui::Painter, full: Rect) {
        let p = theme::palette(painter.ctx());
        let parts = [("Glisser", "une zone"), ("Clic", "une fenêtre"), ("Entrée", "plein écran"), ("Échap", "annuler")];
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
            let (kw, vw) = (k.size().x, v.size().x);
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
        self.paint_size(painter, sel, full);
    }

    /// Size in real pixels, above the top-left corner.
    fn paint_size(&self, painter: &egui::Painter, sel: Rect, full: Rect) {
        let white = Color32::WHITE;
        let px = self
            .screen
            .as_ref()
            .map(|(_, s)| (s[0] as f32 / full.width(), s[1] as f32 / full.height()))
            .unwrap_or((1.0, 1.0));
        let label = format!("{} × {}", (sel.width() * px.0).round() as u32, (sel.height() * px.1).round() as u32);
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

    // -- 1b. Optional adjustment ----------------------------------------------

    fn hit(sel: Rect, p: Pos2) -> Option<Handle> {
        let r = 10.0;
        let near = |a: f32, b: f32| (a - b).abs() <= r;
        let (l, rt, t, b) = (near(p.x, sel.min.x), near(p.x, sel.max.x), near(p.y, sel.min.y), near(p.y, sel.max.y));
        let in_x = p.x > sel.min.x - r && p.x < sel.max.x + r;
        let in_y = p.y > sel.min.y - r && p.y < sel.max.y + r;
        Some(match (l, rt, t, b) {
            (true, _, true, _) => Handle::NW,
            (_, true, true, _) => Handle::NE,
            (true, _, _, true) => Handle::SW,
            (_, true, _, true) => Handle::SE,
            (true, _, _, _) if in_y => Handle::W,
            (_, true, _, _) if in_y => Handle::E,
            (_, _, true, _) if in_x => Handle::N,
            (_, _, _, true) if in_x => Handle::S,
            _ if sel.contains(p) => Handle::Move,
            _ => return None,
        })
    }

    fn apply_drag(d: Drag, p: Pos2, full: Rect) -> Rect {
        let delta = p - d.origin;
        let s = d.start;
        let (mut min, mut max) = (s.min, s.max);
        match d.handle {
            Handle::Move => {
                let moved = s.translate(delta);
                let dx = (full.min.x - moved.min.x).max(0.0) + (full.max.x - moved.max.x).min(0.0);
                let dy = (full.min.y - moved.min.y).max(0.0) + (full.max.y - moved.max.y).min(0.0);
                return moved.translate(Vec2::new(dx, dy));
            }
            Handle::N => min.y += delta.y,
            Handle::S => max.y += delta.y,
            Handle::W => min.x += delta.x,
            Handle::E => max.x += delta.x,
            Handle::NW => min += delta,
            Handle::SE => max += delta,
            Handle::NE => {
                max.x += delta.x;
                min.y += delta.y;
            }
            Handle::SW => {
                min.x += delta.x;
                max.y += delta.y;
            }
        }
        let r = Rect::from_two_pos(min, max).intersect(full);
        if r.width() < 16.0 || r.height() < 16.0 { s } else { r }
    }

    fn adjust(&mut self, ui: &mut egui::Ui, mut sel: Rect, mut drag: Option<Drag>) -> Phase {
        let ctx = ui.ctx().clone();
        let full = ctx.content_rect();
        let painter = ui.painter().clone();
        let p = theme::palette(&ctx);

        let (pos, pressed, down, esc, enter) = ctx.input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::Enter) || i.key_pressed(Key::Space),
            )
        });
        if esc || self.external_stop.swap(false, Ordering::AcqRel) {
            return Phase::Closing;
        }

        // Start button under the selection.
        let label = painter.layout_no_wrap("Enregistrer".into(), theme::medium(13.0), p.text);
        let key = painter.layout_no_wrap("Entrée".into(), theme::sans(13.0), p.text3);
        let pill_size = Vec2::new(14.0 + 7.0 + 8.0 + label.size().x + 10.0 + key.size().x + 14.0, 36.0);
        let pill = Rect::from_min_size(pill_position(sel, full, pill_size), pill_size);
        let start_r = ui.interact(pill, ui.id().with("start"), Sense::click());

        if let Some(p) = pos {
            if pressed && !pill.contains(p) {
                drag = Self::hit(sel, p).map(|handle| Drag { handle, origin: p, start: sel });
            }
            if let Some(d) = drag {
                sel = Self::apply_drag(d, p, full);
                ctx.set_cursor_icon(if d.handle == Handle::Move { CursorIcon::Grabbing } else { d.handle.cursor() });
            } else if pill.contains(p) {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            } else if let Some(h) = Self::hit(sel, p) {
                ctx.set_cursor_icon(h.cursor());
            }
        }
        if !down {
            drag = None;
        }

        self.paint_screen(&painter, full);
        Self::dim_around(&painter, full, sel);
        painter.rect_stroke(sel, 0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Outside);
        let mid = sel.center();
        for c in [
            sel.left_top(),
            sel.right_top(),
            sel.left_bottom(),
            sel.right_bottom(),
            Pos2::new(mid.x, sel.min.y),
            Pos2::new(mid.x, sel.max.y),
            Pos2::new(sel.min.x, mid.y),
            Pos2::new(sel.max.x, mid.y),
        ] {
            let r = Rect::from_center_size(c, Vec2::splat(8.0));
            painter.rect(r, CornerRadius::same(2), Color32::WHITE, Stroke::new(1.0, Color32::from_black_alpha(140)), StrokeKind::Outside);
        }
        self.paint_size(&painter, sel, full);

        theme::floating(&painter, p, pill, 18, if start_r.hovered() { p.control } else { p.hud });
        let mut x = pill.min.x + 14.0;
        painter.circle_filled(Pos2::new(x + 3.5, pill.center().y), 3.5, REC);
        x += 7.0 + 8.0;
        let lw = label.size().x;
        painter.galley(Pos2::new(x, pill.center().y - label.size().y / 2.0), label, p.text);
        x += lw + 10.0;
        painter.galley(Pos2::new(x, pill.center().y - key.size().y / 2.0), key, p.text3);

        if enter || start_r.clicked() {
            return self.arm(&ctx, sel, full);
        }
        Phase::Adjust { sel, drag }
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
        LastRegion {
            monitor: g.index,
            x,
            y,
            width,
            height,
        }
        .save();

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
            sized: false,
        }
    }

    // -- 2. Recording ----------------------------------------------------------

    fn arming(&mut self, ui: &mut egui::Ui, region: Region, area: Rect, since: Instant, sized: bool) -> Phase {
        let ctx = ui.ctx().clone();
        if !sized {
            // Some window managers ignore resizes: give up waiting after a second.
            if settled(&ctx, hud_size(self.auto())) || since.elapsed() > Duration::from_secs(1) {
                ctx.request_repaint();
                return Phase::Arming { region, area, since: Instant::now(), sized: true };
            }
            ctx.request_repaint_after(Duration::from_millis(16));
            return Phase::Arming { region, area, since, sized };
        }
        let countdown = Duration::from_secs(self.config.countdown_secs.min(10) as u64);
        let total = ARM_DELAY + countdown;
        let left = total.saturating_sub(since.elapsed());
        let limit = self.auto().then(|| self.config.time_limit() as f32);

        let (esc, enter) = ctx.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
        let state = if countdown.is_zero() || left <= ARM_DELAY {
            HudState::Arming
        } else {
            self.show_frame(&ctx, area, true);
            HudState::Countdown((left - ARM_DELAY).as_secs_f32().ceil() as u32)
        };
        let action = self.paint_hud(ui, 0.0, limit, state);
        if esc || action == HudAction::Cancel || self.external_stop.swap(false, Ordering::AcqRel) {
            return Phase::Closing;
        }
        if !left.is_zero() && !(enter && since.elapsed() >= ARM_DELAY) {
            ctx.request_repaint_after(Duration::from_millis(16));
            return Phase::Arming { region, area, since, sized };
        }
        let c = &self.config;
        let options = Options {
            fps: c.fps.clamp(5, 50),
            max_width: c.max_width,
            downscale_hidpi: c.downscale_hidpi,
            speed: c.quality.speed(),
            dither: c.dither,
            show_cursor: c.show_cursor,
            format: c.format,
            show_clicks: c.show_clicks,
            show_keys: c.show_keys,
        };
        match Recording::start(region, options, output_path(c)) {
            Ok(rec) => Phase::Recording { rec, area },
            Err(message) => self.fail(&ctx, message),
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

        let (enter, space, esc) = ctx.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Space), i.key_pressed(Key::Escape)));

        if esc || action == HudAction::Cancel {
            rec.cancel();
            return Phase::Closing;
        }
        if space || action == HudAction::TogglePause {
            rec.set_paused(!paused);
            ctx.request_repaint();
            return Phase::Recording { rec, area };
        }
        if enter || action == HudAction::Stop || elapsed >= limit || self.external_stop.swap(false, Ordering::AcqRel) {
            rec.stop();
            ctx.request_repaint();
            return Phase::Finishing { rec };
        }

        ctx.request_repaint_after(Duration::from_millis(50));
        Phase::Recording { rec, area }
    }

    /// Dashed frame just outside the recorded area, so it never ends up in
    /// the file.
    fn show_frame(&self, ctx: &egui::Context, area: Rect, dim: bool) {
        if cfg!(target_os = "windows") {
            self.show_frame_overlay(ctx, area, dim);
        } else {
            self.show_frame_strips(ctx, area, dim);
        }
    }

    /// Windows: one transparent, click-through window around the area,
    /// excluded from capture. Thin strip windows cannot be used there:
    /// Windows enlarges any window to a minimum size (about 136 × 39 px),
    /// which made the strips spill over the recorded area.
    fn show_frame_overlay(&self, ctx: &egui::Context, area: Rect, dim: bool) {
        let pad = 10.0;
        let outer = area.expand(pad).intersect(self.monitor_points);
        let builder = ViewportBuilder::default()
            .with_title("gify")
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_has_shadow(false)
            .with_transparent(true)
            .with_active(false)
            .with_mouse_passthrough(true)
            .with_position(outer.min)
            .with_inner_size(outer.size());
        let inner = area.translate(-outer.min.to_vec2());
        let alpha = if dim { 130 } else { 230 };
        ctx.show_viewport_immediate(ViewportId::from_hash_of("frame"), builder, move |ui, _| {
            let ctx = ui.ctx().clone();
            let id = egui::Id::new("frame-protected");
            if !ctx.data(|d| d.get_temp::<bool>(id).unwrap_or(false)) {
                ctx.send_viewport_cmd(ViewportCommand::ContentProtected(true));
                ctx.data_mut(|d| d.insert_temp(id, true));
            }
            let r = inner.translate(ctx.content_rect().min.to_vec2()).expand(3.0);
            let painter = ui.painter();
            painter.rect_stroke(r, 0, Stroke::new(2.0, Color32::from_black_alpha(110)), StrokeKind::Middle);
            let pts = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
            painter.extend(egui::Shape::dashed_line(&pts, Stroke::new(2.0, Color32::from_white_alpha(alpha)), 6.0, 4.0));
        });
    }

    /// macOS and Linux: four thin click-through windows around the area.
    /// A dark underlay keeps the dashes visible on light content.
    fn show_frame_strips(&self, ctx: &egui::Context, area: Rect, dim: bool) {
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
        let dash_alpha = if dim { 130 } else { 230 };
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
        let done = rec.frames_out.load(Ordering::Relaxed);
        let total = rec.frames_in.load(Ordering::Relaxed).max(done);
        self.paint_working(ui, "Finalisation", &format!("{done} / {total}"));

        if !rec.is_finished() {
            ctx.request_repaint_after(Duration::from_millis(33));
            return Phase::Finishing { rec };
        }
        match rec.finish() {
            Ok(stats) => match self.config.size_limit() {
                Some(limit) if stats.bytes > limit => {
                    let edit = self.edit();
                    let job = Job::spawn(limit_label(limit), move |p| encode::shrink_to(stats, limit, edit, p));
                    Phase::Shrinking { job }
                }
                _ => self.present(&ctx, stats),
            },
            Err(message) => self.fail(&ctx, message),
        }
    }

    fn edit(&self) -> Edit {
        Edit::new(self.config.quality.speed(), self.config.dither, self.config.fps)
    }

    fn shrinking(&mut self, ui: &mut egui::Ui, job: Job) -> Phase {
        let ctx = ui.ctx().clone();
        let n = job.progress.load(Ordering::Relaxed);
        self.paint_working(ui, &job.label, &format!("{n}"));
        if !job.handle.is_finished() {
            ctx.request_repaint_after(Duration::from_millis(33));
            return Phase::Shrinking { job };
        }
        match job.handle.join().unwrap_or_else(|_| Err("La réduction a échoué".into())) {
            Ok(stats) => self.present(&ctx, stats),
            Err(message) => self.fail(&ctx, message),
        }
    }

    /// File ready: copy it, then show the result toast (or quit).
    fn present(&mut self, ctx: &egui::Context, stats: Stats) -> Phase {
        let copied = self.config.copy_to_clipboard.then(|| clipboard::copy_file(&stats.path));
        if !self.config.show_preview {
            return Phase::Closing;
        }
        let size = toast_size(&stats);
        ctx.send_viewport_cmd(ViewportCommand::ContentProtected(false));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(toast_position(self.monitor_points, size)));
        Phase::Done(Box::new(DoneState {
            stats,
            copied,
            last_hover: Instant::now(),
            trim: (0.0, 1.0),
            job: None,
            error: None,
            poster: None,
        }))
    }

    fn fail(&mut self, ctx: &egui::Context, message: String) -> Phase {
        let size = error_toast_size(&message);
        ctx.send_viewport_cmd(ViewportCommand::ContentProtected(false));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(toast_position(self.monitor_points, size)));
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

        // Recording dot: filled and breathing while live, an empty ring when paused.
        let dot = Pos2::new(pill.min.x + 16.0 + 3.5, cy);
        match state {
            HudState::Live => {
                let t = ctx.input(|i| i.time) as f32;
                let a = 0.7 + 0.3 * (t * 2.6).cos().abs();
                painter.circle_filled(dot, 3.5, REC.gamma_multiply(a));
            }
            HudState::Arming | HudState::Countdown(_) => {
                painter.circle_filled(dot, 3.5, REC.gamma_multiply(0.5));
            }
            HudState::Paused => {
                painter.circle_stroke(dot, 2.9, Stroke::new(1.5, p.text3));
            }
        }

        let text_x = dot.x + 3.5 + 10.0;
        if let HudState::Countdown(n) = state {
            let lead = painter.text(Pos2::new(text_x, cy), Align2::LEFT_CENTER, "Départ dans", theme::sans(13.0), p.text2);
            painter.text(Pos2::new(lead.max.x + 8.0, cy), Align2::LEFT_CENTER, n.to_string(), theme::mono_medium(15.0), p.text);
        } else {
            // Clock and limit, baseline-aligned.
            let clock_color = if state == HudState::Paused { p.text2 } else { p.text };
            let clock = painter.layout_no_wrap(theme::format_clock(elapsed), theme::mono_medium(15.0), clock_color);
            let clock_pos = Pos2::new(text_x, cy - clock.size().y / 2.0);
            let (clock_w, clock_h) = (clock.size().x, clock.size().y);
            painter.galley(clock_pos, clock, clock_color);
            if let Some(limit) = limit {
                let lim = painter.layout_no_wrap(format!("/ {}", theme::format_clock(limit)), theme::mono(12.0), p.text3);
                let at = Pos2::new(clock_pos.x + clock_w + 6.0, clock_pos.y + clock_h - lim.size().y - 1.0);
                painter.galley(at, lim, p.text3);
            }
        }

        // Buttons from the right: cancel, stop, pause/resume; then a hairline.
        let b = 28.0;
        let close = Rect::from_center_size(Pos2::new(pill.max.x - 8.0 - b / 2.0, cy), Vec2::splat(b));
        let close_r = theme::icon_button(ui, close, "cancel", Icon::Close, false);
        if let HudState::Countdown(_) = state {
            return if close_r.clicked() { HudAction::Cancel } else { HudAction::None };
        }
        let stop = close.translate(Vec2::new(-(b + 2.0), 0.0));
        let pause = stop.translate(Vec2::new(-(b + 2.0), 0.0));
        let sep_x = pause.min.x - 10.0;
        painter.line_segment([Pos2::new(sep_x, cy - 10.0), Pos2::new(sep_x, cy + 10.0)], Stroke::new(1.0, p.hairline));

        let pause_icon = if state == HudState::Paused { Icon::Play } else { Icon::Pause };
        let pause_r = theme::icon_button(ui, pause, "pause", pause_icon, false);
        let stop_r = theme::icon_button(ui, stop, "stop", Icon::Stop, true);

        if state == HudState::Arming {
            HudAction::None
        } else if stop_r.clicked() {
            HudAction::Stop
        } else if close_r.clicked() {
            HudAction::Cancel
        } else if pause_r.clicked() {
            HudAction::TogglePause
        } else {
            HudAction::None
        }
    }

    /// Pill with a spinner, a label and a counter, while the file is written.
    fn paint_working(&self, ui: &mut egui::Ui, label: &str, count: &str) {
        let ctx = ui.ctx().clone();
        let p = theme::palette(&ctx);
        let pill = ctx.content_rect().shrink(M);
        let painter = ui.painter().clone();
        theme::floating(&painter, p, pill, 22, p.hud);
        let cy = pill.center().y;
        let c = Pos2::new(pill.min.x + 16.0 + 7.0, cy);
        spinner(&painter, c, ctx.input(|i| i.time) as f32, p.text2);
        let label = painter.text(Pos2::new(c.x + 7.0 + 10.0, cy), Align2::LEFT_CENTER, label, theme::sans(13.0), p.text);
        painter.text(Pos2::new(label.max.x + 10.0, cy), Align2::LEFT_CENTER, count, theme::mono(12.0), p.text3);
        ctx.request_repaint_after(Duration::from_millis(16));
    }

    // -- 3. Result -------------------------------------------------------------

    fn done(&mut self, ui: &mut egui::Ui, mut s: DoneState) -> Phase {
        let ctx = ui.ctx().clone();
        if !settled(&ctx, toast_size(&s.stats)) && s.last_hover.elapsed() < Duration::from_millis(500) {
            ctx.request_repaint_after(Duration::from_millis(16));
            return Phase::Done(Box::new(s));
        }
        let p = theme::palette(&ctx);
        let card = ctx.content_rect().shrink(M);
        let uri = format!("file://{}", s.stats.path.display());

        // A trim or shrink finished: swap in the new file.
        if s.job.as_ref().is_some_and(|j| j.handle.is_finished()) {
            let job = s.job.take().unwrap();
            match job.handle.join().unwrap_or_else(|_| Err("Échec de la découpe".into())) {
                Ok(stats) => {
                    ctx.forget_image(&uri);
                    s.poster = None;
                    s.stats = stats;
                    s.trim = (0.0, 1.0);
                    s.error = None;
                    if self.config.copy_to_clipboard {
                        s.copied = Some(clipboard::copy_file(&s.stats.path));
                    }
                }
                Err(e) => s.error = Some(e),
            }
            s.last_hover = Instant::now();
        }
        let busy = s.job.is_some();

        if ctx.input(|i| i.pointer.has_pointer()) || busy {
            s.last_hover = Instant::now();
        }
        let idle = s.last_hover.elapsed().as_secs_f32();
        if idle > TOAST_LIFETIME || (!busy && ctx.input(|i| i.key_pressed(Key::Escape))) {
            return Phase::Closing;
        }
        // Fade out over the last moments; hovering brings it back.
        let fade = ((TOAST_LIFETIME - idle) / TOAST_FADE).clamp(0.0, 1.0);
        ui.set_opacity(fade);
        if fade < 1.0 {
            ctx.request_repaint();
        }
        let painter = ui.painter().clone();
        theme::floating(&painter, p, card, 14, p.window);

        // The capture, edge to edge at the top of the card.
        let img_h = toast_image_height(&s.stats);
        let img_rect = Rect::from_min_size(card.min + Vec2::splat(1.0), Vec2::new(card.width() - 2.0, img_h));
        let top_only = CornerRadius { nw: 13, ne: 13, sw: 0, se: 0 };
        painter.rect_filled(img_rect, top_only, p.control);
        let img_resp = if encode::Format::of(&s.stats.path) == Format::Mp4 {
            if s.poster.is_none() {
                s.poster = s.stats.poster.as_ref().map(|img| load_screen(&ctx, img).0);
            }
            match &s.poster {
                Some(tex) => ui.put(
                    img_rect,
                    egui::Image::from_texture((tex.id(), tex.size_vec2()))
                        .maintain_aspect_ratio(true)
                        .fit_to_exact_size(img_rect.size())
                        .corner_radius(top_only)
                        .sense(Sense::click()),
                ),
                None => ui.interact(img_rect, ui.id().with("img"), Sense::click()),
            }
        } else {
            ui.put(
                img_rect,
                egui::Image::new(uri)
                    .maintain_aspect_ratio(true)
                    .fit_to_exact_size(img_rect.size())
                    .corner_radius(top_only)
                    .sense(Sense::click()),
            )
        };
        if img_resp.clicked() && !busy {
            platform::open_path(&s.stats.path);
            return Phase::Closing;
        }
        if img_resp.hovered() {
            ctx.set_cursor_icon(CursorIcon::PointingHand);
        }
        if busy {
            painter.rect_filled(img_rect, top_only, Color32::from_black_alpha(110));
            spinner(&painter, img_rect.center(), ctx.input(|i| i.time) as f32, Color32::WHITE);
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        let x0 = card.min.x + 14.0;
        let mut y = img_rect.max.y + 10.0;

        // Trim bar.
        let secs = s.stats.duration.as_secs_f32();
        if has_trim(&s.stats) {
            let track = Rect::from_min_size(Pos2::new(x0, y), Vec2::new(card.width() - 28.0, 24.0));
            if !busy {
                trim_bar(ui, track, &mut s.trim);
            } else {
                trim_paint(&painter, p, track, s.trim, false, false);
            }
            y += TRIM_H + 2.0;
        } else {
            y += 2.0;
        }

        // Title row with the close button.
        let trimmed = s.trim != (0.0, 1.0);
        let title = if let Some(job) = &s.job {
            job.label.clone()
        } else {
            match &s.copied {
                Some(Ok(())) => "Copié dans le presse-papiers",
                Some(Err(_)) => "Enregistré, copie impossible",
                None => "Enregistré",
            }
            .to_string()
        };
        painter.text(Pos2::new(x0, y + 12.0), Align2::LEFT_CENTER, title, theme::medium(13.0), p.text);
        let close = Rect::from_center_size(Pos2::new(card.max.x - 14.0 - 12.0, y + 12.0), Vec2::splat(24.0));
        if !busy && theme::icon_button(ui, close, "close", Icon::Close, false).clicked() {
            return Phase::Closing;
        }
        y += 24.0 + 2.0;
        let meta = if let Some(e) = &s.error {
            e.clone()
        } else if trimmed {
            format!("Garder {:.1} → {:.1} s sur {:.1} s", s.trim.0 * secs, s.trim.1 * secs, secs).replace('.', ",")
        } else {
            format!(
                "{} × {} · {:.1} s · {}",
                s.stats.width,
                s.stats.height,
                secs,
                theme::format_bytes(s.stats.bytes)
            )
            .replace('.', ",")
        };
        painter.text(Pos2::new(x0, y), Align2::LEFT_TOP, meta, theme::mono(12.0), p.text2);
        y += 16.0 + 10.0;

        // Actions.
        let mut action = None;
        let need_copy = s.copied.as_ref().is_none_or(|r| r.is_err());
        let row = Rect::from_min_max(Pos2::new(x0, y), Pos2::new(card.max.x - 14.0, y + 28.0));
        if !busy {
            ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut b = |label: &str, kind: Kind, id: u8| {
                        if theme::button(ui, label, kind).clicked() {
                            action = Some(id);
                        }
                    };
                    if trimmed {
                        b("Couper", Kind::Secondary, 3);
                        b("Annuler", Kind::Ghost, 4);
                    } else if need_copy {
                        b("Copier", Kind::Secondary, 2);
                        b("Ouvrir", Kind::Ghost, 0);
                        b("Dossier", Kind::Ghost, 1);
                    } else {
                        b("Ouvrir", Kind::Secondary, 0);
                        b("Afficher dans le dossier", Kind::Ghost, 1);
                    }
                });
            });
        }
        match action {
            Some(0) => {
                platform::open_path(&s.stats.path);
                return Phase::Closing;
            }
            Some(1) => {
                platform::reveal_path(&s.stats.path);
                return Phase::Closing;
            }
            Some(2) => s.copied = Some(clipboard::copy_file(&s.stats.path)),
            Some(3) => {
                let mut edit = self.edit();
                edit.start = Duration::from_secs_f32(s.trim.0 * secs);
                edit.end = Some(Duration::from_secs_f32(s.trim.1 * secs));
                let path = s.stats.path.clone();
                let limit = self.config.size_limit();
                let base = self.edit();
                s.job = Some(Job::spawn("Découpe…".into(), move |progress| {
                    let stats = encode::reencode(&path, edit, progress.clone())?;
                    match limit {
                        Some(l) if stats.bytes > l => encode::shrink_to(stats, l, base, progress),
                        _ => Ok(stats),
                    }
                }));
            }
            Some(4) => s.trim = (0.0, 1.0),
            _ => {}
        }

        ctx.request_repaint_after(Duration::from_millis(100));
        Phase::Done(Box::new(s))
    }

    fn failed(&mut self, ui: &mut egui::Ui, message: String, mut last_hover: Instant) -> Phase {
        let ctx = ui.ctx().clone();
        if !settled(&ctx, error_toast_size(&message)) && last_hover.elapsed() < Duration::from_millis(500) {
            ctx.request_repaint_after(Duration::from_millis(16));
            return Phase::Failed { message, last_hover };
        }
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
        Phase::Failed { message, last_hover }
    }
}

fn spinner(painter: &egui::Painter, c: Pos2, t: f32, color: Color32) {
    let start = t * 5.0;
    let pts: Vec<Pos2> = (0..=24)
        .map(|i| c + Vec2::angled(start + i as f32 / 24.0 * std::f32::consts::PI * 1.4) * 6.5)
        .collect();
    painter.add(egui::Shape::line(pts, Stroke::new(1.5, color)));
}

/// Paints the trim track: kept range framed, the rest dimmed.
/// Quiet until touched: hairline frame and grey handles, inverse once trimmed.
fn trim_paint(painter: &egui::Painter, p: &theme::Palette, track: Rect, trim: (f32, f32), hover_a: bool, hover_b: bool) {
    let active = trim != (0.0, 1.0) || hover_a || hover_b;
    let (edge, handle, grip) = if active {
        (Stroke::new(1.5, p.inverse), p.inverse, p.text_inverse)
    } else {
        (Stroke::new(1.0, p.strong), p.control_pressed, p.text2)
    };
    painter.rect_filled(track, CornerRadius::same(6), p.control);
    let xa = egui::lerp(track.left()..=track.right(), trim.0);
    let xb = egui::lerp(track.left()..=track.right(), trim.1);
    let kept = Rect::from_min_max(Pos2::new(xa, track.top()), Pos2::new(xb, track.bottom()));
    painter.rect_filled(kept, CornerRadius::same(6), p.control_hover);
    painter.rect_stroke(kept, CornerRadius::same(6), edge, StrokeKind::Inside);
    for (x, left, hover) in [(xa, true, hover_a), (xb, false, hover_b)] {
        let w = 8.0;
        let r = if left {
            Rect::from_min_size(Pos2::new(x, track.top()), Vec2::new(w, track.height()))
        } else {
            Rect::from_min_size(Pos2::new(x - w, track.top()), Vec2::new(w, track.height()))
        };
        let radius = if left {
            CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 }
        } else {
            CornerRadius { nw: 0, sw: 0, ne: 6, se: 6 }
        };
        painter.rect_filled(r, radius, if hover { handle.gamma_multiply(0.85) } else { handle });
        let c = r.center();
        painter.line_segment([c - Vec2::new(0.0, 4.0), c + Vec2::new(0.0, 4.0)], Stroke::new(1.0, grip));
    }
}

/// Two handles over a track; `trim` holds the kept range as fractions.
fn trim_bar(ui: &mut egui::Ui, track: Rect, trim: &mut (f32, f32)) {
    let p = theme::palette(ui.ctx());
    let xa = egui::lerp(track.left()..=track.right(), trim.0);
    let xb = egui::lerp(track.left()..=track.right(), trim.1);
    let ha = Rect::from_min_max(Pos2::new(xa - 4.0, track.top()), Pos2::new(xa + 12.0, track.bottom()));
    let hb = Rect::from_min_max(Pos2::new(xb - 12.0, track.top()), Pos2::new(xb + 4.0, track.bottom()));
    let ra = ui.interact(ha, ui.id().with("trim-a"), Sense::drag());
    let rb = ui.interact(hb, ui.id().with("trim-b"), Sense::drag());
    let min_gap = 0.05;
    let frac = |x: f32| ((x - track.left()) / track.width()).clamp(0.0, 1.0);
    if let (true, Some(pos)) = (ra.dragged(), ra.interact_pointer_pos()) {
        trim.0 = frac(pos.x).min(trim.1 - min_gap).max(0.0);
    }
    if let (true, Some(pos)) = (rb.dragged(), rb.interact_pointer_pos()) {
        trim.1 = frac(pos.x).max(trim.0 + min_gap).min(1.0);
    }
    if ra.hovered() || rb.hovered() || ra.dragged() || rb.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
    }
    trim_paint(ui.painter(), p, track, *trim, ra.hovered() || ra.dragged(), rb.hovered() || rb.dragged());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudState {
    /// Window is moving out of the way; buttons are inert.
    Arming,
    /// Seconds left before recording starts.
    Countdown(u32),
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

/// True once the window has taken the size asked for it.
fn settled(ctx: &egui::Context, size: Vec2) -> bool {
    let d = ctx.content_rect().size() - size;
    d.x.abs() < 2.0 && d.y.abs() < 2.0
}

fn has_trim(stats: &Stats) -> bool {
    stats.duration >= Duration::from_millis(600) && stats.frames > 2
}

fn toast_image_height(stats: &Stats) -> f32 {
    let w = TOAST_W - 2.0;
    (w * stats.height as f32 / stats.width.max(1) as f32).clamp(120.0, 220.0)
}

/// Window size of the result toast (card + shadow margin).
fn toast_size(stats: &Stats) -> Vec2 {
    let trim = if has_trim(stats) { TRIM_H } else { 0.0 };
    let card_h = 1.0 + toast_image_height(stats) + 12.0 + trim + 24.0 + 2.0 + 16.0 + 10.0 + 28.0 + 14.0;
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
            windows: vec![Rect::from_min_size(Pos2::new(110.0, 70.0), Vec2::new(1220.0, 770.0))],
            phase: Phase::Closing,
            external_stop: Arc::default(),
            monitor_points: Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0)),
            first_frame: false,
            last_monitor_poll: Instant::now() + Duration::from_secs(3600),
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

    fn with_screen(a: &mut CaptureApp, ui: &mut egui::Ui) {
        if a.screen.is_none() {
            a.screen = Some(load_screen(ui.ctx(), &mock_screen(1440, 900)));
        }
    }

    #[test]
    #[ignore]
    fn previews() {
        for (tag, appearance) in [("dark", Appearance::Dark), ("light", Appearance::Light)] {
            for (name, state) in [
                ("hud-live", HudState::Live),
                ("hud-paused", HudState::Paused),
                ("hud-countdown", HudState::Countdown(3)),
            ] {
                let a = app(appearance);
                let mut h = harness(hud_size(true), appearance, |ui| {
                    a.paint_hud(ui, 4.2, Some(10.0), state);
                });
                h.run_steps(4);
                out(&format!("{name}-{tag}"), h.render().unwrap());
            }
            let a = app(appearance);
            let mut h = harness(hud_size(true), appearance, |ui| a.paint_working(ui, "Réduction sous 10 Mo", "42"));
            h.run_steps(4);
            out(&format!("hud-shrink-{tag}"), h.render().unwrap());

            // Result toast, untouched then with a trim selected.
            let stats = Stats {
                path: sample_gif(),
                width: 640,
                height: 400,
                frames: 84,
                duration: Duration::from_millis(4200),
                bytes: 612 * 1024,
                poster: None,
            };
            for (name, trim) in [("toast", (0.0, 1.0)), ("toast-trim", (0.18, 0.84))] {
                let mut a = app(appearance);
                let st = stats.clone();
                let mut h = harness(toast_size(&stats), appearance, move |ui| {
                    let _ = a.done(
                        ui,
                        DoneState {
                            stats: st.clone(),
                            copied: Some(Ok(())),
                            last_hover: Instant::now(),
                            trim,
                            job: None,
                            error: None,
                            poster: None,
                        },
                    );
                });
                h.run_steps(10);
                out(&format!("{name}-{tag}"), h.render().unwrap());
            }

            // Error toast.
            let msg = screen_error("");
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
        let mut h = harness(Vec2::new(1440.0, 900.0), Appearance::Dark, move |ui| {
            with_screen(&mut a, ui);
            let _ = a.select(ui, Some(Pos2::new(520.0, 200.0)));
        });
        h.hover_at(Pos2::new(1160.0, 600.0));
        h.run_steps(4);
        out("overlay-selection", h.render().unwrap());

        // Hovering a window.
        let mut a = app(Appearance::Dark);
        let mut h = harness(Vec2::new(1440.0, 900.0), Appearance::Dark, move |ui| {
            with_screen(&mut a, ui);
            let _ = a.select(ui, None);
        });
        h.hover_at(Pos2::new(700.0, 400.0));
        h.run_steps(4);
        out("overlay-window", h.render().unwrap());

        // Adjusting before recording.
        let mut a = app(Appearance::Dark);
        let mut h = harness(Vec2::new(1440.0, 900.0), Appearance::Dark, move |ui| {
            with_screen(&mut a, ui);
            let _ = a.adjust(ui, Rect::from_min_size(Pos2::new(520.0, 200.0), Vec2::new(640.0, 400.0)), None);
        });
        h.hover_at(Pos2::new(1160.0, 400.0));
        h.run_steps(4);
        out("overlay-adjust", h.render().unwrap());
    }
}
