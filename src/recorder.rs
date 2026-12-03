//! Screen capture + streaming GIF encoder.
//!
//! Two threads cooperate:
//! - the capture thread pulls frames from the OS (ScreenCaptureKit on macOS,
//!   DXGI duplication on Windows, polling elsewhere) and pushes them into a
//!   bounded channel;
//! - the encoder thread drains that channel in batches, downsizes frames in
//!   parallel, keeps only the rectangle that changed since the previous frame,
//!   merges identical frames into longer delays, quantises in parallel and
//!   writes the GIF as it goes.
//!
//! Most of the work is therefore done while recording, so the GIF is ready a
//! moment after the stop.

use std::{
    fs::{self, File},
    io::BufWriter,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use image::{RgbaImage, imageops::FilterType};
use rayon::prelude::*;
use xcap::Monitor;

#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub monitor: usize,
    /// Monitor units (points on macOS, pixels elsewhere).
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub fps: u32,
    pub max_width: u32,
    pub downscale_hidpi: bool,
    pub speed: i32,
    pub show_cursor: bool,
}

#[derive(Debug, Clone)]
pub struct Stats {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    #[allow(dead_code)]
    pub frames: usize,
    pub duration: Duration,
    pub bytes: u64,
}

struct RawFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
    at: Duration,
}

enum Msg {
    Frame(RawFrame),
    End(Duration),
}

/// Recording time: wall time since the start minus every paused stretch.
/// Frame timestamps come from here, so a pause leaves no gap in the GIF.
struct Clock {
    started: Instant,
    /// (total paused time so far, start of the current pause)
    pauses: Mutex<(Duration, Option<Instant>)>,
}

impl Clock {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            pauses: Mutex::new((Duration::ZERO, None)),
        }
    }

    fn now(&self) -> Duration {
        // While paused, time stands still at the moment the pause began.
        let p = self.pauses.lock().unwrap();
        let end = p.1.unwrap_or_else(Instant::now);
        end.duration_since(self.started).saturating_sub(p.0)
    }

    fn is_paused(&self) -> bool {
        self.pauses.lock().unwrap().1.is_some()
    }

    fn set_paused(&self, paused: bool) {
        let mut p = self.pauses.lock().unwrap();
        match (paused, p.1) {
            (true, None) => p.1 = Some(Instant::now()),
            (false, Some(since)) => {
                p.0 += since.elapsed();
                p.1 = None;
            }
            _ => {}
        }
    }
}

pub struct Recording {
    clock: Arc<Clock>,
    stop: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    stopped_at_us: Arc<AtomicU64>,
    pub frames_in: Arc<AtomicUsize>,
    pub frames_out: Arc<AtomicUsize>,
    capture: Option<JoinHandle<()>>,
    encoder: Option<JoinHandle<Result<Stats, String>>>,
}

impl Recording {
    pub fn start(region: Region, opts: Options, path: PathBuf) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("Dossier inaccessible : {e}"))?;
        }

        let (tx, rx) = bounded::<Msg>(48);
        let clock = Arc::new(Clock::new());
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped_at_us = Arc::new(AtomicU64::new(u64::MAX));
        let frames_in = Arc::new(AtomicUsize::new(0));
        let frames_out = Arc::new(AtomicUsize::new(0));

        let capture = {
            let stop = stop.clone();
            let stopped_at_us = stopped_at_us.clone();
            let frames_in = frames_in.clone();
            let clock = clock.clone();
            thread::Builder::new()
                .name("gify-capture".into())
                .spawn(move || {
                    capture_loop(region, opts, &tx, &stop, &clock, &frames_in);
                    let us = stopped_at_us.load(Ordering::Acquire);
                    let end = if us == u64::MAX {
                        clock.now()
                    } else {
                        Duration::from_micros(us)
                    };
                    let _ = tx.send(Msg::End(end));
                })
                .map_err(|e| e.to_string())?
        };

        let encoder = {
            let cancel = cancel.clone();
            let frames_out = frames_out.clone();
            thread::Builder::new()
                .name("gify-encoder".into())
                .spawn(move || encode_loop(rx, &path, region, opts, &cancel, &frames_out))
                .map_err(|e| e.to_string())?
        };

        Ok(Self {
            clock,
            stop,
            cancel,
            stopped_at_us,
            frames_in,
            frames_out,
            capture: Some(capture),
            encoder: Some(encoder),
        })
    }

    pub fn elapsed(&self) -> Duration {
        let us = self.stopped_at_us.load(Ordering::Acquire);
        if us == u64::MAX {
            self.clock.now()
        } else {
            Duration::from_micros(us)
        }
    }

    pub fn is_paused(&self) -> bool {
        self.clock.is_paused()
    }

    /// Frames are dropped while paused and the clock stands still.
    pub fn set_paused(&self, paused: bool) {
        self.clock.set_paused(paused);
    }

    pub fn stop(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            let us = self.clock.now().as_micros() as u64;
            self.stopped_at_us.store(us, Ordering::Release);
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        self.stop();
    }

    pub fn is_finished(&self) -> bool {
        self.encoder.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Blocks until the GIF is written. Call once `is_finished()` is true to
    /// avoid blocking the UI.
    pub fn finish(&mut self) -> Result<Stats, String> {
        if let Some(h) = self.capture.take() {
            let _ = h.join();
        }
        match self.encoder.take() {
            Some(h) => h.join().unwrap_or_else(|_| Err("L'encodeur a planté".into())),
            None => Err("Enregistrement déjà terminé".into()),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

fn push(tx: &Sender<Msg>, frame: RawFrame, frames_in: &AtomicUsize) {
    // Never block the capture thread: if the encoder is behind, drop the frame
    // (the previous one is simply held a little longer in the GIF).
    match tx.try_send(Msg::Frame(frame)) {
        Ok(()) => {
            frames_in.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

fn capture_loop(
    region: Region,
    opts: Options,
    tx: &Sender<Msg>,
    stop: &AtomicBool,
    clock: &Clock,
    frames_in: &AtomicUsize,
) {
    let Some(monitor) = Monitor::all().ok().and_then(|m| m.into_iter().nth(region.monitor)) else {
        return;
    };

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        if stream_capture(&monitor, region, opts, tx, stop, clock, frames_in) {
            return;
        }
    }

    poll_capture(&monitor, region, opts, tx, stop, clock, frames_in);
}

/// GPU-backed capture through xcap's recorder. Returns false if the backend
/// could not start, so the caller can fall back to polling.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn stream_capture(
    monitor: &Monitor,
    region: Region,
    opts: Options,
    tx: &Sender<Msg>,
    stop: &AtomicBool,
    clock: &Clock,
    frames_in: &AtomicUsize,
) -> bool {
    use std::sync::mpsc::RecvTimeoutError;
    use xcap::{CaptureRegion, OutputSize, VideoRecorderOptions};

    let options = VideoRecorderOptions::default()
        .fps(opts.fps)
        .region(CaptureRegion {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
        })
        .captures_cursor(opts.show_cursor)
        .excludes_own_windows(true)
        .output_size(if opts.downscale_hidpi {
            OutputSize::Logical
        } else {
            OutputSize::Native
        });

    let Ok((recorder, frames)) = monitor.video_recorder_with_options(options) else {
        return false;
    };
    if recorder.start().is_err() {
        return false;
    }

    let min_gap = Duration::from_secs_f64(0.85 / opts.fps.max(1) as f64);
    let mut last: Option<Duration> = None;
    while !stop.load(Ordering::Acquire) {
        match frames.recv_timeout(Duration::from_millis(30)) {
            Ok(frame) => {
                if clock.is_paused() {
                    continue;
                }
                let at = clock.now();
                if last.is_some_and(|l| at.saturating_sub(l) < min_gap) {
                    continue;
                }
                last = Some(at);
                push(
                    tx,
                    RawFrame {
                        width: frame.width,
                        height: frame.height,
                        data: frame.raw,
                        at,
                    },
                    frames_in,
                );
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = recorder.stop();
    true
}

fn poll_capture(
    monitor: &Monitor,
    region: Region,
    opts: Options,
    tx: &Sender<Msg>,
    stop: &AtomicBool,
    clock: &Clock,
    frames_in: &AtomicUsize,
) {
    let interval = Duration::from_secs_f64(1.0 / opts.fps.max(1) as f64);
    let mut next = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if clock.is_paused() {
            thread::sleep(Duration::from_millis(20));
            next = Instant::now();
            continue;
        }
        let at = clock.now();
        if let Ok(img) = monitor.capture_region(region.x, region.y, region.width, region.height) {
            let (width, height) = img.dimensions();
            push(
                tx,
                RawFrame {
                    width,
                    height,
                    data: img.into_raw(),
                    at,
                },
                frames_in,
            );
        }
        next += interval;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

/// A frame waiting for its delay (known only once the next change arrives).
struct Pending {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    pixels: Vec<u8>,
    at: Duration,
}

struct Ready {
    pending: Pending,
    delay: u16,
}

fn centis(d: Duration) -> i64 {
    (d.as_millis() as i64 + 5) / 10
}

fn target_size(first: &RawFrame, region: Region, opts: Options) -> (u32, u32) {
    let mut w = first.width;
    if opts.downscale_hidpi {
        // Region units are logical on macOS. On other platforms they are
        // physical pixels, so divide by the monitor's scale factor.
        let unit_scale = if cfg!(target_os = "macos") {
            1.0
        } else {
            Monitor::all()
                .ok()
                .and_then(|m| m.into_iter().nth(region.monitor))
                .and_then(|m| m.scale_factor().ok())
                .unwrap_or(1.0)
                .max(1.0)
        };
        let logical = (region.width as f32 / unit_scale).round() as u32;
        w = w.min(logical.max(1));
    }
    if opts.max_width > 0 {
        w = w.min(opts.max_width);
    }
    w = w.clamp(1, u16::MAX as u32);
    let h = ((first.height as f64 * w as f64 / first.width as f64).round() as u32)
        .clamp(1, u16::MAX as u32);
    (w, h)
}

fn scale(frame: RawFrame, w: u32, h: u32) -> (Vec<u8>, Duration) {
    if frame.width == w && frame.height == h {
        return (frame.data, frame.at);
    }
    match RgbaImage::from_raw(frame.width, frame.height, frame.data) {
        Some(img) => {
            let filter = if frame.width >= w * 2 {
                FilterType::Triangle
            } else {
                FilterType::CatmullRom
            };
            (image::imageops::resize(&img, w, h, filter).into_raw(), frame.at)
        }
        None => (vec![0; (w * h * 4) as usize], frame.at),
    }
}

/// Bounding box of the pixels that differ between two frames.
fn changed_rect(prev: &[u8], cur: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let stride = (w * 4) as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for y in 0..h {
        let r = y as usize * stride;
        let a = &prev[r..r + stride];
        let b = &cur[r..r + stride];
        if a == b {
            continue;
        }
        let first = a
            .chunks_exact(4)
            .zip(b.chunks_exact(4))
            .position(|(p, q)| p != q)
            .unwrap_or(0) as u32;
        let last = (w - 1)
            - a.chunks_exact(4)
                .rev()
                .zip(b.chunks_exact(4).rev())
                .position(|(p, q)| p != q)
                .unwrap_or(0) as u32;
        y0 = y0.min(y);
        y1 = y;
        x0 = x0.min(first);
        x1 = x1.max(last);
    }
    (y0 != u32::MAX).then(|| (x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

fn crop(src: &[u8], w: u32, x: u32, y: u32, cw: u32, ch: u32) -> Vec<u8> {
    let stride = (w * 4) as usize;
    let mut out = Vec::with_capacity((cw * ch * 4) as usize);
    for row in y..y + ch {
        let start = row as usize * stride + x as usize * 4;
        out.extend_from_slice(&src[start..start + cw as usize * 4]);
    }
    out
}

fn flush(
    encoder: &mut gif::Encoder<BufWriter<File>>,
    ready: &mut Vec<Ready>,
    speed: i32,
    frames_out: &AtomicUsize,
) -> Result<(), String> {
    if ready.is_empty() {
        return Ok(());
    }
    let frames: Vec<gif::Frame<'static>> = ready
        .par_drain(..)
        .map(|mut r| {
            let p = &mut r.pending;
            let mut f = gif::Frame::from_rgba_speed(p.w, p.h, &mut p.pixels, speed);
            f.left = p.x;
            f.top = p.y;
            f.delay = r.delay;
            f.dispose = gif::DisposalMethod::Keep;
            f
        })
        .collect();
    for f in &frames {
        encoder.write_frame(f).map_err(|e| e.to_string())?;
        frames_out.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

fn encode_loop(
    rx: Receiver<Msg>,
    path: &Path,
    region: Region,
    opts: Options,
    cancel: &AtomicBool,
    frames_out: &AtomicUsize,
) -> Result<Stats, String> {
    let tmp = path.with_extension("gif.part");
    let result = encode_inner(&rx, &tmp, region, opts, cancel, frames_out);
    match result {
        Ok(mut stats) => {
            fs::rename(&tmp, path).map_err(|e| e.to_string())?;
            stats.path = path.to_path_buf();
            stats.bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            Ok(stats)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn encode_inner(
    rx: &Receiver<Msg>,
    tmp: &Path,
    region: Region,
    opts: Options,
    cancel: &AtomicBool,
    frames_out: &AtomicUsize,
) -> Result<Stats, String> {
    let batch = rayon::current_num_threads().clamp(2, 16);
    let mut size: Option<(u32, u32)> = None;
    let mut encoder: Option<gif::Encoder<BufWriter<File>>> = None;
    let mut canvas: Vec<u8> = Vec::new();
    let mut pending: Option<Pending> = None;
    let mut ready: Vec<Ready> = Vec::new();
    let mut t0: Option<Duration> = None;
    let mut frames = 0usize;
    let mut end: Option<Duration> = None;

    while end.is_none() {
        let Ok(first) = rx.recv() else { break };
        let mut msgs = vec![first];
        while msgs.len() < batch {
            match rx.try_recv() {
                Ok(m) => msgs.push(m),
                Err(_) => break,
            }
        }
        if cancel.load(Ordering::Acquire) {
            return Err("Annulé".into());
        }

        let mut raw = Vec::with_capacity(msgs.len());
        for m in msgs {
            match m {
                Msg::Frame(f) => raw.push(f),
                Msg::End(t) => end = Some(t),
            }
        }
        if raw.is_empty() {
            continue;
        }

        let (w, h) = *size.get_or_insert_with(|| target_size(&raw[0], region, opts));
        if encoder.is_none() {
            let file = File::create(tmp).map_err(|e| e.to_string())?;
            let mut enc = gif::Encoder::new(BufWriter::with_capacity(1 << 20, file), w as u16, h as u16, &[])
                .map_err(|e| e.to_string())?;
            enc.set_repeat(gif::Repeat::Infinite).map_err(|e| e.to_string())?;
            encoder = Some(enc);
        }

        let scaled: Vec<(Vec<u8>, Duration)> =
            raw.into_par_iter().map(|f| scale(f, w, h)).collect();

        for (px, at) in scaled {
            let base = *t0.get_or_insert(at);
            let at = at.saturating_sub(base);
            let rect = if canvas.is_empty() {
                Some((0, 0, w, h))
            } else {
                changed_rect(&canvas, &px, w, h)
            };
            let Some((x, y, cw, ch)) = rect else {
                continue; // identical frame: the previous one simply lasts longer
            };
            let pixels = if (cw, ch) == (w, h) {
                px.clone()
            } else {
                crop(&px, w, x, y, cw, ch)
            };
            canvas = px;
            if let Some(p) = pending.take() {
                let delay = (centis(at) - centis(p.at)).max(2) as u16;
                ready.push(Ready { pending: p, delay });
            }
            pending = Some(Pending {
                x: x as u16,
                y: y as u16,
                w: cw as u16,
                h: ch as u16,
                pixels,
                at,
            });
            frames += 1;
        }

        if ready.len() >= batch {
            flush(encoder.as_mut().unwrap(), &mut ready, opts.speed, frames_out)?;
        }
    }

    if cancel.load(Ordering::Acquire) {
        return Err("Annulé".into());
    }
    let (Some(mut enc), Some((w, h)), Some(base)) = (encoder, size, t0) else {
        return Err("Aucune image capturée. Vérifiez l'autorisation d'enregistrement de l'écran.".into());
    };

    let end_at = end
        .map(|e| e.saturating_sub(base))
        .unwrap_or_default();
    if let Some(p) = pending.take() {
        let min_end = p.at + Duration::from_secs_f64(1.0 / opts.fps.max(1) as f64);
        let delay = (centis(end_at.max(min_end)) - centis(p.at)).max(2) as u16;
        ready.push(Ready { pending: p, delay });
    }
    flush(&mut enc, &mut ready, opts.speed, frames_out)?;
    drop(enc);

    Ok(Stats {
        path: tmp.to_path_buf(),
        width: w,
        height: h,
        frames,
        duration: end_at,
        bytes: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records two seconds of the primary screen. Needs screen-recording
    /// permission, so it only runs on demand: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn records_real_gif() {
        let monitors = Monitor::all().unwrap();
        let index = monitors.iter().position(|m| m.is_primary().unwrap()).unwrap();
        let m = &monitors[index];
        let region = Region {
            monitor: index,
            x: 0,
            y: 0,
            width: m.width().unwrap() / 2,
            height: m.height().unwrap() / 2,
        };
        let opts = Options {
            fps: 20,
            max_width: 0,
            downscale_hidpi: true,
            speed: 10,
            show_cursor: true,
        };
        let path = std::env::temp_dir().join("gify-test.gif");
        let mut rec = Recording::start(region, opts, path.clone()).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let t = Instant::now();
        rec.stop();
        let stats = rec.finish().unwrap();
        eprintln!("{stats:?} finalised in {:?}", t.elapsed());
        assert!(stats.frames >= 1);
        assert!(stats.bytes > 0);
        let decoder = gif::DecodeOptions::new().read_info(File::open(&path).unwrap()).unwrap();
        assert_eq!(decoder.width() as u32, stats.width);
    }

    #[test]
    fn paused_time_is_not_counted() {
        // Timing-tolerant: CI machines can oversleep a lot.
        let wall = Instant::now();
        let clock = Clock::new();
        std::thread::sleep(Duration::from_millis(40));
        clock.set_paused(true);
        assert!(clock.is_paused());
        let frozen = clock.now();
        let pause_start = Instant::now();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(clock.now(), frozen);
        clock.set_paused(false);
        let paused_for = pause_start.elapsed();
        std::thread::sleep(Duration::from_millis(20));
        let t = clock.now();
        assert!(t >= frozen + Duration::from_millis(20), "{t:?}");
        assert!(t <= wall.elapsed() - paused_for + Duration::from_millis(1), "{t:?}");
    }

    #[test]
    fn diff_finds_bounding_box() {
        let (w, h) = (8u32, 6u32);
        let a = vec![0u8; (w * h * 4) as usize];
        let mut b = a.clone();
        for (x, y) in [(2u32, 1u32), (5, 4)] {
            let i = ((y * w + x) * 4) as usize;
            b[i] = 255;
        }
        assert_eq!(changed_rect(&a, &b, w, h), Some((2, 1, 4, 4)));
        assert_eq!(changed_rect(&a, &a, w, h), None);
        let c = crop(&b, w, 2, 1, 4, 4);
        assert_eq!(c.len(), 4 * 4 * 4);
        assert_eq!(c[0], 255);
    }
}
