//! Mouse clicks and keyboard shortcuts, drawn into the recorded frames.
//!
//! A small thread polls the mouse and keyboard at 120 Hz and keeps what
//! happened recently; the capture thread then paints it onto each frame
//! before encoding. Plain typing is never shown, only shortcuts (a key held
//! with Ctrl, Alt or Cmd) and special keys such as Enter or Escape, so a
//! password typed during a recording does not end up in the file.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, VariableFont};
use device_query::{DeviceQuery, DeviceState, Keycode};

const CLICK_LIFE: Duration = Duration::from_millis(450);
const KEYS_LIFE: Duration = Duration::from_millis(1200);

#[derive(Default)]
struct Marks {
    /// Click positions in monitor units, global.
    clicks: Vec<(f32, f32, Instant)>,
    keys: Option<(String, Instant)>,
}

pub struct Annotator {
    marks: Arc<Mutex<Marks>>,
    stop: Arc<AtomicBool>,
    /// Top-left of the recorded region, global monitor units.
    origin: (f32, f32),
    region_w: f32,
    font: Option<FontVec>,
}

impl Drop for Annotator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn key_name(k: Keycode) -> Option<&'static str> {
    use Keycode::*;
    Some(match k {
        Enter | NumpadEnter => "Entrée",
        Escape => "Échap",
        Tab => "Tab",
        Backspace => "Effacer",
        Delete => "Suppr",
        Space => "Espace",
        Left => "Gauche",
        Right => "Droite",
        Up => "Haut",
        Down => "Bas",
        Home => "Début",
        End => "Fin",
        PageUp => "Page haut",
        PageDown => "Page bas",
        _ => return None,
    })
}

fn is_modifier(k: Keycode) -> bool {
    use Keycode::*;
    matches!(
        k,
        LControl | RControl | LShift | RShift | LAlt | RAlt | LOption | ROption | LMeta | RMeta | Command | RCommand
    )
}

/// "Cmd + Maj + 4", "Ctrl + C", "Entrée". None for plain typing.
fn describe(keys: &[Keycode]) -> Option<String> {
    use Keycode::*;
    let has = |a: &[Keycode]| keys.iter().any(|k| a.contains(k));
    let ctrl = has(&[LControl, RControl]);
    let alt = has(&[LAlt, RAlt, LOption, ROption]);
    let meta = has(&[LMeta, RMeta, Command, RCommand]);
    let shift = has(&[LShift, RShift]);
    let main: Vec<Keycode> = keys.iter().copied().filter(|k| !is_modifier(*k)).collect();
    let main = *main.first()?;
    let special = key_name(main);
    if !(ctrl || alt || meta) && special.is_none() && !is_function_key(main) {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mac = cfg!(target_os = "macos");
    if ctrl {
        parts.push("Ctrl".into());
    }
    if alt {
        parts.push(if mac { "Option" } else { "Alt" }.into());
    }
    if meta {
        parts.push(if mac { "Cmd" } else { "Win" }.into());
    }
    if shift {
        parts.push("Maj".into());
    }
    parts.push(match special {
        Some(s) => s.to_string(),
        None => {
            let s = format!("{main:?}");
            s.strip_prefix("Key").map(str::to_string).unwrap_or(s)
        }
    });
    Some(parts.join(" + "))
}

fn is_function_key(k: Keycode) -> bool {
    let s = format!("{k:?}");
    s.starts_with('F') && s.len() <= 3 && s[1..].chars().all(|c| c.is_ascii_digit())
}

impl Annotator {
    /// `origin` and `region_w` in global monitor units. Returns None when the
    /// OS refuses access to input state (macOS asks for Accessibility).
    pub fn start(origin: (f32, f32), region_w: f32, clicks: bool, keys: bool) -> Option<Self> {
        if !clicks && !keys {
            return None;
        }
        let marks = Arc::new(Mutex::new(Marks::default()));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let marks = marks.clone();
            let stop = stop.clone();
            thread::Builder::new()
                .name("gify-input".into())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    let Some(state) = DeviceState::checked_new() else { return };
                    #[cfg(not(target_os = "macos"))]
                    let state = DeviceState::new();
                    let mut was_down = false;
                    let mut last_keys: Vec<Keycode> = Vec::new();
                    while !stop.load(Ordering::Acquire) {
                        if clicks {
                            let m = state.get_mouse();
                            let down = m.button_pressed.iter().skip(1).any(|b| *b);
                            if down && !was_down {
                                let mut g = marks.lock().unwrap();
                                g.clicks.retain(|c| c.2.elapsed() < CLICK_LIFE);
                                g.clicks.push((m.coords.0 as f32, m.coords.1 as f32, Instant::now()));
                            }
                            was_down = down;
                        }
                        if keys {
                            let k = state.get_keys();
                            if k != last_keys {
                                if let Some(text) = describe(&k) {
                                    marks.lock().unwrap().keys = Some((text, Instant::now()));
                                }
                                last_keys = k;
                            }
                        }
                        thread::sleep(Duration::from_millis(8));
                    }
                })
                .ok()?;
        }
        let font = FontVec::try_from_vec(crate::theme::GEIST.to_vec()).ok().map(|mut f| {
            f.set_variation(b"wght", 500.0);
            f
        });
        Some(Self {
            marks,
            stop,
            origin,
            region_w,
            font,
        })
    }

    /// Paint recent clicks and the last shortcut onto an RGBA frame.
    pub fn draw(&self, rgba: &mut [u8], w: u32, h: u32) {
        let (clicks, keys) = {
            let g = self.marks.lock().unwrap();
            (
                g.clicks.iter().filter(|c| c.2.elapsed() < CLICK_LIFE).copied().collect::<Vec<_>>(),
                g.keys.clone().filter(|k| k.1.elapsed() < KEYS_LIFE),
            )
        };
        let k = w as f32 / self.region_w.max(1.0);
        for (x, y, at) in clicks {
            let t = at.elapsed().as_secs_f32() / CLICK_LIFE.as_secs_f32();
            let cx = (x - self.origin.0) * k;
            let cy = (y - self.origin.1) * k;
            let r = (18.0 * k.max(1.0)) * (0.55 + 0.45 * t);
            ring(rgba, w, h, cx, cy, r, 2.5 * k.max(1.0), 1.0 - t);
        }
        if let (Some((text, at)), Some(font)) = (keys, &self.font) {
            let fade = 1.0 - (at.elapsed().as_secs_f32() / KEYS_LIFE.as_secs_f32()).powi(4);
            pill(rgba, w, h, font, &text, fade);
        }
    }
}

fn blend(rgba: &mut [u8], w: u32, x: i32, y: i32, color: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x as u32 >= w || a <= 0.0 {
        return;
    }
    let i = ((y as u32 * w + x as u32) * 4) as usize;
    if i + 3 >= rgba.len() {
        return;
    }
    let a = a.clamp(0.0, 1.0);
    for c in 0..3 {
        rgba[i + c] = (rgba[i + c] as f32 * (1.0 - a) + color[c] as f32 * a).round() as u8;
    }
}

/// White ring with a soft dark edge, anti-aliased.
fn ring(rgba: &mut [u8], w: u32, h: u32, cx: f32, cy: f32, r: f32, stroke: f32, alpha: f32) {
    let outer = r + stroke + 1.5;
    let (x0, x1) = ((cx - outer).floor() as i32, (cx + outer).ceil() as i32);
    let (y0, y1) = ((cy - outer).floor() as i32, (cy + outer).ceil() as i32);
    for y in y0.max(0)..=y1.min(h as i32 - 1) {
        for x in x0.max(0)..=x1.min(w as i32 - 1) {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let dist = (d - r).abs() - stroke / 2.0;
            let shadow = (1.0 - (dist - 0.5).max(0.0) / 1.5).clamp(0.0, 1.0) * 0.45;
            blend(rgba, w, x, y, [0, 0, 0], shadow * alpha);
            let core = (0.5 - dist).clamp(0.0, 1.0);
            blend(rgba, w, x, y, [255, 255, 255], core * alpha);
        }
    }
}

/// Dark rounded pill with white text, centred near the bottom.
fn pill(rgba: &mut [u8], w: u32, h: u32, font: &FontVec, text: &str, alpha: f32) {
    let ph = (h as f32 * 0.07).clamp(28.0, 64.0);
    let size = ph * 0.46;
    let scaled = font.as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut prev = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            width += scaled.kern(p, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }
    let pw = width + ph * 0.9;
    if pw > w as f32 - 8.0 {
        return;
    }
    let px0 = (w as f32 - pw) / 2.0;
    let py0 = h as f32 - ph - (h as f32 * 0.06).max(8.0);
    let rad = ph / 2.0;
    // Background.
    for y in py0.floor() as i32..(py0 + ph).ceil() as i32 {
        for x in px0.floor() as i32..(px0 + pw).ceil() as i32 {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let qx = (fx - (px0 + pw / 2.0)).abs() - (pw / 2.0 - rad);
            let qy = (fy - (py0 + ph / 2.0)).abs() - (ph / 2.0 - rad);
            let sd = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad;
            let cov = (0.5 - sd).clamp(0.0, 1.0);
            if y >= 0 && (y as u32) < h {
                blend(rgba, w, x, y, [11, 11, 12], cov * 0.82 * alpha);
            }
        }
    }
    // Text.
    let mut x = px0 + (pw - width) / 2.0;
    let baseline = py0 + ph / 2.0 + (scaled.ascent() + scaled.descent()) / 2.0;
    let mut prev = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            x += scaled.kern(p, id);
        }
        let glyph = id.with_scale_and_position(PxScale::from(size), ab_glyph::point(x, baseline));
        if let Some(outline) = font.outline_glyph(glyph) {
            let b = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                let (xx, yy) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if yy >= 0 && (yy as u32) < h {
                    blend(rgba, w, xx, yy, [245, 245, 244], cov * alpha);
                }
            });
        }
        x += scaled.h_advance(id);
        prev = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Keycode::*;

    #[test]
    fn only_shortcuts_are_described() {
        assert_eq!(describe(&[A]), None);
        assert_eq!(describe(&[LShift, A]), None);
        assert_eq!(describe(&[Enter]).as_deref(), Some("Entrée"));
        let c = describe(&[LControl, C]).unwrap();
        assert!(c.ends_with("C") && c.starts_with("Ctrl"), "{c}");
        assert!(describe(&[F5]).is_some());
    }

    #[test]
    fn draws_without_panicking_near_edges() {
        let (w, h) = (200u32, 120u32);
        let mut img = vec![128u8; (w * h * 4) as usize];
        ring(&mut img, w, h, 2.0, 2.0, 18.0, 2.5, 1.0);
        ring(&mut img, w, h, 199.0, 119.0, 18.0, 2.5, 1.0);
        let font = FontVec::try_from_vec(crate::theme::GEIST.to_vec()).unwrap();
        pill(&mut img, w, h, &font, "Cmd + C", 1.0);
        assert!(img.chunks_exact(4).any(|p| p[0] > 200));
    }
}
