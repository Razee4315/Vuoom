//! Pure-Rust animated-GIF encoding, the zero-dependency fallback when no gifski binary
//! is available.
//!
//! Optimized for screen recordings: ONE global NeuQuant palette for the whole clip
//! (no per-frame palette flicker or overhead), every frame after the first is a
//! **delta rectangle** (only the changed region is stored; unchanged pixels inside it are
//! transparent, disposal `Keep`), and identical consecutive frames collapse into a longer
//! delay on the previous frame. On mostly-static product/UI clips this is typically
//! 5-10× smaller than full-frame encoding at identical visual quality.
//!
//! 255 colors can't hold a smooth gradient: a backdrop, a shadow or a webcam picture comes
//! out in visible bands. So pixels are dithered before they are matched to the palette, with
//! an ORDERED pattern (a fixed threshold per pixel position, the same in every frame):
//! unlike error diffusion it doesn't crawl from frame to frame, so a pixel that didn't
//! change still gets the same index and the delta frames stay small. Only pixels the
//! palette can't show as they are get dithered: a color it holds (interface chrome, text,
//! anything flat) is matched as it is, so flat areas stay perfectly flat.
//!
//! `gif`/`color_quant` are MIT/Apache, so unlike gifski they are safely *linked*.
//! See `docs/06-Export.md`.

use crate::error::EncodeError;
use crate::image::RgbaImage;
use crate::settings::GifSettings;
use crate::StreamFrame;
use color_quant::NeuQuant;
use rayon::prelude::*;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Palette index reserved for "pixel unchanged from the previous frame".
const TRANSPARENT_INDEX: u8 = 255;
/// Real colors in the global palette; slot 255 is the transparent index.
const PALETTE_COLORS: usize = 255;
/// Pixel budget for training the global palette (~1 MB of RGBA samples, spread evenly
/// across the whole clip so late scenes get palette slots too).
const PALETTE_SAMPLE_PIXELS: usize = 1 << 18;
/// Frames the streaming encoder composites to train the global palette, enough spread for
/// a representative palette without holding the whole clip in RAM.
const PALETTE_SAMPLE_FRAMES: usize = 24;
/// Per-thread direct-mapped RGB24->palette lookup size (16K entries = 64 KB, L1/L2 friendly).
const LUT_BITS: usize = 14;
const LUT_LEN: usize = 1 << LUT_BITS;
const LUT_MASK: usize = LUT_LEN - 1;

/// The 8x8 Bayer matrix: every position's rank (0..=63) in an evenly spread ordering.
const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];
/// The most a channel is nudged either way before matching (out of 255). About half the
/// gap between neighboring palette colors along a gradient: enough to blend one band into
/// the next, too little to reach a far-off color from a flat one.
const DITHER_SPREAD: i32 = 9;
/// A pixel whose nearest palette color is within this much of it on every channel is shown
/// as that color, undithered: the palette holds it (to within the quantizer's own rounding).
const DITHER_MIN_ERROR: i32 = 3;

/// Precomputed per-tile Bayer dithering offsets (`-DITHER_SPREAD..=+DITHER_SPREAD`),
/// averaging zero over every 8x8 block and identical across frames.
const BAYER_OFFSET: [[i8; 8]; 8] = {
    let mut t = [[0i8; 8]; 8];
    let mut y = 0;
    while y < 8 {
        let mut x = 0;
        while x < 8 {
            let rank = BAYER[y][x] as i32;
            // rank 0..=63 -> -63..=63 in steps of 2, then scaled to the spread.
            t[y][x] = ((rank * 2 - 63) * DITHER_SPREAD / 63) as i8;
            x += 1;
        }
        y += 1;
    }
    t
};

/// The nudge for the pixel at (`x`, `y`): between -[`DITHER_SPREAD`] and +[`DITHER_SPREAD`],
/// averaging zero over any 8x8 block, and the same in every frame.
#[cfg(test)]
fn dither_offset(x: usize, y: usize) -> i32 {
    i32::from(BAYER_OFFSET[y & 7][x & 7])
}

/// Number of entries in the fast linear -> sRGB lookup table (8 KB, L1-cache resident,
/// ~2.5x finer than the smallest sRGB step near zero so every `u8` round-trips bit-exact).
const LIN_TO_SRGB_LUT_LEN: usize = 8192;
const LIN_TO_SRGB_LUT_MAX: f32 = (LIN_TO_SRGB_LUT_LEN - 1) as f32;

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0.0f32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let x = i as f32 / 255.0;
            *slot = if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            };
        }
        t
    })
}

fn linear_to_srgb_lut() -> &'static [u8; LIN_TO_SRGB_LUT_LEN] {
    static LUT: OnceLock<[u8; LIN_TO_SRGB_LUT_LEN]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0u8; LIN_TO_SRGB_LUT_LEN];
        for (i, slot) in t.iter_mut().enumerate() {
            let lin = i as f32 / LIN_TO_SRGB_LUT_MAX;
            let srgb = if lin <= 0.003_130_8 {
                lin * 12.92
            } else {
                1.055 * lin.powf(1.0 / 2.4) - 0.055
            };
            *slot = (srgb.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
        t
    })
}

#[inline]
fn linear_to_srgb_u8(lut: &[u8; LIN_TO_SRGB_LUT_LEN], lin: f32) -> u8 {
    let idx = (lin.clamp(0.0, 1.0) * LIN_TO_SRGB_LUT_MAX + 0.5) as usize;
    lut[idx.min(LIN_TO_SRGB_LUT_LEN - 1)]
}

/// Precomputed exact fractional area-filter taps for one axis (`src` -> `dst`, `dst < src`).
struct AreaAxis {
    /// For each destination index `d`, `(src_start, weights_start, tap_count)`.
    spans: Vec<(usize, usize, usize)>,
    /// Flat array of normalized positive weights (each span sums to 1.0).
    weights: Vec<f32>,
}

fn build_area_axis(src: usize, dst: usize) -> AreaAxis {
    let scale = src as f64 / dst as f64;
    let mut spans = Vec::with_capacity(dst);
    let mut weights = Vec::with_capacity(dst * (scale.ceil() as usize + 2));
    for d in 0..dst {
        let x0 = d as f64 * scale;
        let x1 = ((d + 1) as f64 * scale).min(src as f64);
        let s0 = (x0.floor() as usize).min(src - 1);
        let s1 = ((x1.ceil() as usize).max(s0 + 1)).min(src);
        let w_start = weights.len();
        let inv_span = 1.0 / (x1 - x0).max(1e-12);
        let mut sum = 0.0f64;
        for s in s0..s1 {
            let lo = (s as f64).max(x0);
            let hi = ((s + 1) as f64).min(x1);
            let w = (hi - lo).max(0.0) * inv_span;
            weights.push(w as f32);
            sum += w;
        }
        if sum > 0.0 && (sum - 1.0).abs() > 1e-6 {
            let norm = (1.0 / sum) as f32;
            for w in &mut weights[w_start..] {
                *w *= norm;
            }
        }
        spans.push((s0, w_start, s1 - s0));
    }
    AreaAxis { spans, weights }
}

/// Separable linear-light area-filter downscale to `target_w`, preserving aspect ratio.
/// Filters horizontal then vertical in premultiplied linear `f32` via precomputed sRGB<->linear
/// LUTs so downscaled UI text and icons retain optical weight without darkening or thinning.
/// Never upscales: returns a clone when `target_w` is zero or already ≥ the source width.
#[must_use]
pub fn downscale_rgba(src: &RgbaImage, target_w: u32) -> RgbaImage {
    if target_w == 0 || target_w >= src.width || src.width == 0 || src.height == 0 {
        return src.clone();
    }
    crate::export_work(|| scale_rows(src, target_w))
}

fn scale_rows(src: &RgbaImage, target_w: u32) -> RgbaImage {
    let (sw, sh) = (src.width as usize, src.height as usize);
    let dw = target_w as usize;
    let dh = ((u64::from(src.height) * u64::from(target_w)) / u64::from(src.width)).max(1) as usize;

    let s2l = srgb_to_linear_lut();
    let l2s = linear_to_srgb_lut();
    let x_axis = build_area_axis(sw, dw);
    let y_axis = build_area_axis(sh, dh);

    // Pass 1: horizontal downscale (`sw × sh` sRGB u8 -> `dw × sh` premultiplied linear f32).
    let mut tmp = vec![0.0f32; dw * sh * 4];
    let horiz_row = |sy: usize, dst_row: &mut [f32]| {
        let src_row = &src.pixels[sy * sw * 4..(sy + 1) * sw * 4];
        for (dx, &(s0, w0, count)) in x_axis.spans.iter().enumerate() {
            let ws = &x_axis.weights[w0..w0 + count];
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in ws.iter().enumerate() {
                let i = (s0 + k) * 4;
                let pa = f32::from(src_row[i + 3]) * (1.0 / 255.0);
                let wa = w * pa;
                r += s2l[usize::from(src_row[i])] * wa;
                g += s2l[usize::from(src_row[i + 1])] * wa;
                b += s2l[usize::from(src_row[i + 2])] * wa;
                a += wa;
            }
            let o = dx * 4;
            dst_row[o] = r;
            dst_row[o + 1] = g;
            dst_row[o + 2] = b;
            dst_row[o + 3] = a;
        }
    };
    if sw * sh >= 65_536 {
        tmp.par_chunks_exact_mut(dw * 4)
            .enumerate()
            .for_each(|(sy, dst_row)| horiz_row(sy, dst_row));
    } else {
        for (sy, dst_row) in tmp.chunks_exact_mut(dw * 4).enumerate() {
            horiz_row(sy, dst_row);
        }
    }

    // Pass 2: vertical downscale (`dw × sh` premultiplied linear f32 -> `dw × dh` straight sRGB u8).
    let mut out = vec![0u8; dw * dh * 4];
    let vert_row = |dy: usize, dst_row: &mut [u8]| {
        let (s0, w0, count) = y_axis.spans[dy];
        let ws = &y_axis.weights[w0..w0 + count];
        for dx in 0..dw {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            let col = dx * 4;
            for (k, &w) in ws.iter().enumerate() {
                let i = (s0 + k) * dw * 4 + col;
                r += tmp[i] * w;
                g += tmp[i + 1] * w;
                b += tmp[i + 2] * w;
                a += tmp[i + 3] * w;
            }
            let o = dx * 4;
            if a <= 1e-6 {
                dst_row[o] = 0;
                dst_row[o + 1] = 0;
                dst_row[o + 2] = 0;
                dst_row[o + 3] = 0;
            } else {
                let inv_a = 1.0 / a;
                dst_row[o] = linear_to_srgb_u8(l2s, r * inv_a);
                dst_row[o + 1] = linear_to_srgb_u8(l2s, g * inv_a);
                dst_row[o + 2] = linear_to_srgb_u8(l2s, b * inv_a);
                dst_row[o + 3] = (a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    };
    if dw * sh >= 65_536 {
        out.par_chunks_exact_mut(dw * 4)
            .enumerate()
            .for_each(|(dy, dst_row)| vert_row(dy, dst_row));
    } else {
        for (dy, dst_row) in out.chunks_exact_mut(dw * 4).enumerate() {
            vert_row(dy, dst_row);
        }
    }

    RgbaImage::new(dw as u32, dh as u32, out)
}

/// Map a gifski-style `quality` (0-100) to a NeuQuant sample factor (1 = best/slowest,
/// 30 = worst/fastest).
#[must_use]
pub fn quality_to_speed(quality: u8) -> i32 {
    let q = i32::from(quality.min(100));
    (30 - (q * 29 / 100)).clamp(1, 30)
}

/// Per-frame GIF delay in centiseconds for `fps` (clamped to ≥1 fps, ≥2cs).
#[must_use]
pub fn frame_delay_cs(fps: u32) -> u16 {
    let fps = fps.max(1);
    (((100 + fps / 2) / fps) as u16).max(2)
}

/// Cumulative centisecond timestamp at frame boundary `index` for `fps`, avoiding the
/// 4%-11% playback speed drift of constant rounded delays on 15/24/30 fps presets.
#[inline]
fn frame_cs_at(index: usize, fps: u32) -> u64 {
    let fps = u64::from(fps.max(1));
    ((index as u64) * 100 + fps / 2) / fps
}

/// Error-diffused delay in centiseconds for frame `index` at `fps` (always >= 2 cs).
#[inline]
fn frame_delay_cs_at(index: usize, fps: u32) -> u32 {
    let delta = frame_cs_at(index + 1, fps).saturating_sub(frame_cs_at(index, fps));
    (delta as u32).max(2)
}

fn validate_gif_dims(w: u32, h: u32) -> Result<(u16, u16), EncodeError> {
    if w == 0 || h == 0 {
        return Err(EncodeError::Gif("zero-size frame".into()));
    }
    let w16 = u16::try_from(w)
        .map_err(|_| EncodeError::Gif(format!("frame width {w} exceeds GIF 65535px limit")))?;
    let h16 = u16::try_from(h)
        .map_err(|_| EncodeError::Gif(format!("frame height {h} exceeds GIF 65535px limit")))?;
    Ok((w16, h16))
}

/// Zero-allocation writer that counts encoded bytes into a shared [`std::cell::Cell`] so
/// callers can snapshot frame-0 bytes mid-stream without owning the encoder's writer.
struct SharedCounter<'a>(&'a std::cell::Cell<u64>);

impl Write for SharedCounter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.set(self.0.get() + buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Per-thread direct-mapped RGB24 -> `(palette_index, holds)` table: 64 KB entry array plus
/// a 2 KB bitset caching whether each RGB24 is already held within [`DITHER_MIN_ERROR`].
struct ThreadLut {
    entries: Vec<u32>,
    holds: Vec<u64>,
}

impl ThreadLut {
    fn new() -> Self {
        Self {
            entries: vec![u32::MAX; LUT_LEN],
            holds: vec![0u64; LUT_LEN / 64],
        }
    }
}

/// RAII checkout guard that keeps each worker thread's 66 KB RGB24->palette LUT warm across
/// frames instead of allocating and throwing away a cold LUT on every frame.
struct LutGuard<'a> {
    pool: &'a Mutex<Vec<ThreadLut>>,
    lut: ThreadLut,
}

impl Drop for LutGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.push(std::mem::replace(
                &mut self.lut,
                ThreadLut {
                    entries: Vec::new(),
                    holds: Vec::new(),
                },
            ));
        }
    }
}

/// One global NeuQuant palette for the whole clip, queried in parallel across CPU cores
/// via L1/L2-friendly per-thread direct-mapped RGB24 lookup tables (composited frames are
/// opaque, so alpha is ignored). Identical colors always map to identical indices, which
/// is what makes index-level frame diffing exact without a 33.5 MB L3-thrashing array.
struct GlobalQuantizer {
    quant: NeuQuant,
    /// The palette's colors as RGB triples, by index.
    colors: Vec<u8>,
    /// Reusable pool of warm direct-mapped lookup tables shared across frames.
    lut_pool: Mutex<Vec<ThreadLut>>,
}

impl GlobalQuantizer {
    /// Train on up to [`PALETTE_SAMPLE_PIXELS`] pixels sampled evenly across all frames.
    fn train(frames: &[RgbaImage], speed: i32) -> Self {
        let total_px: usize = frames.iter().map(|f| f.pixels.len() / 4).sum();
        let step = (total_px / PALETTE_SAMPLE_PIXELS).max(1);
        let mut samples = Vec::with_capacity((total_px / step + 1) * 4);
        let mut next = 0usize; // next global pixel index to sample
        let mut seen = 0usize;
        for f in frames {
            let n = f.pixels.len() / 4;
            while next < seen + n {
                let o = (next - seen) * 4;
                samples.extend_from_slice(&[f.pixels[o], f.pixels[o + 1], f.pixels[o + 2], 255]);
                next += step;
            }
            seen += n;
        }
        Self::train_samples(&samples, speed)
    }

    fn train_samples(samples: &[u8], speed: i32) -> Self {
        Self::new(NeuQuant::new(speed.clamp(1, 30), PALETTE_COLORS, samples))
    }

    fn new(quant: NeuQuant) -> Self {
        Self {
            colors: quant.color_map_rgb(),
            quant,
            lut_pool: Mutex::new(Vec::new()),
        }
    }

    fn checkout_lut(&self) -> LutGuard<'_> {
        let lut = self
            .lut_pool
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_else(ThreadLut::new);
        LutGuard {
            pool: &self.lut_pool,
            lut,
        }
    }

    /// The 256-entry global palette as RGB triples (slot 255 is the transparent slot).
    fn palette(&self) -> Vec<u8> {
        let mut p = self.colors.clone();
        p.resize(256 * 3, 0);
        p
    }

    #[inline]
    fn index_with_holds(&self, cache: &mut ThreadLut, r: u8, g: u8, b: u8) -> (u8, bool) {
        let rgb24 = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
        let slot = ((rgb24.wrapping_mul(0x9E37_79B1)) >> (32 - LUT_BITS)) as usize & LUT_MASK;
        let entry = cache.entries[slot];
        if entry != u32::MAX && (entry >> 8) == rgb24 {
            let holds = ((cache.holds[slot >> 6] >> (slot & 63)) & 1) != 0;
            return (entry as u8, holds);
        }
        let i = self.quant.index_of(&[r, g, b, 255]).min(PALETTE_COLORS - 1) as u8;
        let h = self.holds_rgb(i, r, g, b);
        cache.entries[slot] = (rgb24 << 8) | u32::from(i);
        let word = &mut cache.holds[slot >> 6];
        let bit = 1u64 << (slot & 63);
        if h {
            *word |= bit;
        } else {
            *word &= !bit;
        }
        (i, h)
    }

    /// Quantize a frame in parallel to global-palette indices (one byte per pixel), dithering
    /// it first when `dither` is on.
    fn index_frame(&self, img: &RgbaImage, dither: bool) -> Vec<u8> {
        let mut out = Vec::new();
        self.index_frame_into(img, dither, &mut out);
        out
    }

    /// Same as [`Self::index_frame`], writing into a caller-reused buffer `out`.
    fn index_frame_into(&self, img: &RgbaImage, dither: bool, out: &mut Vec<u8>) {
        crate::export_work(|| self.index_rows(img, dither, out));
    }

    fn index_rows(&self, img: &RgbaImage, dither: bool, out: &mut Vec<u8>) {
        let len = img.pixels.len() / 4;
        let w = img.width.max(1) as usize;
        out.resize(len, 0);
        if len == 0 {
            return;
        }
        if !dither {
            out.par_chunks_mut(w)
                .zip(img.pixels.par_chunks_exact(w * 4))
                .for_each_init(
                    || self.checkout_lut(),
                    |guard, (dst, src)| {
                        let mut last_rgb = u32::MAX;
                        let mut last_idx = 0u8;
                        for (o, px) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                            let rgb = (u32::from(px[0]) << 16)
                                | (u32::from(px[1]) << 8)
                                | u32::from(px[2]);
                            if rgb != last_rgb {
                                last_rgb = rgb;
                                last_idx =
                                    self.index_with_holds(&mut guard.lut, px[0], px[1], px[2]).0;
                            }
                            *o = last_idx;
                        }
                    },
                );
            return;
        }
        let nudge = |c: u8, by: i32| (i32::from(c) + by).clamp(0, 255) as u8;
        out.par_chunks_mut(w)
            .zip(img.pixels.par_chunks_exact(w * 4))
            .enumerate()
            .for_each_init(
                || self.checkout_lut(),
                |guard, (y, (dst, src))| {
                    let row_dither = &BAYER_OFFSET[y & 7];
                    let mut last_rgb = u32::MAX;
                    let mut last_nearest = 0u8;
                    let mut last_holds = false;
                    for (x, (o, px)) in dst.iter_mut().zip(src.as_chunks::<4>().0).enumerate() {
                        let rgb =
                            (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2]);
                        if rgb != last_rgb {
                            last_rgb = rgb;
                            let (idx, holds) =
                                self.index_with_holds(&mut guard.lut, px[0], px[1], px[2]);
                            last_nearest = idx;
                            last_holds = holds;
                        }
                        if last_holds {
                            *o = last_nearest;
                        } else {
                            let by = i32::from(row_dither[x & 7]);
                            *o = if by == 0 {
                                last_nearest
                            } else {
                                self.index_with_holds(
                                    &mut guard.lut,
                                    nudge(px[0], by),
                                    nudge(px[1], by),
                                    nudge(px[2], by),
                                )
                                .0
                            };
                        }
                    }
                },
            );
    }

    /// Whether palette color `index` is `(r, g, b)` to within [`DITHER_MIN_ERROR`] on every channel.
    #[inline]
    fn holds_rgb(&self, index: u8, r: u8, g: u8, b: u8) -> bool {
        let at = usize::from(index) * 3;
        let Some(color) = self.colors.get(at..at + 3) else {
            return true;
        };
        let close = |a: u8, c: u8| (i32::from(a) - i32::from(c)).abs() < DITHER_MIN_ERROR;
        close(color[0], r) && close(color[1], g) && close(color[2], b)
    }

    /// Whether palette color `index` is `px` to within [`DITHER_MIN_ERROR`] on every channel.
    #[cfg(test)]
    fn holds(&self, index: u8, px: &[u8; 4]) -> bool {
        self.holds_rgb(index, px[0], px[1], px[2])
    }
}

#[inline]
fn diff_bbox_row(p: &[u8], c: &[u8], w: usize) -> Option<(usize, usize)> {
    if p == c {
        return None;
    }
    // The rows differ, so both positions exist.
    let first = p.iter().zip(c).position(|(a, b)| a != b).unwrap_or(0);
    let last = w - p
        .iter()
        .rev()
        .zip(c.iter().rev())
        .position(|(a, b)| a != b)
        .unwrap_or(0);
    Some((first, last))
}

/// Bounding box `(x0, y0, x1, y1)` (x1/y1 exclusive) of pixels whose palette index
/// differs between two same-sized index buffers, or `None` if they are identical.
fn diff_bbox(prev: &[u8], cur: &[u8], w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    if w == 0 || h == 0 {
        return None;
    }
    if w.saturating_mul(h) >= 262_144 {
        let (x0, y0, x1, y1) = crate::export_work(|| {
            prev.par_chunks_exact(w)
                .zip(cur.par_chunks_exact(w))
                .enumerate()
                .fold(
                    || (w, h, 0usize, 0usize),
                    |(mut x0, mut y0, mut x1, mut y1), (y, (p, c))| {
                        if let Some((first, last)) = diff_bbox_row(p, c, w) {
                            x0 = x0.min(first);
                            x1 = x1.max(last);
                            y0 = y0.min(y);
                            y1 = y1.max(y + 1);
                        }
                        (x0, y0, x1, y1)
                    },
                )
                .reduce(
                    || (w, h, 0usize, 0usize),
                    |(ax0, ay0, ax1, ay1), (bx0, by0, bx1, by1)| {
                        (ax0.min(bx0), ay0.min(by0), ax1.max(bx1), ay1.max(by1))
                    },
                )
        });
        return (y1 > 0).then_some((x0, y0, x1, y1));
    }
    let (mut x0, mut x1, mut y0, mut y1) = (w, 0usize, h, 0usize);
    for y in 0..h {
        let p = &prev[y * w..(y + 1) * w];
        let c = &cur[y * w..(y + 1) * w];
        if let Some((first, last)) = diff_bbox_row(p, c, w) {
            x0 = x0.min(first);
            x1 = x1.max(last);
            y0 = y0.min(y);
            y1 = y + 1;
        }
    }
    (y1 > 0).then_some((x0, y0, x1, y1))
}

/// A frame waiting to be written, held back one step so duplicate successors can extend
/// its delay instead of being emitted.
struct PendingFrame {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    buffer: Vec<u8>,
    delay_cs: u32,
}

fn write_pending<W: std::io::Write>(
    enc: &mut gif::Encoder<W>,
    p: &PendingFrame,
) -> Result<(), EncodeError> {
    let frame = gif::Frame {
        left: p.left,
        top: p.top,
        width: p.width,
        height: p.height,
        delay: p.delay_cs.min(u32::from(u16::MAX)) as u16,
        dispose: gif::DisposalMethod::Keep,
        transparent: Some(TRANSPARENT_INDEX),
        buffer: std::borrow::Cow::Borrowed(&p.buffer),
        ..gif::Frame::default()
    };
    enc.write_frame(&frame)
        .map_err(|e| EncodeError::Gif(e.to_string()))
}

/// Encode RGBA `frames` into an animated GIF at `out` using the pure-Rust `gif` encoder
/// with a global palette and delta-rectangle frames.
///
/// Honors `settings.fps` (frame delay), `settings.width` (downscale cap), and
/// `settings.quality` (palette quantization effort). Loops infinitely.
///
/// # Errors
/// Returns [`EncodeError`] if there are no frames, the frames disagree on dimensions, or
/// the file cannot be written/encoded.
pub fn export_gif_native(
    frames: &[RgbaImage],
    settings: &GifSettings,
    out: &Path,
) -> Result<(), EncodeError> {
    export_gif_native_to_writer(
        frames,
        settings,
        || Ok(BufWriter::new(File::create(out)?)),
        || {},
    )
}

/// Measure both the full encoded GIF size of `frames` and the encoded size right after
/// writing frame 0 (`(window_bytes, keyframe_bytes)`) in a single pass without running
/// NeuQuant twice.
///
/// # Errors
/// Returns [`EncodeError`] on invalid inputs or encoding failure.
pub fn estimate_gif_native_window_and_key(
    frames: &[RgbaImage],
    settings: &GifSettings,
) -> Result<(u64, u64), EncodeError> {
    let written = std::cell::Cell::new(0u64);
    let mut key_bytes = 0u64;
    export_gif_native_to_writer(
        frames,
        settings,
        || Ok(SharedCounter(&written)),
        || {
            // Header + global palette + loop extension + frame 0 are now written; add 1 byte for
            // the GIF trailer `0x3B` a standalone 1-frame encode would finish with.
            key_bytes = written.get() + 1;
        },
    )?;
    let total = written.get();
    Ok((total, key_bytes.min(total)))
}

/// Measure the exact encoded GIF size of `frames` in memory without creating temp files on disk.
///
/// # Errors
/// Returns [`EncodeError`] on invalid inputs or encoding failure.
pub fn estimate_gif_native_bytes(
    frames: &[RgbaImage],
    settings: &GifSettings,
) -> Result<u64, EncodeError> {
    estimate_gif_native_window_and_key(frames, settings).map(|(total, _)| total)
}

fn gif_frames(frames: &[RgbaImage], width: Option<u32>) -> std::borrow::Cow<'_, [RgbaImage]> {
    match width {
        Some(w) if w > 0 && frames.iter().any(|f| f.width > w) => {
            std::borrow::Cow::Owned(frames.iter().map(|f| downscale_rgba(f, w)).collect())
        }
        _ => std::borrow::Cow::Borrowed(frames),
    }
}

fn export_gif_native_to_writer<W: Write>(
    frames: &[RgbaImage],
    settings: &GifSettings,
    writer: impl FnOnce() -> std::io::Result<W>,
    mut on_first_frame: impl FnMut(),
) -> Result<(), EncodeError> {
    if frames.is_empty() {
        return Err(EncodeError::NoFrames);
    }

    if frames.iter().any(|f| !f.is_valid()) {
        return Err(EncodeError::Gif("frame dimensions differ".into()));
    }
    let scaled = gif_frames(frames, settings.width);
    let (w, h) = (scaled[0].width, scaled[0].height);
    if scaled.iter().any(|f| f.width != w || f.height != h) {
        return Err(EncodeError::Gif("frame dimensions differ".into()));
    }
    let (w16, h16) = validate_gif_dims(w, h)?;
    let (wu, hu) = (w as usize, h as usize);

    let quant = GlobalQuantizer::train(&scaled, quality_to_speed(settings.quality));
    let palette = quant.palette();

    let mut encoder = gif::Encoder::new(writer()?, w16, h16, &palette)
        .map_err(|e| EncodeError::Gif(e.to_string()))?;
    encoder
        .set_repeat(gif::Repeat::Infinite)
        .map_err(|e| EncodeError::Gif(e.to_string()))?;

    let mut prev = quant.index_frame(&scaled[0], settings.dither);
    let mut cur = Vec::new();
    // First frame is a full keyframe (it uses no transparent pixels: real colors only
    // ever map to indices 0..=254).
    let mut pending = PendingFrame {
        left: 0,
        top: 0,
        width: w16,
        height: h16,
        buffer: prev.clone(),
        delay_cs: frame_delay_cs_at(0, settings.fps),
    };
    let mut wrote_first = false;
    let mut flush_pending =
        |enc: &mut gif::Encoder<W>, p: &PendingFrame| -> Result<(), EncodeError> {
            write_pending(enc, p)?;
            if !wrote_first {
                wrote_first = true;
                on_first_frame();
            }
            Ok(())
        };

    for (idx, img) in scaled[1..].iter().enumerate() {
        let delay = frame_delay_cs_at(idx + 1, settings.fps);
        quant.index_frame_into(img, settings.dither, &mut cur);
        match diff_bbox(&prev, &cur, wu, hu) {
            // Identical frame: hold the pending frame on screen longer instead.
            None => pending.delay_cs += delay,
            Some((x0, y0, x1, y1)) => {
                flush_pending(&mut encoder, &pending)?;
                let (bw, bh) = (x1 - x0, y1 - y0);
                let mut buf = Vec::with_capacity(bw * bh);
                for y in y0..y1 {
                    let row_start = y * wu + x0;
                    let cur_row = &cur[row_start..row_start + bw];
                    let prev_row = &prev[row_start..row_start + bw];
                    buf.extend(cur_row.iter().zip(prev_row).map(|(&c, &p)| {
                        if c == p {
                            TRANSPARENT_INDEX
                        } else {
                            c
                        }
                    }));
                }
                pending = PendingFrame {
                    left: x0 as u16,
                    top: y0 as u16,
                    width: bw as u16,
                    height: bh as u16,
                    buffer: buf,
                    delay_cs: delay,
                };
                std::mem::swap(&mut prev, &mut cur);
            }
        }
    }
    flush_pending(&mut encoder, &pending)?;
    encoder
        .into_inner()
        .map_err(|e| EncodeError::Gif(e.to_string()))?
        .flush()?;
    Ok(())
}

/// Streaming variant of [`export_gif_native`] for long clips. Instead of taking every
/// composited frame up front (each is `out_w*out_h*4` bytes, gigabytes for a long 1080p
/// export, which OOMs), it pulls frames one at a time from `frame(i)` and keeps only the
/// current and previous indexed frames resident.
///
/// `frame(i)` composites and returns output frame `i` at full output resolution (this
/// function applies the `settings.width` downscale and must be able to be called repeatedly
/// with the same index). `progress(done, total)` ticks while the palette is sampled and
/// while frames are encoded.
///
/// # Errors
/// Returns [`EncodeError`] for zero frames, a `frame(i)` failure, mismatched/zero-size
/// frame dimensions, or a write/encode failure.
pub fn export_gif_native_streaming<F>(
    count: usize,
    frame: F,
    settings: &GifSettings,
    out: &Path,
    progress: &dyn Fn(usize, usize),
) -> Result<(), EncodeError>
where
    F: FnMut(usize) -> Result<RgbaImage, String>,
{
    let frame = std::cell::RefCell::new(frame);
    export_gif_stream_dedup(
        count,
        |i| (frame.borrow_mut())(i),
        |i| (frame.borrow_mut())(i).map(StreamFrame::Image),
        settings,
        out,
        progress,
    )
}

/// Pipelined/dedup streaming variant of [`export_gif_native`]:
/// - Pass 1 samples up to [`PALETTE_SAMPLE_FRAMES`] evenly spaced frames (starting at 0).
/// - Pass 2 consumes frames `1..count` via `next_frame(i)`: [`StreamFrame::Repeat`] extends
///   the previous frame's delay without re-compositing, quantizing, or diffing pixels.
///
/// # Errors
/// Returns [`EncodeError`] for zero frames, callback errors, mismatched/zero-size frame
/// dimensions, or write/encode failures.
pub fn export_gif_stream_dedup<F, P>(
    count: usize,
    sample_frame: F,
    next_frame: P,
    settings: &GifSettings,
    out: &Path,
    progress: &dyn Fn(usize, usize),
) -> Result<(), EncodeError>
where
    F: FnMut(usize) -> Result<RgbaImage, String>,
    P: FnMut(usize) -> Result<StreamFrame, String>,
{
    export_gif_stream_dedup_with_recycle(
        count,
        sample_frame,
        next_frame,
        settings,
        out,
        progress,
        &|_| {},
    )
}

/// Same as [`export_gif_stream_dedup`], but hands each consumed RGBA pixel buffer back to
/// `on_release` immediately (e.g., `Compositor::recycle`) and streams Pass-1 palette samples
/// into a bounded ~1 MB buffer instead of retaining all 24 full-resolution sample frames in RAM.
///
/// # Errors
/// Returns [`EncodeError`] for zero frames, callback errors, mismatched/zero-size frame
/// dimensions, or write/encode failures.
pub fn export_gif_stream_dedup_with_recycle<F, P>(
    count: usize,
    mut sample_frame: F,
    mut next_frame: P,
    settings: &GifSettings,
    out: &Path,
    progress: &dyn Fn(usize, usize),
    on_release: &dyn Fn(Vec<u8>),
) -> Result<(), EncodeError>
where
    F: FnMut(usize) -> Result<RgbaImage, String>,
    P: FnMut(usize) -> Result<StreamFrame, String>,
{
    if count == 0 {
        return Err(EncodeError::NoFrames);
    }
    let scale = |img: RgbaImage| match settings.width {
        Some(cap) if cap > 0 && cap < img.width => {
            let scaled = downscale_rgba(&img, cap);
            on_release(img.pixels);
            scaled
        }
        _ => img,
    };

    let sample_count = count.min(PALETTE_SAMPLE_FRAMES);
    let total_work = sample_count + count;
    let mut work = 0usize;

    // ---- Pass 1: stream-sample into a ~1 MB buffer without retaining 24 full frames ----
    let mut first: Option<RgbaImage> = None;
    let (mut w, mut h) = (0u32, 0u32);
    let mut sample_rgba: Vec<u8> = Vec::with_capacity(PALETTE_SAMPLE_PIXELS * 4);
    let mut step = 1usize;
    let mut next_px = 0usize;
    let mut seen_px = 0usize;
    for s in 0..sample_count {
        let i = if sample_count <= 1 {
            0
        } else {
            s * (count - 1) / (sample_count - 1)
        };
        let img = scale(sample_frame(i).map_err(EncodeError::Gif)?);
        if s == 0 {
            w = img.width;
            h = img.height;
            let _ = validate_gif_dims(w, h)?;
            let total_px = (w as usize)
                .saturating_mul(h as usize)
                .saturating_mul(sample_count);
            step = (total_px / PALETTE_SAMPLE_PIXELS).max(1);
        } else if img.width != w || img.height != h {
            on_release(img.pixels);
            return Err(EncodeError::Gif("frame dimensions differ".into()));
        }
        let n = img.pixels.len() / 4;
        while next_px < seen_px + n {
            let o = (next_px - seen_px) * 4;
            sample_rgba.extend_from_slice(&[
                img.pixels[o],
                img.pixels[o + 1],
                img.pixels[o + 2],
                255,
            ]);
            next_px += step;
        }
        seen_px += n;
        if s == 0 {
            first = Some(img);
        } else {
            on_release(img.pixels);
        }
        work += 1;
        progress(work, total_work);
    }
    let (w16, h16) = validate_gif_dims(w, h)?;
    let quant = GlobalQuantizer::train_samples(&sample_rgba, quality_to_speed(settings.quality));
    drop(sample_rgba);
    // Reuse sample 0 (which is always frame 0!) instead of compositing frame 0 twice.
    let first = first.ok_or(EncodeError::NoFrames)?;
    let palette = quant.palette();
    let (wu, hu) = (w as usize, h as usize);

    // ---- Pass 2: encode, holding only the current + previous indexed frame ----
    let file = File::create(out)?;
    let mut encoder = gif::Encoder::new(BufWriter::new(file), w16, h16, &palette)
        .map_err(|e| EncodeError::Gif(e.to_string()))?;
    encoder
        .set_repeat(gif::Repeat::Infinite)
        .map_err(|e| EncodeError::Gif(e.to_string()))?;

    let mut prev = quant.index_frame(&first, settings.dither);
    on_release(first.pixels);
    let mut pending = Some(PendingFrame {
        left: 0,
        top: 0,
        width: w16,
        height: h16,
        buffer: prev.clone(),
        delay_cs: frame_delay_cs_at(0, settings.fps),
    });
    work += 1;
    progress(work, total_work);

    // Offload LZW compression + file I/O onto a dedicated scoped writer thread so it overlaps
    // with parallel quantization and GPU compositing, recycling delta buffers back.
    let (tx, rx) = std::sync::mpsc::sync_channel::<PendingFrame>(2);
    let (recycle_tx, recycle_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(3);

    std::thread::scope(|scope| -> Result<(), EncodeError> {
        let writer = scope.spawn(move || -> Result<(), EncodeError> {
            for frame in rx {
                write_pending(&mut encoder, &frame)?;
                let mut buf = frame.buffer;
                buf.clear();
                let _ = recycle_tx.try_send(buf);
            }
            encoder
                .into_inner()
                .map_err(|e| EncodeError::Gif(e.to_string()))?
                .flush()?;
            Ok(())
        });

        let max_delay = u32::from(u16::MAX);
        let mut cur = Vec::new();
        let mut producer_err: Option<EncodeError> = None;
        let mut writer_closed = false;

        for i in 1..count {
            let delay = frame_delay_cs_at(i, settings.fps);
            match next_frame(i).map_err(EncodeError::Gif) {
                Err(e) => {
                    producer_err = Some(e);
                    break;
                }
                Ok(StreamFrame::Repeat) => {
                    let fits = pending
                        .as_ref()
                        .is_some_and(|p| p.delay_cs + delay <= max_delay);
                    if fits {
                        if let Some(p) = pending.as_mut() {
                            p.delay_cs += delay;
                        }
                    } else {
                        if let Some(old) = pending.take() {
                            if tx.send(old).is_err() {
                                writer_closed = true;
                                break;
                            }
                        }
                        let mut buf = recycle_rx.try_recv().unwrap_or_default();
                        buf.clear();
                        buf.push(TRANSPARENT_INDEX);
                        pending = Some(PendingFrame {
                            left: 0,
                            top: 0,
                            width: 1,
                            height: 1,
                            buffer: buf,
                            delay_cs: delay,
                        });
                    }
                }
                Ok(StreamFrame::Image(raw)) => {
                    let img = scale(raw);
                    if img.width != w || img.height != h {
                        on_release(img.pixels);
                        producer_err = Some(EncodeError::Gif("frame dimensions differ".into()));
                        break;
                    }
                    quant.index_frame_into(&img, settings.dither, &mut cur);
                    on_release(img.pixels);
                    match diff_bbox(&prev, &cur, wu, hu) {
                        None => {
                            let fits = pending
                                .as_ref()
                                .is_some_and(|p| p.delay_cs + delay <= max_delay);
                            if fits {
                                if let Some(p) = pending.as_mut() {
                                    p.delay_cs += delay;
                                }
                            } else {
                                if let Some(old) = pending.take() {
                                    if tx.send(old).is_err() {
                                        writer_closed = true;
                                        break;
                                    }
                                }
                                let mut buf = recycle_rx.try_recv().unwrap_or_default();
                                buf.clear();
                                buf.push(TRANSPARENT_INDEX);
                                pending = Some(PendingFrame {
                                    left: 0,
                                    top: 0,
                                    width: 1,
                                    height: 1,
                                    buffer: buf,
                                    delay_cs: delay,
                                });
                            }
                        }
                        Some((x0, y0, x1, y1)) => {
                            if let Some(old) = pending.take() {
                                if tx.send(old).is_err() {
                                    writer_closed = true;
                                    break;
                                }
                            }
                            let (bw, bh) = (x1 - x0, y1 - y0);
                            let mut buf = recycle_rx.try_recv().unwrap_or_default();
                            buf.clear();
                            buf.reserve(bw * bh);
                            for y in y0..y1 {
                                let row_start = y * wu + x0;
                                let cur_row = &cur[row_start..row_start + bw];
                                let prev_row = &prev[row_start..row_start + bw];
                                buf.extend(cur_row.iter().zip(prev_row).map(|(&c, &p)| {
                                    if c == p {
                                        TRANSPARENT_INDEX
                                    } else {
                                        c
                                    }
                                }));
                            }
                            pending = Some(PendingFrame {
                                left: x0 as u16,
                                top: y0 as u16,
                                width: bw as u16,
                                height: bh as u16,
                                buffer: buf,
                                delay_cs: delay,
                            });
                            std::mem::swap(&mut prev, &mut cur);
                        }
                    }
                }
            }
            work += 1;
            progress(work, total_work);
        }

        if producer_err.is_none() && !writer_closed {
            if let Some(last) = pending.take() {
                let _ = tx.send(last);
            }
        }
        drop(tx);
        let write_res = writer
            .join()
            .unwrap_or_else(|_| Err(EncodeError::Gif("GIF writer thread panicked".into())));
        if let Some(err) = producer_err {
            return Err(err);
        }
        write_res
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> RgbaImage {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            px.extend_from_slice(&rgba);
        }
        RgbaImage::new(w, h, px)
    }

    /// Decode a GIF back into (has_global_palette, frames-with-geometry).
    fn decode(path: &Path) -> (bool, Vec<gif::Frame<'static>>) {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::Indexed);
        let mut d = opts.read_info(File::open(path).unwrap()).unwrap();
        let has_global = d.global_palette().is_some();
        let mut frames = Vec::new();
        while let Some(f) = d.read_next_frame().unwrap() {
            frames.push(f.clone());
        }
        (has_global, frames)
    }

    #[test]
    fn the_dither_pattern_is_balanced_and_bounded() {
        let mut sum = 0;
        for y in 0..8 {
            for x in 0..8 {
                let o = dither_offset(x, y);
                assert!(o.abs() <= DITHER_SPREAD);
                // The same in the next tile over: it depends on position alone.
                assert_eq!(o, dither_offset(x + 8, y + 16));
                sum += o;
            }
        }
        assert_eq!(sum, 0, "the nudges must not brighten or darken the picture");
    }

    /// A `w`x`h` picture ramping from black to a mid blue across its width.
    fn ramp(w: u32, h: u32) -> RgbaImage {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..h {
            for x in 0..w {
                let v = (x * 255 / (w - 1)) as u8;
                px.extend_from_slice(&[v / 4, v / 2, v, 255]);
            }
        }
        RgbaImage::new(w, h, px)
    }

    #[test]
    fn dithering_blends_a_gradient_and_leaves_flat_color_alone() {
        // A smooth ramp with far more shades than a 16-color palette holds.
        let img = ramp(512, 16);
        let quant = GlobalQuantizer::new(NeuQuant::new(10, 16, &img.pixels));
        let columns_that_vary = |idx: &[u8]| {
            (0..512usize)
                .filter(|&x| (1..16usize).any(|y| idx[y * 512 + x] != idx[x]))
                .count()
        };
        // Undithered, a column is one color top to bottom: hard-edged bands.
        let plain = quant.index_frame(&img, false);
        assert_eq!(columns_that_vary(&plain), 0);
        // Dithered, the columns between two palette colors mix them.
        let dithered = quant.index_frame(&img, true);
        assert!(columns_that_vary(&dithered) > 100);
        // And it is the same pattern every time (so unchanged pixels stay unchanged).
        assert_eq!(dithered, quant.index_frame(&img, true));

        // A color the palette holds is never dithered, whatever lies near it: here every
        // shade of the ramp's first 16 columns has its own palette entry.
        let mut quant = GlobalQuantizer::new(NeuQuant::new(1, 16, &img.pixels));
        for (i, v) in (0u8..16).enumerate() {
            quant.colors[i * 3..i * 3 + 3].copy_from_slice(&[v / 4, v / 2, v]);
        }
        for v in 0u8..16 {
            let px = [v / 4, v / 2, v, 255];
            assert!(quant.holds(v, &px));
            // Not a color three or more away on a channel.
            assert!(!quant.holds(v, &[v / 4, v / 2, v + 3, 255]));
        }
        // An index past the palette is never a reason to dither.
        assert!(quant.holds(200, &[1, 2, 3, 255]));
    }

    #[test]
    fn downscale_halves_dimensions_and_preserves_color() {
        let src = solid(4, 4, [10, 20, 30, 255]);
        let out = downscale_rgba(&src, 2);
        assert_eq!((out.width, out.height), (2, 2));
        assert!(out.is_valid());
        assert_eq!(&out.pixels[0..4], &[10, 20, 30, 255]);
    }

    #[test]
    fn downscale_never_upscales() {
        let src = solid(2, 2, [0, 0, 0, 255]);
        let out = downscale_rgba(&src, 8);
        assert_eq!((out.width, out.height), (2, 2));
    }

    #[test]
    fn srgb_linear_luts_round_trip_every_byte_exact() {
        let s2l = srgb_to_linear_lut();
        let l2s = linear_to_srgb_lut();
        for v in 0..=255u8 {
            assert_eq!(linear_to_srgb_u8(l2s, s2l[usize::from(v)]), v, "byte {v}");
        }
    }

    #[test]
    fn downscale_operates_in_linear_light_without_darkening() {
        // 4x4 black/white checkerboard downscaled 2x: linear-light average of 0.0 and 1.0
        // is 0.5 linear (~188 sRGB), whereas gamma-space averaging darkens to ~127.
        let mut px = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4 {
            for x in 0..4 {
                let c = if (x + y) % 2 == 0 { 255u8 } else { 0u8 };
                px.extend_from_slice(&[c, c, c, 255]);
            }
        }
        let src = RgbaImage::new(4, 4, px);
        let out = downscale_rgba(&src, 2);
        assert_eq!((out.width, out.height), (2, 2));
        for chunk in out.pixels.as_chunks::<4>().0 {
            assert!(
                (185..=191).contains(&chunk[0])
                    && (185..=191).contains(&chunk[1])
                    && (185..=191).contains(&chunk[2])
                    && chunk[3] == 255,
                "expected ~188 sRGB (50% linear luminance), got {chunk:?}"
            );
        }
    }

    #[test]
    fn downscale_handles_non_integer_ratios_and_alpha() {
        let src = solid(100, 50, [64, 128, 220, 255]);
        let out = downscale_rgba(&src, 37);
        assert_eq!((out.width, out.height), (37, 18));
        assert!(out
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|&p| p == [64, 128, 220, 255]));
    }

    #[test]
    fn streaming_encoder_matches_frame_geometry() {
        // The streaming encoder must produce the same frame layout as the in-memory one:
        // a full keyframe then a delta rectangle over the changed pixels.
        let base = solid(8, 8, [200, 30, 30, 255]);
        let mut changed = base.clone();
        // Flip a 2x2 block at (4,4) to a colour that's present in frame 0's palette set.
        for y in 4..6 {
            for x in 4..6 {
                let o = ((y * 8 + x) * 4) as usize;
                changed.pixels[o..o + 4].copy_from_slice(&[30, 30, 200, 255]);
            }
        }
        let frames = [base, changed];
        let out = std::env::temp_dir().join("vuoom-stream-test.gif");
        let ticks = std::cell::Cell::new(0u32);
        export_gif_native_streaming(
            frames.len(),
            |i| Ok(frames[i].clone()),
            &GifSettings {
                width: None,
                ..GifSettings::readme()
            },
            &out,
            &|_done, _total| ticks.set(ticks.get() + 1),
        )
        .unwrap();
        assert!(ticks.get() > 0, "progress callback never fired");
        let (has_global, decoded) = decode(&out);
        assert!(has_global);
        assert_eq!(decoded.len(), 2);
        assert_eq!((decoded[0].width, decoded[0].height), (8, 8)); // keyframe
                                                                   // Second frame is a delta rectangle, smaller than the full frame.
        assert!(decoded[1].width <= 8 && decoded[1].height <= 8);
    }

    #[test]
    fn streaming_zero_count_is_an_error() {
        let out = std::env::temp_dir().join("vuoom-stream-empty.gif");
        let r = export_gif_native_streaming(
            0,
            |_i| Ok(solid(2, 2, [0, 0, 0, 255])),
            &GifSettings::readme(),
            &out,
            &|_, _| {},
        );
        assert!(matches!(r, Err(EncodeError::NoFrames)));
    }

    #[test]
    fn zero_size_frame_is_an_error_not_a_panic() {
        // A 0x0 frame used to reach the quantizer with an empty sample set and panic.
        let frames = vec![solid(0, 0, [0, 0, 0, 255])];
        let out = std::env::temp_dir().join("vuoom-zero-frame-test.gif");
        let r = export_gif_native(&frames, &GifSettings::readme(), &out);
        assert!(matches!(r, Err(EncodeError::Gif(_))));
    }

    #[test]
    fn quality_maps_to_valid_speed_range() {
        assert_eq!(quality_to_speed(100), 1);
        assert!((1..=30).contains(&quality_to_speed(80)));
        assert_eq!(quality_to_speed(0), 30);
    }

    #[test]
    fn delay_is_centiseconds_per_frame() {
        assert_eq!(frame_delay_cs(20), 5); // 100/20
        assert_eq!(frame_delay_cs(15), 7); // round(6.67)
        assert!(frame_delay_cs(1000) >= 2); // floor clamp
    }

    #[test]
    fn unscaled_gif_frames_are_borrowed() {
        let frames = [solid(8, 8, [0; 4])];
        for width in [None, Some(8), Some(10)] {
            assert!(matches!(
                gif_frames(&frames, width),
                std::borrow::Cow::Borrowed(_)
            ));
        }
        assert_eq!(gif_frames(&frames, Some(4))[0].width, 4);
    }

    #[test]
    fn final_gif_flush_is_checked() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("full"))
            }
        }
        let frames = [solid(8, 8, [0, 0, 0, 255])];
        let result =
            export_gif_native_to_writer(&frames, &GifSettings::readme(), || Ok(Full), || {});
        assert!(matches!(result, Err(EncodeError::Io(_))));
    }

    #[test]
    fn no_frames_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.gif");
        std::fs::write(&path, b"keep").unwrap();
        let err = export_gif_native(&[], &GifSettings::readme(), &path);
        assert_eq!(std::fs::read(path).unwrap(), b"keep");
        assert!(matches!(err, Err(EncodeError::NoFrames)));
    }

    #[test]
    fn mismatched_dimensions_are_an_error() {
        let frames = vec![solid(8, 8, [255, 0, 0, 255]), solid(4, 4, [255, 0, 0, 255])];
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bad.gif");
        let err = export_gif_native(&frames, &GifSettings::readme(), &out);
        assert!(matches!(err, Err(EncodeError::Gif(_))));
    }

    #[test]
    fn writes_a_real_gif_with_a_global_palette() {
        let frames = vec![solid(8, 8, [255, 0, 0, 255]), solid(8, 8, [0, 255, 0, 255])];
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("o.gif");
        export_gif_native(&frames, &GifSettings::readme(), &out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..6], b"GIF89a");
        let (has_global, decoded) = decode(&out);
        assert!(has_global);
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn duplicate_frames_collapse_into_a_longer_delay() {
        let f = solid(8, 8, [40, 80, 120, 255]);
        let frames = vec![f.clone(), f.clone(), f];
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("dup.gif");
        let settings = GifSettings::readme(); // 15 fps -> exact 20 cs across 3 frames (7 + 7 + 6)
        export_gif_native(&frames, &settings, &out).unwrap();
        let (_, decoded) = decode(&out);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].delay, 20);
    }

    #[test]
    fn delta_frame_covers_only_the_changed_region() {
        let base = solid(16, 16, [200, 0, 0, 255]);
        let mut changed = base.clone();
        for y in 8..12 {
            for x in 8..12 {
                let o = (y * 16 + x) * 4;
                changed.pixels[o..o + 4].copy_from_slice(&[0, 200, 0, 255]);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("delta.gif");
        export_gif_native(&[base, changed], &GifSettings::readme(), &out).unwrap();
        let (_, decoded) = decode(&out);
        assert_eq!(decoded.len(), 2);
        // Keyframe is full-size at the origin.
        let key = &decoded[0];
        assert_eq!((key.left, key.top, key.width, key.height), (0, 0, 16, 16));
        assert!(!key.buffer.contains(&TRANSPARENT_INDEX));
        // Delta frame is exactly the 4x4 changed block.
        let delta = &decoded[1];
        assert_eq!(
            (delta.left, delta.top, delta.width, delta.height),
            (8, 8, 4, 4)
        );
        assert_eq!(delta.dispose, gif::DisposalMethod::Keep);
        assert!(!delta.buffer.contains(&TRANSPARENT_INDEX));
    }

    #[test]
    fn mostly_static_clip_is_far_smaller_than_full_frame_encoding() {
        // A product-demo-like clip: a noisy-but-static background with a small box
        // moving across it. The realistic upper bound for size is keyframe × frames
        // (what full-frame encoding produced); deltas must be far below it.
        let (w, h, n) = (320u32, 200u32, 30usize);
        let mut bg = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) {
            let v = ((i * 37) % 251) as u8; // deterministic texture so LZW can't trivially RLE it
            bg.extend_from_slice(&[v, v / 2, 255 - v, 255]);
        }
        let frames: Vec<RgbaImage> = (0..n)
            .map(|f| {
                let mut px = bg.clone();
                for y in 90..110usize {
                    for x in (f * 8)..(f * 8 + 20) {
                        let o = (y * w as usize + x) * 4;
                        px[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
                RgbaImage::new(w, h, px)
            })
            .collect();

        let dir = tempfile::tempdir().unwrap();
        let settings = GifSettings {
            width: None,
            ..GifSettings::readme()
        };
        let full = dir.path().join("clip.gif");
        export_gif_native(&frames, &settings, &full).unwrap();
        let key = dir.path().join("key.gif");
        export_gif_native(&frames[0..1], &settings, &key).unwrap();

        let clip_bytes = std::fs::metadata(&full).unwrap().len();
        let key_bytes = std::fs::metadata(&key).unwrap().len();
        assert!(
            clip_bytes < key_bytes * n as u64 / 4,
            "delta encoding regressed: clip={clip_bytes}B vs full-frame≈{}B",
            key_bytes * n as u64
        );
    }

    #[test]
    fn unchanged_pixels_inside_the_delta_rect_are_transparent() {
        let base = solid(16, 16, [200, 0, 0, 255]);
        let mut changed = base.clone();
        // Two far-apart pixels -> a large bbox that is mostly unchanged inside.
        for &(x, y) in &[(2usize, 2usize), (13, 13)] {
            let o = (y * 16 + x) * 4;
            changed.pixels[o..o + 4].copy_from_slice(&[0, 200, 0, 255]);
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sparse.gif");
        export_gif_native(&[base, changed], &GifSettings::readme(), &out).unwrap();
        let (_, decoded) = decode(&out);
        assert_eq!(decoded.len(), 2);
        let delta = &decoded[1];
        assert_eq!(
            (delta.left, delta.top, delta.width, delta.height),
            (2, 2, 12, 12)
        );
        assert_eq!(delta.transparent, Some(TRANSPARENT_INDEX));
        let opaque = delta
            .buffer
            .iter()
            .filter(|&&i| i != TRANSPARENT_INDEX)
            .count();
        assert_eq!(opaque, 2);
    }

    #[test]
    fn stream_dedup_extends_delay_and_matches_full_encoding() {
        let a = solid(12, 12, [100, 150, 200, 255]);
        let b = solid(12, 12, [200, 100, 50, 255]);
        let frames = [a.clone(), a.clone(), a.clone(), b.clone(), b];
        let dir = tempfile::tempdir().unwrap();
        let dedup_out = dir.path().join("dedup.gif");
        let full_out = dir.path().join("full.gif");
        let settings = GifSettings {
            fps: 10, // 10cs per frame
            width: None,
            ..GifSettings::readme()
        };
        export_gif_native_streaming(
            frames.len(),
            |i| Ok(frames[i].clone()),
            &settings,
            &full_out,
            &|_, _| {},
        )
        .unwrap();
        export_gif_stream_dedup(
            frames.len(),
            |i| Ok(frames[i].clone()),
            |i| match i {
                1 | 2 | 4 => Ok(StreamFrame::Repeat),
                _ => Ok(StreamFrame::Image(frames[i].clone())),
            },
            &settings,
            &dedup_out,
            &|_, _| {},
        )
        .unwrap();
        let (_, expected) = decode(&full_out);
        let (_, actual) = decode(&dedup_out);
        assert_eq!(actual.len(), expected.len());
        assert_eq!(actual[0].delay, 30);
        assert_eq!(actual[1].delay, 20);
    }

    #[test]
    fn estimate_window_and_key_single_pass_is_consistent() {
        let a = solid(32, 32, [220, 40, 40, 255]);
        let mut b = a.clone();
        for y in 8..24usize {
            for x in 8..24usize {
                let o = (y * 32 + x) * 4;
                b.pixels[o..o + 4].copy_from_slice(&[40, 200, 80, 255]);
            }
        }
        let settings = GifSettings {
            width: None,
            ..GifSettings::readme()
        };
        let (win, key) = estimate_gif_native_window_and_key(&[a.clone(), b], &settings).unwrap();
        assert!(key > 0 && key < win, "key={key} win={win}");
        // Single-frame and all-identical clips have win == key.
        let (s_win, s_key) =
            estimate_gif_native_window_and_key(std::slice::from_ref(&a), &settings).unwrap();
        assert_eq!(s_win, s_key);
        let (dup_win, dup_key) =
            estimate_gif_native_window_and_key(&[a.clone(), a], &settings).unwrap();
        assert_eq!(dup_win, dup_key);
    }
}
