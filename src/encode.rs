//! Output files.
//!
//! - [`Writer`] turns a stream of full frames into a GIF or an MP4. The GIF
//!   writer keeps only the rectangle that changed since the previous frame,
//!   merges identical frames into longer delays and quantises in parallel.
//! - [`Source`] reads a GIF or MP4 written by gify back into frames.
//! - [`reencode`] and [`shrink_to`] combine both to trim a capture or bring
//!   it under a size limit, in place.

use std::{
    borrow::Cow,
    fs::{self, File},
    io::{BufReader, BufWriter},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use image::{AnimationDecoder, RgbaImage, imageops::FilterType};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Gif,
    Mp4,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Gif => "gif",
            Format::Mp4 => "mp4",
        }
    }

    pub fn of(path: &Path) -> Format {
        match path.extension().and_then(|e| e.to_str()) {
            Some(e) if e.eq_ignore_ascii_case("mp4") => Format::Mp4,
            _ => Format::Gif,
        }
    }
}

/// One full frame at the output size, `at` from any origin.
pub struct Frame {
    pub rgba: Vec<u8>,
    pub at: Duration,
}

#[derive(Debug, Clone)]
pub struct Stats {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub duration: Duration,
    pub bytes: u64,
    /// First frame, for previews that cannot play the file (MP4).
    pub poster: Option<RgbaImage>,
}

#[derive(Debug, Clone, Copy)]
pub struct WriterOptions {
    pub width: u32,
    pub height: u32,
    /// NeuQuant sampling factor, 1 (best) to 30 (fastest). GIF only.
    pub speed: i32,
    /// Floyd–Steinberg error diffusion. GIF only.
    pub dither: bool,
    pub fps: u32,
    /// Target bit rate in bits per second. MP4 only; 0 picks one from the size.
    pub bitrate: u32,
}

/// Output size for a format: MP4 needs even dimensions.
pub fn fit_size(format: Format, w: u32, h: u32) -> (u32, u32) {
    match format {
        Format::Gif => (w.clamp(1, u16::MAX as u32), h.clamp(1, u16::MAX as u32)),
        Format::Mp4 => ((w & !1).clamp(16, 4096), (h & !1).clamp(16, 4096)),
    }
}

pub enum Writer {
    Gif(GifWriter),
    Mp4(Box<Mp4Writer>),
}

impl Writer {
    pub fn create(format: Format, path: &Path, opts: WriterOptions, progress: Arc<AtomicUsize>) -> Result<Self, String> {
        Ok(match format {
            Format::Gif => Writer::Gif(GifWriter::create(path, opts, progress)?),
            Format::Mp4 => Writer::Mp4(Box::new(Mp4Writer::create(path, opts, progress)?)),
        })
    }

    pub fn push(&mut self, frames: Vec<Frame>) -> Result<(), String> {
        match self {
            Writer::Gif(w) => w.push(frames),
            Writer::Mp4(w) => w.push(frames),
        }
    }

    /// `end` is the time the recording stopped (same origin as the frames).
    pub fn finish(self, end: Option<Duration>) -> Result<Written, String> {
        match self {
            Writer::Gif(w) => w.finish(end),
            Writer::Mp4(w) => w.finish(end),
        }
    }
}

pub struct Written {
    pub frames: usize,
    pub duration: Duration,
    pub poster: Option<RgbaImage>,
}

fn last_frame_len(fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / fps.max(1) as f64)
}

// ---------------------------------------------------------------------------
// GIF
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

pub struct GifWriter {
    encoder: gif::Encoder<BufWriter<File>>,
    opts: WriterOptions,
    canvas: Vec<u8>,
    pending: Option<Pending>,
    ready: Vec<Ready>,
    batch: usize,
    t0: Option<Duration>,
    last_at: Duration,
    frames: usize,
    poster: Option<RgbaImage>,
    progress: Arc<AtomicUsize>,
}

impl GifWriter {
    fn create(path: &Path, opts: WriterOptions, progress: Arc<AtomicUsize>) -> Result<Self, String> {
        let file = File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = gif::Encoder::new(
            BufWriter::with_capacity(1 << 20, file),
            opts.width as u16,
            opts.height as u16,
            &[],
        )
        .map_err(|e| e.to_string())?;
        encoder.set_repeat(gif::Repeat::Infinite).map_err(|e| e.to_string())?;
        Ok(Self {
            encoder,
            opts,
            canvas: Vec::new(),
            pending: None,
            ready: Vec::new(),
            batch: rayon::current_num_threads().clamp(2, 16),
            t0: None,
            last_at: Duration::ZERO,
            frames: 0,
            poster: None,
            progress,
        })
    }

    fn push(&mut self, frames: Vec<Frame>) -> Result<(), String> {
        let (w, h) = (self.opts.width, self.opts.height);
        for f in frames {
            let base = *self.t0.get_or_insert(f.at);
            let at = f.at.saturating_sub(base);
            self.last_at = at;
            if self.poster.is_none() {
                self.poster = RgbaImage::from_raw(w, h, f.rgba.clone());
            }
            let rect = if self.canvas.is_empty() {
                Some((0, 0, w, h))
            } else {
                changed_rect(&self.canvas, &f.rgba, w, h)
            };
            let Some((x, y, cw, ch)) = rect else {
                continue; // identical frame: the previous one simply lasts longer
            };
            let pixels = if (cw, ch) == (w, h) {
                f.rgba.clone()
            } else {
                crop(&f.rgba, w, x, y, cw, ch)
            };
            self.canvas = f.rgba;
            if let Some(p) = self.pending.take() {
                let delay = (centis(at) - centis(p.at)).max(2) as u16;
                self.ready.push(Ready { pending: p, delay });
            }
            self.pending = Some(Pending {
                x: x as u16,
                y: y as u16,
                w: cw as u16,
                h: ch as u16,
                pixels,
                at,
            });
            self.frames += 1;
        }
        if self.ready.len() >= self.batch {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.ready.is_empty() {
            return Ok(());
        }
        let (speed, dither) = (self.opts.speed, self.opts.dither);
        let frames: Vec<gif::Frame<'static>> = self
            .ready
            .par_drain(..)
            .map(|mut r| {
                let p = &mut r.pending;
                let mut f = quantize(p.w, p.h, &mut p.pixels, speed, dither);
                f.left = p.x;
                f.top = p.y;
                f.delay = r.delay;
                f.dispose = gif::DisposalMethod::Keep;
                f
            })
            .collect();
        for f in &frames {
            self.encoder.write_frame(f).map_err(|e| e.to_string())?;
            self.progress.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish(mut self, end: Option<Duration>) -> Result<Written, String> {
        let Some(base) = self.t0 else {
            return Err("Aucune image capturée. Vérifiez l'autorisation d'enregistrement de l'écran.".into());
        };
        let end_at = end.map(|e| e.saturating_sub(base)).unwrap_or(self.last_at);
        let mut duration = end_at;
        if let Some(p) = self.pending.take() {
            let stop = end_at.max(p.at + last_frame_len(self.opts.fps));
            duration = stop;
            let delay = (centis(stop) - centis(p.at)).max(2) as u16;
            self.ready.push(Ready { pending: p, delay });
        }
        self.flush()?;
        Ok(Written {
            frames: self.frames,
            duration,
            poster: self.poster,
        })
    }
}

/// Palette + indices for one GIF frame.
fn quantize(w: u16, h: u16, pixels: &mut [u8], speed: i32, dither: bool) -> gif::Frame<'static> {
    if !dither {
        return gif::Frame::from_rgba_speed(w, h, pixels, speed.clamp(1, 30));
    }
    let nq = color_quant::NeuQuant::new(speed.clamp(1, 30), 256, pixels);
    let palette = nq.color_map_rgb();
    let (w_us, h_us) = (w as usize, h as usize);
    let mut indices = vec![0u8; w_us * h_us];
    // Floyd–Steinberg with two rows of error, in 1/16 units.
    let mut cur = vec![[0i32; 3]; w_us + 2];
    let mut next = vec![[0i32; 3]; w_us + 2];
    for y in 0..h_us {
        for x in 0..w_us {
            let i = (y * w_us + x) * 4;
            let mut c = [0i32; 3];
            for k in 0..3 {
                c[k] = (pixels[i + k] as i32 + cur[x + 1][k] / 16).clamp(0, 255);
            }
            let idx = nq.index_of(&[c[0] as u8, c[1] as u8, c[2] as u8, 255]);
            indices[y * w_us + x] = idx as u8;
            for k in 0..3 {
                let e = c[k] - palette[idx * 3 + k] as i32;
                cur[x + 2][k] += e * 7;
                next[x][k] += e * 3;
                next[x + 1][k] += e * 5;
                next[x + 2][k] += e;
            }
        }
        std::mem::swap(&mut cur, &mut next);
        next.iter_mut().for_each(|e| *e = [0; 3]);
    }
    gif::Frame {
        width: w,
        height: h,
        buffer: Cow::Owned(indices),
        palette: Some(palette),
        ..Default::default()
    }
}

/// Bounding box of the pixels that differ between two frames.
pub(crate) fn changed_rect(prev: &[u8], cur: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let stride = (w * 4) as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for y in 0..h {
        let r = y as usize * stride;
        let a = &prev[r..r + stride];
        let b = &cur[r..r + stride];
        if a == b {
            continue;
        }
        let first = a.chunks_exact(4).zip(b.chunks_exact(4)).position(|(p, q)| p != q).unwrap_or(0) as u32;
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

pub(crate) fn crop(src: &[u8], w: u32, x: u32, y: u32, cw: u32, ch: u32) -> Vec<u8> {
    let stride = (w * 4) as usize;
    let mut out = Vec::with_capacity((cw * ch * 4) as usize);
    for row in y..y + ch {
        let start = row as usize * stride + x as usize * 4;
        out.extend_from_slice(&src[start..start + cw as usize * 4]);
    }
    out
}

// ---------------------------------------------------------------------------
// MP4 (H.264 through OpenH264)
// ---------------------------------------------------------------------------

/// Split an Annex B byte stream into NAL units (without start codes).
fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map(|&n| n - 3).unwrap_or(stream.len());
        // A 4-byte start code leaves one extra zero at the end of the previous unit.
        while e > s && stream[e - 1] == 0 && k + 1 < starts.len() {
            e -= 1;
        }
        if e > s {
            out.push(&stream[s..e]);
        }
    }
    out
}

pub struct Mp4Writer {
    mux: mp4::Mp4Writer<BufWriter<File>>,
    enc: openh264::encoder::Encoder,
    yuv: openh264::formats::YUVBuffer,
    opts: WriterOptions,
    track: bool,
    pending: Option<(Vec<u8>, bool, Duration)>,
    t0: Option<Duration>,
    last_at: Duration,
    frames: usize,
    poster: Option<RgbaImage>,
    progress: Arc<AtomicUsize>,
}

/// Bit rate that keeps screen recordings sharp without wasting space.
pub fn default_bitrate(w: u32, h: u32, fps: u32) -> u32 {
    let px = w as f64 * h as f64 * fps.max(1) as f64;
    (px * 0.09).clamp(400_000.0, 12_000_000.0) as u32
}

impl Mp4Writer {
    fn create(path: &Path, opts: WriterOptions, progress: Arc<AtomicUsize>) -> Result<Self, String> {
        use openh264::{
            OpenH264API,
            encoder::{BitRate, EncoderConfig, FrameRate, RateControlMode, UsageType},
        };
        let file = File::create(path).map_err(|e| e.to_string())?;
        let config = mp4::Mp4Config {
            major_brand: str::parse("isom").unwrap(),
            minor_version: 512,
            compatible_brands: vec![
                str::parse("isom").unwrap(),
                str::parse("iso2").unwrap(),
                str::parse("avc1").unwrap(),
                str::parse("mp41").unwrap(),
            ],
            timescale: 1000,
        };
        let mux = mp4::Mp4Writer::write_start(BufWriter::with_capacity(1 << 20, file), &config).map_err(|e| e.to_string())?;
        let bitrate = if opts.bitrate > 0 { opts.bitrate } else { default_bitrate(opts.width, opts.height, opts.fps) };
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(opts.fps.max(1) as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            // Rate control only holds the target when frames may be skipped;
            // a skipped frame just keeps the previous one on screen longer.
            .skip_frames(true)
            .adaptive_quantization(false)
            .background_detection(false);
        let enc = openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), cfg).map_err(|e| e.to_string())?;
        Ok(Self {
            mux,
            enc,
            yuv: openh264::formats::YUVBuffer::new(opts.width as usize, opts.height as usize),
            opts,
            track: false,
            pending: None,
            t0: None,
            last_at: Duration::ZERO,
            frames: 0,
            poster: None,
            progress,
        })
    }

    fn write_pending(&mut self, until: Duration) -> Result<(), String> {
        if let Some((bytes, sync, at)) = self.pending.take() {
            let dur = (until.saturating_sub(at).as_millis() as u32).max(1);
            let sample = mp4::Mp4Sample {
                start_time: at.as_millis() as u64,
                duration: dur,
                rendering_offset: 0,
                is_sync: sync,
                bytes: bytes::Bytes::from(bytes),
            };
            self.mux.write_sample(1, &sample).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn push(&mut self, frames: Vec<Frame>) -> Result<(), String> {
        use openh264::{encoder::FrameType, formats::RgbaSliceU8};
        let (w, h) = (self.opts.width, self.opts.height);
        for f in frames {
            let base = *self.t0.get_or_insert(f.at);
            let at = f.at.saturating_sub(base);
            if self.poster.is_none() {
                self.poster = RgbaImage::from_raw(w, h, f.rgba.clone());
            }
            self.yuv.read_rgba8(RgbaSliceU8::new(&f.rgba, (w as usize, h as usize)));
            let stream = self.enc.encode(&self.yuv).map_err(|e| e.to_string())?;
            let kind = stream.frame_type();
            if matches!(kind, FrameType::Skip | FrameType::Invalid) {
                continue;
            }
            let data = stream.to_vec();
            let mut sps = None;
            let mut pps = None;
            let mut sample = Vec::with_capacity(data.len() + 16);
            for nal in nal_units(&data) {
                match nal[0] & 0x1f {
                    7 => sps = Some(nal.to_vec()),
                    8 => pps = Some(nal.to_vec()),
                    _ => {
                        sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        sample.extend_from_slice(nal);
                    }
                }
            }
            if !self.track {
                let (Some(sps), Some(pps)) = (sps, pps) else {
                    return Err("Encodeur H.264 : paramètres manquants".into());
                };
                let track = mp4::TrackConfig {
                    track_type: mp4::TrackType::Video,
                    timescale: 1000,
                    language: "und".into(),
                    media_conf: mp4::MediaConfig::AvcConfig(mp4::AvcConfig {
                        width: w as u16,
                        height: h as u16,
                        seq_param_set: sps,
                        pic_param_set: pps,
                    }),
                };
                self.mux.add_track(&track).map_err(|e| e.to_string())?;
                self.track = true;
            }
            self.write_pending(at)?;
            self.pending = Some((sample, matches!(kind, FrameType::IDR | FrameType::I), at));
            self.last_at = at;
            self.frames += 1;
            self.progress.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish(mut self, end: Option<Duration>) -> Result<Written, String> {
        let Some(base) = self.t0 else {
            return Err("Aucune image capturée. Vérifiez l'autorisation d'enregistrement de l'écran.".into());
        };
        let end_at = end
            .map(|e| e.saturating_sub(base))
            .unwrap_or(self.last_at)
            .max(self.last_at + last_frame_len(self.opts.fps));
        self.write_pending(end_at)?;
        self.mux.write_end().map_err(|e| e.to_string())?;
        Ok(Written {
            frames: self.frames,
            duration: end_at,
            poster: self.poster,
        })
    }
}

// ---------------------------------------------------------------------------
// Reading back
// ---------------------------------------------------------------------------

pub struct Source {
    pub width: u32,
    pub height: u32,
    inner: SourceInner,
    /// End of the last frame, known once every frame was read.
    pub end: Duration,
}

enum SourceInner {
    Gif {
        frames: image::Frames<'static>,
        at: Duration,
    },
    Mp4 {
        reader: mp4::Mp4Reader<BufReader<File>>,
        decoder: openh264::decoder::Decoder,
        track: u32,
        next: u32,
        count: u32,
        header: Vec<u8>,
    },
}

impl Source {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        match Format::of(path) {
            Format::Gif => {
                let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file)).map_err(|e| e.to_string())?;
                let (width, height) = image::ImageDecoder::dimensions(&decoder);
                Ok(Self {
                    width,
                    height,
                    inner: SourceInner::Gif {
                        frames: decoder.into_frames(),
                        at: Duration::ZERO,
                    },
                    end: Duration::ZERO,
                })
            }
            Format::Mp4 => {
                let size = file.metadata().map_err(|e| e.to_string())?.len();
                let reader = mp4::Mp4Reader::read_header(BufReader::new(file), size).map_err(|e| e.to_string())?;
                let (track, width, height, count, header) = {
                    let (id, t) = reader
                        .tracks()
                        .iter()
                        .find(|(_, t)| matches!(t.track_type(), Ok(mp4::TrackType::Video)))
                        .ok_or("Aucune piste vidéo")?;
                    let mut header = Vec::new();
                    for ps in [t.sequence_parameter_set(), t.picture_parameter_set()] {
                        let ps = ps.map_err(|e| e.to_string())?;
                        header.extend_from_slice(&[0, 0, 0, 1]);
                        header.extend_from_slice(ps);
                    }
                    (*id, t.width() as u32, t.height() as u32, t.sample_count(), header)
                };
                let decoder = openh264::decoder::Decoder::new().map_err(|e| e.to_string())?;
                Ok(Self {
                    width,
                    height,
                    inner: SourceInner::Mp4 {
                        reader,
                        decoder,
                        track,
                        next: 1,
                        count,
                        header,
                    },
                    end: Duration::ZERO,
                })
            }
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        match &mut self.inner {
            SourceInner::Gif { frames, at } => match frames.next() {
                Some(Ok(f)) => {
                    let start = *at;
                    let (n, d) = f.delay().numer_denom_ms();
                    *at += Duration::from_secs_f64(n as f64 / d.max(1) as f64 / 1000.0);
                    self.end = *at;
                    Ok(Some(Frame {
                        rgba: f.into_buffer().into_raw(),
                        at: start,
                    }))
                }
                Some(Err(e)) => Err(e.to_string()),
                None => Ok(None),
            },
            SourceInner::Mp4 {
                reader,
                decoder,
                track,
                next,
                count,
                header,
            } => {
                use openh264::formats::YUVSource;
                while *next <= *count {
                    let id = *next;
                    *next += 1;
                    let Some(sample) = reader.read_sample(*track, id).map_err(|e| e.to_string())? else {
                        continue;
                    };
                    let at = Duration::from_millis(sample.start_time);
                    self.end = at + Duration::from_millis(sample.duration as u64);
                    let mut annexb = if id == 1 { header.clone() } else { Vec::new() };
                    let mut b: &[u8] = &sample.bytes;
                    while b.len() >= 4 {
                        let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
                        let end = (4 + n).min(b.len());
                        annexb.extend_from_slice(&[0, 0, 0, 1]);
                        annexb.extend_from_slice(&b[4..end]);
                        b = &b[end..];
                    }
                    if let Some(yuv) = decoder.decode(&annexb).map_err(|e| e.to_string())? {
                        let (w, h) = yuv.dimensions();
                        let mut rgba = vec![0u8; w * h * 4];
                        yuv.write_rgba8(&mut rgba);
                        return Ok(Some(Frame { rgba, at }));
                    }
                }
                Ok(None)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Editing in place
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Edit {
    pub start: Duration,
    pub end: Option<Duration>,
    /// Output width / source width.
    pub scale: f32,
    /// Keep one frame out of `keep_every`.
    pub keep_every: usize,
    pub speed: i32,
    pub dither: bool,
    pub fps: u32,
    /// MP4 bit rate, 0 = automatic.
    pub bitrate: u32,
}

impl Edit {
    pub fn new(speed: i32, dither: bool, fps: u32) -> Self {
        Self {
            start: Duration::ZERO,
            end: None,
            scale: 1.0,
            keep_every: 1,
            speed,
            dither,
            fps,
            bitrate: 0,
        }
    }
}

fn part_path(path: &Path) -> PathBuf {
    path.with_extension(format!("part.{}", Format::of(path).ext()))
}

/// Rewrite `path` with `edit` applied. The original is replaced only once the
/// new file is complete.
pub fn reencode(path: &Path, edit: Edit, progress: Arc<AtomicUsize>) -> Result<Stats, String> {
    let format = Format::of(path);
    let mut src = Source::open(path)?;
    let (w, h) = fit_size(
        format,
        ((src.width as f32 * edit.scale).round() as u32).max(16),
        ((src.height as f32 * edit.scale).round() as u32).max(16),
    );
    let fps = (edit.fps as usize / edit.keep_every.max(1)).max(1) as u32;
    let opts = WriterOptions {
        width: w,
        height: h,
        speed: edit.speed,
        dither: edit.dither,
        fps,
        bitrate: edit.bitrate,
    };
    let tmp = part_path(path);
    let result = (|| {
        let mut writer = Writer::create(format, &tmp, opts, progress)?;
        let (sw, sh) = (src.width, src.height);
        let mut index = 0usize;
        let mut batch = Vec::new();
        let mut last_kept: Option<Frame> = None;
        loop {
            let frame = src.next_frame()?;
            let done = frame.is_none();
            if let Some(f) = frame {
                let past_end = edit.end.is_some_and(|e| f.at >= e);
                if f.at + Duration::from_millis(1) < edit.start {
                    // Remember the frame shown when the cut starts.
                    last_kept = Some(f);
                    continue;
                }
                if !past_end {
                    if let Some(prev) = last_kept.take() {
                        if f.at > edit.start {
                            batch.push(Frame { rgba: prev.rgba, at: edit.start });
                        }
                    }
                    if index % edit.keep_every.max(1) == 0 {
                        batch.push(Frame { rgba: f.rgba, at: f.at.max(edit.start) });
                    }
                    index += 1;
                }
            }
            if batch.len() >= 16 || (done && !batch.is_empty()) {
                let scaled: Vec<Frame> = batch
                    .par_drain(..)
                    .map(|f| Frame {
                        rgba: resize(f.rgba, sw, sh, w, h),
                        at: f.at - edit.start,
                    })
                    .collect();
                writer.push(scaled)?;
            }
            if done {
                break;
            }
        }
        if let Some(prev) = last_kept.take() {
            // The cut starts after the last frame change: keep that frame.
            writer.push(vec![Frame { rgba: resize(prev.rgba, sw, sh, w, h), at: Duration::ZERO }])?;
        }
        let end = edit.end.unwrap_or(src.end).min(src.end).saturating_sub(edit.start);
        writer.finish(Some(end))
    })();
    match result {
        Ok(written) => {
            fs::rename(&tmp, path).map_err(|e| e.to_string())?;
            Ok(Stats {
                path: path.to_path_buf(),
                width: w,
                height: h,
                frames: written.frames,
                duration: written.duration,
                bytes: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
                poster: written.poster,
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

pub fn resize(rgba: Vec<u8>, sw: u32, sh: u32, w: u32, h: u32) -> Vec<u8> {
    if (sw, sh) == (w, h) {
        return rgba;
    }
    match RgbaImage::from_raw(sw, sh, rgba) {
        Some(img) => {
            let filter = if sw >= w * 2 { FilterType::Triangle } else { FilterType::CatmullRom };
            image::imageops::resize(&img, w, h, filter).into_raw()
        }
        None => vec![0; (w * h * 4) as usize],
    }
}

/// Bring the file under `limit` bytes: lower bit rate for MP4, smaller
/// frames (then fewer frames) for GIF. Returns the final stats.
pub fn shrink_to(stats: Stats, limit: u64, mut edit: Edit, progress: Arc<AtomicUsize>) -> Result<Stats, String> {
    let mut stats = stats;
    for _ in 0..5 {
        if stats.bytes <= limit {
            break;
        }
        progress.store(0, Ordering::Relaxed);
        let ratio = limit as f64 / stats.bytes.max(1) as f64;
        match Format::of(&stats.path) {
            Format::Mp4 => {
                let secs = stats.duration.as_secs_f64().max(0.5);
                // 8 % margin for the container and rate control overshoot.
                edit.bitrate = ((limit as f64 * 8.0 * 0.92) / secs) as u32;
                edit.scale = if edit.bitrate < 300_000 { 0.75 } else { 1.0 };
            }
            Format::Gif => {
                // GIF size grows roughly with the pixel count.
                let s = (ratio * 0.9).sqrt().clamp(0.35, 0.95) as f32;
                edit.scale = s;
                edit.keep_every = if ratio < 0.3 && edit.fps >= 20 { 2 } else { 1 };
            }
        }
        stats = reencode(&stats.path, edit, progress.clone())?;
        edit.keep_every = 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(n: usize, w: u32, h: u32) -> Vec<Frame> {
        (0..n)
            .map(|i| {
                let mut rgba = vec![40u8; (w * h * 4) as usize];
                // A white square moving to the right.
                for y in 10..30 {
                    for x in (i as u32 * 4)..(i as u32 * 4 + 20) {
                        let k = ((y * w + x.min(w - 1)) * 4) as usize;
                        rgba[k..k + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
                Frame { rgba, at: Duration::from_millis(i as u64 * 50) }
            })
            .collect()
    }

    fn write(format: Format, name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("gify-test-{name}.{}", format.ext()));
        let opts = WriterOptions { width: 96, height: 64, speed: 10, dither: format == Format::Gif, fps: 20, bitrate: 0 };
        let mut w = Writer::create(format, &path, opts, Arc::default()).unwrap();
        w.push(frames(20, 96, 64)).unwrap();
        let out = w.finish(Some(Duration::from_millis(1000))).unwrap();
        assert_eq!(out.duration, Duration::from_millis(1000));
        path
    }

    #[test]
    fn gif_round_trip_and_trim() {
        let path = write(Format::Gif, "trim");
        let mut src = Source::open(&path).unwrap();
        let mut n = 0;
        while src.next_frame().unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 20);
        assert!((src.end.as_millis() as i64 - 1000).abs() <= 10, "{:?}", src.end);

        let mut edit = Edit::new(10, false, 20);
        edit.start = Duration::from_millis(200);
        edit.end = Some(Duration::from_millis(700));
        let stats = reencode(&path, edit, Arc::default()).unwrap();
        assert!((stats.duration.as_millis() as i64 - 500).abs() <= 10, "{:?}", stats.duration);
        assert_eq!(stats.frames, 10);
    }

    #[test]
    fn mp4_round_trip_and_shrink() {
        let path = write(Format::Mp4, "shrink");
        let mut src = Source::open(&path).unwrap();
        assert_eq!((src.width, src.height), (96, 64));
        let mut n = 0;
        while let Some(f) = src.next_frame().unwrap() {
            assert_eq!(f.rgba.len(), 96 * 64 * 4);
            n += 1;
        }
        assert!(n >= 18, "{n} frames");

        let stats = Stats {
            path: path.clone(),
            width: 96,
            height: 64,
            frames: n,
            duration: Duration::from_secs(1),
            bytes: fs::metadata(&path).unwrap().len(),
            poster: None,
        };
        let limit = stats.bytes * 2;
        let same = shrink_to(stats, limit, Edit::new(10, false, 20), Arc::default()).unwrap();
        assert!(same.bytes <= limit);
    }

    #[test]
    fn gif_shrinks_under_limit() {
        let path = write(Format::Gif, "cap");
        let bytes = fs::metadata(&path).unwrap().len();
        let stats = Stats {
            path: path.clone(),
            width: 96,
            height: 64,
            frames: 20,
            duration: Duration::from_secs(1),
            bytes,
            poster: None,
        };
        let limit = bytes / 2;
        let small = shrink_to(stats, limit, Edit::new(10, false, 20), Arc::default()).unwrap();
        assert!(small.bytes <= limit, "{} > {limit}", small.bytes);
        assert!(small.width < 96);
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

    #[test]
    fn nal_split() {
        let s = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9];
        let n = nal_units(&s);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9][..]]);
    }
}
