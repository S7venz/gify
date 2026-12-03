// Procedural artwork for the app icon and tray icon.
// Shared between the binary and build.rs through `include!`, so it must stay
// dependency free.

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IconStyle {
    /// App icon: near-black tile, light grey ring, recording-red core.
    App,
    /// Tray icon for task bars: light grey ring, red core, no tile.
    Tray,
    /// macOS menu bar template: black ring and core, alpha only.
    Template,
}

#[allow(dead_code)]
pub fn render_icon(size: u32, style: IconStyle) -> Vec<u8> {
    let s = size as f32;
    let c = s / 2.0;
    let mut out = vec![0u8; (size * size * 4) as usize];

    let (tile, ring_r, ring_w, core_r) = match style {
        IconStyle::App => (true, s * 0.25, s * 0.045, s * 0.095),
        IconStyle::Tray | IconStyle::Template => (false, s * 0.36, s * 0.10, s * 0.15),
    };
    let tile_half = s * 0.41;
    let tile_radius = s * 0.19;

    let ivory = [245.0, 245.0, 244.0];
    let red = [201.0, 72.0, 63.0];
    let ink = [20.0, 20.0, 21.0];

    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5 - c;
            let py = y as f32 + 0.5 - c;
            let d = (px * px + py * py).sqrt();

            // Coverage helpers (1px anti-aliasing).
            let cov = |dist: f32| (0.5 - dist).clamp(0.0, 1.0);

            let mut rgb = [0.0f32; 3];
            let mut a = 0.0f32;

            let mut over = |col: [f32; 3], alpha: f32| {
                if alpha <= 0.0 {
                    return;
                }
                let na = alpha + a * (1.0 - alpha);
                for i in 0..3 {
                    rgb[i] = (col[i] * alpha + rgb[i] * a * (1.0 - alpha)) / na.max(1e-6);
                }
                a = na;
            };

            if tile {
                // Rounded square signed distance.
                let qx = px.abs() - (tile_half - tile_radius);
                let qy = py.abs() - (tile_half - tile_radius);
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
                let inside = qx.max(qy).min(0.0);
                let sd = outside + inside - tile_radius;
                over(ink, cov(sd));
                // Hairline highlight on the tile edge.
                let edge = cov((sd + s * 0.008).abs() - s * 0.004) * 0.18;
                over(ivory, edge);
            }

            let ring_sd = (d - ring_r).abs() - ring_w / 2.0;
            let core_sd = d - core_r;

            match style {
                IconStyle::Template => {
                    over([0.0; 3], cov(ring_sd));
                    over([0.0; 3], cov(core_sd));
                }
                _ => {
                    over(ivory, cov(ring_sd));
                    over(red, cov(core_sd));
                }
            }

            let i = ((y * size + x) * 4) as usize;
            out[i] = rgb[0].round() as u8;
            out[i + 1] = rgb[1].round() as u8;
            out[i + 2] = rgb[2].round() as u8;
            out[i + 3] = (a * 255.0).round() as u8;
        }
    }
    out
}
