//! Visual language: neutral greys only, one scale for both themes, hairlines
//! instead of shadows inside windows, Geist for text and Geist Mono for
//! numbers. The single colour in the product is the recording dot.
//!
//! Tokens mirror the Figma file "gify — Interface" (collection `Color`,
//! modes Dark / Light).

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Pos2,
    Rect, Response, Sense, Shadow, Stroke, StrokeKind, Theme, ThemePreference, Ui, Vec2,
    epaint::text::{FontTweak, VariationCoords},
};

use crate::config::Appearance;

const fn grey(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const G0: Color32 = grey(0xFFFFFF);
const G50: Color32 = grey(0xF5F5F4);
const G100: Color32 = grey(0xEDEDEC);
const G150: Color32 = grey(0xE3E3E2);
const G200: Color32 = grey(0xD3D3D2);
const G300: Color32 = grey(0xB0B0B0);
const G400: Color32 = grey(0x8C8C8E);
const G500: Color32 = grey(0x636366);
const G600: Color32 = grey(0x3E3E41);
const G700: Color32 = grey(0x2E2E30);
const G800: Color32 = grey(0x232325);
const G850: Color32 = grey(0x1B1B1D);
const G900: Color32 = grey(0x141415);
const G950: Color32 = grey(0x0B0B0C);

/// Recording dot. The only colour in the interface.
pub const REC: Color32 = grey(0xC9483F);

#[derive(Clone, Copy)]
pub struct Palette {
    pub window: Color32,
    pub group: Color32,
    pub control: Color32,
    pub control_hover: Color32,
    pub control_pressed: Color32,
    pub hud: Color32,
    pub inverse: Color32,
    pub segment_on: Color32,
    pub hairline: Color32,
    pub strong: Color32,
    pub focus: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub text3: Color32,
    pub text_inverse: Color32,
    pub knob: Color32,
    pub knob_on: Color32,
    pub shadow: Color32,
}

pub const DARK: Palette = Palette {
    window: G900,
    group: G850,
    control: G800,
    control_hover: G700,
    control_pressed: G600,
    hud: G950,
    inverse: G50,
    segment_on: G600,
    hairline: G700,
    strong: G600,
    focus: G300,
    text: G50,
    text2: G400,
    text3: G500,
    text_inverse: G950,
    knob: G50,
    knob_on: G950,
    shadow: Color32::from_black_alpha(110),
};

pub const LIGHT: Palette = Palette {
    window: G50,
    group: G0,
    control: G100,
    control_hover: G150,
    control_pressed: G200,
    hud: G0,
    inverse: G950,
    segment_on: G0,
    hairline: G150,
    strong: G200,
    focus: G500,
    text: G950,
    text2: G500,
    text3: G400,
    text_inverse: G50,
    knob: G0,
    knob_on: G0,
    shadow: Color32::from_black_alpha(46),
};

pub fn palette(ctx: &egui::Context) -> &'static Palette {
    if ctx.theme() == Theme::Dark { &DARK } else { &LIGHT }
}

// -- Type ----------------------------------------------------------------------

pub(crate) static GEIST: &[u8] = include_bytes!("../assets/fonts/Geist.ttf");
static GEIST_MONO: &[u8] = include_bytes!("../assets/fonts/GeistMono.ttf");

fn family(name: &str) -> FontFamily {
    FontFamily::Name(name.into())
}

/// Geist Regular.
pub fn sans(size: f32) -> FontId {
    FontId::proportional(size)
}

/// Geist Medium: labels, buttons, titles of small surfaces.
pub fn medium(size: f32) -> FontId {
    FontId::new(size, family("medium"))
}

/// Geist SemiBold: window titles.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, family("semibold"))
}

/// Geist Mono Regular: sizes, paths, counters.
pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

/// Geist Mono Medium: the recording clock.
pub fn mono_medium(size: f32) -> FontId {
    FontId::new(size, family("mono-medium"))
}

fn weighted(data: &'static [u8], weight: f32) -> Arc<FontData> {
    Arc::new(FontData::from_static(data).tweak(FontTweak {
        coords: VariationCoords::new([(b"wght", weight)]),
        ..Default::default()
    }))
}

pub fn install(ctx: &egui::Context, appearance: Appearance) {
    let mut fonts = FontDefinitions::default();
    // egui's bundled fonts stay at the end of every stack as glyph fallback
    // (arrows, ⌘ ⌥ ⇧, emoji).
    let fallback_sans = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let fallback_mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();

    // Key symbols (⌘ ⌥ ⇧ ⌃) are missing from Geist and from egui's fonts:
    // borrow them from the system on macOS.
    #[cfg(target_os = "macos")]
    let symbols = ["/System/Library/Fonts/Apple Symbols.ttf", "/System/Library/Fonts/SFNS.ttf"]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .map(|data| {
            // Apple Symbols draws ⌥ ⇧ ⌘ small next to Geist: scale them up.
            let tweak = FontTweak {
                scale: 1.3,
                y_offset_factor: -0.06,
                ..Default::default()
            };
            fonts.font_data.insert("symbols".into(), Arc::new(FontData::from_owned(data).tweak(tweak)));
            "symbols".to_string()
        });
    #[cfg(not(target_os = "macos"))]
    let symbols: Option<String> = None;
    let fallback_sans: Vec<String> = symbols.iter().cloned().chain(fallback_sans).collect();
    let fallback_mono: Vec<String> = symbols.iter().cloned().chain(fallback_mono).collect();

    for (key, data, weight) in [
        ("geist", GEIST, 400.0),
        ("geist-medium", GEIST, 500.0),
        ("geist-semibold", GEIST, 600.0),
        ("geist-mono", GEIST_MONO, 400.0),
        ("geist-mono-medium", GEIST_MONO, 500.0),
    ] {
        fonts.font_data.insert(key.into(), weighted(data, weight));
    }

    let stack = |first: &str, rest: &[String]| {
        let mut v = vec![first.to_string()];
        v.extend(rest.iter().cloned());
        v
    };
    fonts.families.insert(FontFamily::Proportional, stack("geist", &fallback_sans));
    fonts.families.insert(FontFamily::Monospace, stack("geist-mono", &fallback_mono));
    fonts.families.insert(family("medium"), stack("geist-medium", &fallback_sans));
    fonts.families.insert(family("semibold"), stack("geist-semibold", &fallback_sans));
    fonts.families.insert(family("mono-medium"), stack("geist-mono-medium", &fallback_mono));
    ctx.set_fonts(fonts);

    ctx.set_visuals_of(Theme::Dark, visuals(&DARK, true));
    ctx.set_visuals_of(Theme::Light, visuals(&LIGHT, false));
    set_appearance(ctx, appearance);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.text_styles.insert(egui::TextStyle::Body, sans(13.0));
        style.text_styles.insert(egui::TextStyle::Button, medium(13.0));
        style.text_styles.insert(egui::TextStyle::Small, sans(12.0));
        style.text_styles.insert(egui::TextStyle::Monospace, mono(12.0));
        style.interaction.selectable_labels = false;
    });
}

pub fn set_appearance(ctx: &egui::Context, appearance: Appearance) {
    ctx.set_theme(match appearance {
        Appearance::System => ThemePreference::System,
        Appearance::Dark => ThemePreference::Dark,
        Appearance::Light => ThemePreference::Light,
    });
}

fn visuals(p: &Palette, dark: bool) -> egui::Visuals {
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.window;
    v.window_fill = p.window;
    v.extreme_bg_color = p.group;
    v.faint_bg_color = p.group;
    v.override_text_color = Some(p.text);
    v.selection.bg_fill = p.control_pressed;
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.hairline);
    for (w, fill) in [
        (&mut v.widgets.inactive, p.control),
        (&mut v.widgets.hovered, p.control_hover),
        (&mut v.widgets.active, p.control_pressed),
        (&mut v.widgets.open, p.control_hover),
    ] {
        w.corner_radius = CornerRadius::same(6);
        w.fg_stroke = Stroke::new(1.0, p.text);
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::NONE;
        w.expansion = 0.0;
    }
    v
}

// -- Widgets -----------------------------------------------------------------
// Drawn by hand so they look identical on every OS, and match the Figma
// components one to one.

fn focus_ring(ui: &Ui, response: &Response, rect: Rect, radius: impl Into<CornerRadius>) {
    if response.has_focus() {
        let p = palette(ui.ctx());
        ui.painter().rect_stroke(rect, radius, Stroke::new(2.0, p.focus), StrokeKind::Outside);
    }
}

/// Switch: inverse track when on (white in dark, black in light).
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let p = palette(ui.ctx());
    let size = Vec2::new(30.0, 18.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(response.id, *on, 0.12);
    let off = if response.hovered() { p.control_pressed } else { p.control_hover };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), lerp_color(off, p.inverse, t));
    let x = egui::lerp(rect.left() + 9.0..=rect.right() - 9.0, t);
    let c = Pos2::new(x, rect.center().y);
    painter.circle_filled(c + Vec2::new(0.0, 0.6), 7.2, Color32::from_black_alpha(40));
    painter.circle_filled(c, 7.0, lerp_color(p.knob, p.knob_on, t));
    focus_ring(ui, &response, rect, CornerRadius::same(9));
    response
}

/// Segmented control. Returns true when the selection changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) -> bool {
    let p = palette(ui.ctx());
    let font = medium(13.0);
    let (pad, h, inset, gap) = (10.0, 24.0, 2.0, 2.0);
    let widths: Vec<f32> = options
        .iter()
        .map(|(_, l)| ui.fonts_mut(|f| f.layout_no_wrap(l.to_string(), font.clone(), p.text).size().x) + pad * 2.0)
        .collect();
    let total = widths.iter().sum::<f32>() + gap * (options.len() as f32 - 1.0) + inset * 2.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, h + inset * 2.0), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, CornerRadius::same(6), p.control);
    let mut changed = false;
    let mut x = rect.left() + inset;
    for (i, (opt, label)) in options.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(x, rect.top() + inset), Vec2::new(widths[i], h));
        let resp = ui.interact(r, ui.id().with(("seg", i, *label)), Sense::click());
        let selected = *value == *opt;
        if resp.clicked() && !selected {
            *value = *opt;
            changed = true;
        }
        if selected {
            painter.rect_filled(r.translate(Vec2::new(0.0, 1.0)), CornerRadius::same(5), Color32::from_black_alpha(22));
            painter.rect_filled(r, CornerRadius::same(5), p.segment_on);
        } else if resp.hovered() {
            painter.rect_filled(r, CornerRadius::same(5), p.control_hover);
        }
        painter.text(r.center(), Align2::CENTER_CENTER, *label, font.clone(), if selected { p.text } else { p.text2 });
        x += widths[i] + gap;
    }
    changed
}

/// Horizontal slider over an integer range, 140 pt wide.
pub fn slider(ui: &mut Ui, value: &mut u32, range: std::ops::RangeInclusive<u32>) -> Response {
    let p = palette(ui.ctx());
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(140.0, 16.0), Sense::click_and_drag());
    let (lo, hi) = (*range.start() as f32, *range.end() as f32);
    let knob_r = 7.0;
    let track = Rect::from_min_max(
        Pos2::new(rect.left() + knob_r, rect.center().y - 2.0),
        Pos2::new(rect.right() - knob_r, rect.center().y + 2.0),
    );
    if let Some(pos) = response.interact_pointer_pos() {
        let t = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
        let v = (lo + t * (hi - lo)).round() as u32;
        if v != *value {
            *value = v;
            response.mark_changed();
        }
    }
    if response.has_focus() {
        let (l, r) = ui.input(|i| (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight)));
        if l && *value > *range.start() {
            *value -= 1;
            response.mark_changed();
        }
        if r && *value < *range.end() {
            *value += 1;
            response.mark_changed();
        }
    }
    let t = ((*value as f32 - lo) / (hi - lo).max(1.0)).clamp(0.0, 1.0);
    let x = egui::lerp(track.left()..=track.right(), t);
    let painter = ui.painter();
    painter.rect_filled(track.expand2(Vec2::new(knob_r, 0.0)), CornerRadius::same(2), p.control_hover);
    painter.rect_filled(
        Rect::from_min_max(Pos2::new(track.left() - knob_r, track.top()), Pos2::new(x, track.bottom())),
        CornerRadius::same(2),
        p.inverse,
    );
    let c = Pos2::new(x, rect.center().y);
    painter.circle_filled(c + Vec2::new(0.0, 1.0), 7.3, Color32::from_black_alpha(50));
    painter.circle(c, 7.0, p.knob, Stroke::new(1.0, p.strong));
    focus_ring(ui, &response, Rect::from_center_size(c, Vec2::splat(14.0)), CornerRadius::same(7));
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Control fill.
    Secondary,
    /// No fill until hovered.
    Ghost,
}

/// Text button, 28 pt high.
pub fn button(ui: &mut Ui, label: &str, kind: Kind) -> Response {
    let p = palette(ui.ctx());
    let font = medium(13.0);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(label.to_string(), font, p.text));
    let size = Vec2::new(galley.size().x + 24.0, 28.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let (hover, down) = (response.hovered(), response.is_pointer_button_down_on());
    let (fill, text) = match kind {
        Kind::Secondary => (
            if down { p.control_pressed } else if hover { p.control_hover } else { p.control },
            p.text,
        ),
        Kind::Ghost => (
            if down { p.control_hover } else if hover { p.control } else { Color32::TRANSPARENT },
            p.text,
        ),
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), fill);
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    focus_ring(ui, &response, rect, CornerRadius::same(6));
    if hover {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Grouped list of rows on a raised surface with a hairline border.
pub fn group<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui.ctx());
    egui::Frame::new()
        .fill(p.group)
        .stroke(Stroke::new(1.0, p.hairline))
        .corner_radius(CornerRadius::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            add(ui)
        })
        .inner
}

/// Hairline between two rows of a group.
pub fn divider(ui: &mut Ui) {
    let p = palette(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0, p.hairline);
}

/// One line of a group: label (and optional description) on the left, a
/// control on the right, both centred vertically. 44 pt minimum height.
pub fn row<R>(ui: &mut Ui, label: &str, desc: Option<&str>, trailing: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui.ctx());
    let label_g = ui.fonts_mut(|f| f.layout_no_wrap(label.to_string(), sans(13.0), p.text));
    let desc_g = desc.map(|d| ui.fonts_mut(|f| f.layout_no_wrap(d.to_string(), sans(12.0), p.text2)));
    let text_h = label_g.size().y + desc_g.as_ref().map_or(0.0, |g| 1.0 + g.size().y);
    let inner_h = text_h.max(28.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), inner_h + 16.0), Sense::hover());
    let inner = rect.shrink2(Vec2::new(14.0, 8.0));

    let mut y = inner.center().y - text_h / 2.0;
    let label_h = label_g.size().y;
    ui.painter().galley(Pos2::new(inner.min.x, y), label_g, p.text);
    y += label_h + 1.0;
    if let Some(g) = desc_g {
        ui.painter().galley(Pos2::new(inner.min.x, y), g, p.text2);
    }

    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 8.0;
    trailing(&mut child)
}

/// Caption under a group.
pub fn footnote(ui: &mut Ui, text: &str) {
    let p = palette(ui.ctx());
    ui.add_space(8.0);
    egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 0)).show(ui, |ui| {
        ui.label(egui::RichText::new(text).font(sans(12.0)).color(p.text3));
    });
}

// -- Icons (16 pt grid) ------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Pause,
    Play,
    Stop,
    Close,
}

pub fn paint_icon(painter: &egui::Painter, center: Pos2, icon: Icon, color: Color32) {
    let o = center - Vec2::splat(8.0);
    match icon {
        Icon::Pause => {
            for x in [4.5, 8.5] {
                let r = Rect::from_min_size(o + Vec2::new(x, 3.0), Vec2::new(3.0, 10.0));
                painter.rect_filled(r, CornerRadius::same(1), color);
            }
        }
        Icon::Play => {
            let pts = vec![o + Vec2::new(5.0, 3.5), o + Vec2::new(12.5, 8.0), o + Vec2::new(5.0, 12.5)];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::new(1.0, color)));
        }
        Icon::Stop => {
            let r = Rect::from_min_size(o + Vec2::new(3.5, 3.5), Vec2::splat(9.0));
            painter.rect_filled(r, CornerRadius::same(2), color);
        }
        Icon::Close => {
            let s = Stroke::new(1.5, color);
            painter.line_segment([o + Vec2::new(4.5, 4.5), o + Vec2::new(11.5, 11.5)], s);
            painter.line_segment([o + Vec2::new(11.5, 4.5), o + Vec2::new(4.5, 11.5)], s);
        }
    }
}

/// Round 28 pt icon button. `solid` = inverse fill for the one primary action.
pub fn icon_button(ui: &mut Ui, rect: Rect, id: &str, icon: Icon, solid: bool) -> Response {
    let p = palette(ui.ctx());
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    let (hover, down) = (response.hovered(), response.is_pointer_button_down_on());
    let painter = ui.painter();
    let r = rect.width() / 2.0;
    if solid {
        let a = if down { 0.8 } else if hover { 0.9 } else { 1.0 };
        painter.circle_filled(rect.center(), r, p.inverse.gamma_multiply(a));
    } else if down {
        painter.circle_filled(rect.center(), r, p.control_pressed);
    } else if hover {
        painter.circle_filled(rect.center(), r, p.control_hover);
    }
    paint_icon(painter, rect.center(), icon, if solid { p.text_inverse } else { p.text });
    if hover {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Floating surface (HUD pill, toast card): soft shadow, fill, hairline.
pub fn floating(painter: &egui::Painter, p: &Palette, rect: Rect, radius: u8, fill: Color32) {
    let shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: p.shadow,
    };
    painter.add(shadow.as_shape(rect, CornerRadius::same(radius)));
    painter.rect(rect, CornerRadius::same(radius), fill, Stroke::new(1.0, p.hairline), StrokeKind::Inside);
}

pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

pub fn format_bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1024.0 * 1024.0 {
        format!("{:.1} Mo", n / (1024.0 * 1024.0)).replace('.', ",")
    } else {
        format!("{:.0} Ko", (n / 1024.0).max(1.0))
    }
}

/// `0:04`, `1:23`, `12:05`.
pub fn format_clock(secs: f32) -> String {
    let s = secs.max(0.0) as u32;
    format!("{}:{:02}", s / 60, s % 60)
}
