//! Headless wgpu compositor: device bring-up, the composite pipeline (background +
//! zoom/pan-cropped source + rounded-corner SDF, `shaders/composite.wgsl`), and offscreen
//! render + readback. Text (glyphon) and shapes (lyon) layer on top later.
//! See `docs/05-Compositing-and-Preview.md`.
//!
//! `new()` returns `None` when no GPU adapter is available (e.g. a CI runner without a
//! GPU), so tests skip gracefully rather than fail.

use crate::cursor::{offset_polygon, pointer_parts, ARROW};
use crate::layout::NormRect;
use crate::scene::{ResolvedCaption, ResolvedCursor, ResolvedHighlight, Scene, MAX_MOSAICS};
use crate::shapes::{
    cursor_scale, fill_pointer_vertices, fill_pointer_vertices_ex, fill_shape_vertices,
    ShapeVertex, CURSOR_BODY, CURSOR_HALO, CURSOR_HALO_RADIUS, CURSOR_LIGHT_OUTLINE,
    CURSOR_OUTLINE, CURSOR_OUTLINE_GROW, CURSOR_SHADOW, CURSOR_SHADOW_GROW, CURSOR_SHADOW_SHIFT,
    DOT_RADIUS,
};
use glyphon::{
    fontdb, Attrs, Buffer as TextBuffer, Cache as GlyphCache, Color as GlyphColor, Family,
    FontSystem, Metrics, Resolution, Shaping, Style, SwashCache, TextArea, TextAtlas, TextBounds,
    TextRenderer, Viewport, Weight,
};
use rayon::prelude::*;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use vuoom_project::{Color, PointerLook};

const FONT_ANTON: &[u8] = include_bytes!("../../../assets/fonts/Anton-Regular.ttf");
const FONT_BEBAS: &[u8] = include_bytes!("../../../assets/fonts/BebasNeue-Regular.ttf");
const FONT_POPPINS: &[u8] = include_bytes!("../../../assets/fonts/Poppins-Bold.ttf");
const FONT_MARKER: &[u8] = include_bytes!("../../../assets/fonts/PermanentMarker-Regular.ttf");
const FONT_SHRIKHAND: &[u8] = include_bytes!("../../../assets/fonts/Shrikhand-Regular.ttf");

/// Load the bundled display fonts into the glyphon font DB zero-copy so text annotations can
/// be rendered by family name (matching the `@font-face` set the web UI previews with).
fn load_bundled_fonts(font_system: &mut FontSystem) {
    let db = font_system.db_mut();
    for data in [
        FONT_ANTON,
        FONT_BEBAS,
        FONT_POPPINS,
        FONT_MARKER,
        FONT_SHRIKHAND,
    ] {
        db.load_font_source(fontdb::Source::Binary(Arc::new(data)));
    }
}

#[derive(Clone, PartialEq, Eq)]
struct LabelKey {
    text: String,
    font: String,
    font_px_bits: u32,
    bold: bool,
    italic: bool,
}

impl LabelKey {
    fn matches(&self, label: &crate::scene::ResolvedText) -> bool {
        self.font_px_bits == (label.font_px as f32).to_bits()
            && self.bold == label.bold
            && self.italic == label.italic
            && self.font == label.font
            && self.text == label.text
    }

    fn from_label(label: &crate::scene::ResolvedText) -> Self {
        Self {
            text: label.text.clone(),
            font: label.font.clone(),
            font_px_bits: (label.font_px as f32).to_bits(),
            bold: label.bold,
            italic: label.italic,
        }
    }
}

#[derive(Clone, PartialEq)]
struct CaptionKey {
    text: String,
    font_px: f64,
    max_w: f64,
    center_x: f64,
    edge_y: f64,
    from_top: bool,
}

impl CaptionKey {
    fn matches(&self, c: &ResolvedCaption) -> bool {
        self.font_px == c.font_px
            && self.max_w == c.max_w
            && self.center_x == c.center_x
            && self.edge_y == c.edge_y
            && self.from_top == c.from_top
            && self.text == c.text
    }
}

const MAX_LABEL_CACHE: usize = 64;
/// Throttle `glyphon::TextAtlas::trim()` to every 60 text frames (always invalidating
/// `last_text_key` when trimmed so active glyphs are re-marked on the next prepare).
const ATLAS_TRIM_INTERVAL: u32 = 60;

#[derive(Clone, PartialEq, Eq)]
struct TextAreaSig {
    label_idx: usize,
    left_bits: u32,
    top_bits: u32,
    rgba: [u8; 4],
}

#[derive(Clone, PartialEq, Eq)]
struct PreparedTextKey {
    out_w: u32,
    out_h: u32,
    label_cache_gen: u64,
    areas: Vec<TextAreaSig>,
    caption_gen: Option<u64>,
}

struct TextState {
    font_system: FontSystem,
    swash_cache: SwashCache,
    atlas: TextAtlas,
    viewport: Viewport,
    renderer: TextRenderer,
    label_cache: Vec<(LabelKey, TextBuffer, LabelSize)>,
    label_cache_gen: u64,
    caption_cache: Option<(CaptionKey, CaptionText)>,
    caption_gen: u64,
    last_text_key: Option<PreparedTextKey>,
    frames_since_trim: u32,
}

/// Rendering quality preset: interactive [`RenderQuality::Preview`] skips expensive motion
/// blur and uses a lighter 4-tap mip-assisted area filter for snappy scrubbing, while
/// [`RenderQuality::Export`] (the default) uses full cinematic quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderQuality {
    /// Low-latency interactive preview (no motion blur, 4-tap area filter + mipmaps).
    Preview,
    /// Full cinematic export quality (default): IGN-jittered adaptive motion blur,
    /// anti-ringed Catmull-Rom upscale, linear-light area filtering + mipmaps.
    #[default]
    Export,
}

/// The backdrop fill for the area behind/around the framed recording.
///
/// Colors are straight sRGB RGBA; the compositor converts stops to linear light before
/// interpolating gradients and blending shadows/rounded corners.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BgFill {
    /// Flat solid color (straight sRGB RGBA).
    Solid([f32; 4]),
    /// Linear 2-stop gradient along unit vector `dir` in output UV space (0..1, y down).
    Gradient {
        color: [f32; 4],
        color2: [f32; 4],
        dir: [f32; 2],
    },
    /// Backdrop picture uploaded via [`Compositor::set_backdrop_image`].
    Image,
    /// Blurred copy of the recording itself sampled from high mip levels of `src_tex`.
    Blur { radius: f32 },
}

impl BgFill {
    /// A flat solid fill.
    #[must_use]
    pub fn solid(color: [f32; 4]) -> Self {
        Self::Solid(color)
    }

    /// A linear 2-stop gradient along unit vector `dir`.
    #[must_use]
    pub fn gradient(color: [f32; 4], color2: [f32; 4], dir: [f32; 2]) -> Self {
        Self::Gradient { color, color2, dir }
    }

    /// A blurred copy of the recording itself as its backdrop.
    #[must_use]
    pub fn blur(radius: f32) -> Self {
        Self::Blur { radius }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    out_size: [f32; 2],
    src_min: [f32; 2],
    src_size: [f32; 2],
    dst_min: [f32; 2],
    dst_size: [f32; 2],
    corner_px: f32,
    /// 0.0 = Export (full), 1.0 = Preview (fast), 2.0 = Software (single-tap).
    quality: f32,
    /// Backdrop stop 0 (linear RGB, straight A).
    bg: [f32; 4],
    /// Backdrop stop 1 (linear RGB, straight A); == `bg` for a solid fill.
    bg2: [f32; 4],
    bg_dir: [f32; 2],
    /// Highest valid mip index in `src_tex` (0.0 = only mip 0 valid).
    use_mips: f32,
    /// 1.0 when `bg_tex` has a valid mipmap chain.
    bg_use_mips: f32,
    /// Motion blur shutter-open crop (`t - dt/2`; equal to `src_*` when still).
    prev_min: [f32; 2],
    prev_size: [f32; 2],
    /// 1.0 = smear from `prev_*` to `src_*`; 0.0 = one sample.
    blur: f32,
    /// 0.0 = Solid/Gradient, 1.0 = Image (`bg_tex`), 2.0 = Blur (`src_tex` mips).
    bg_mode: f32,
    /// The picture's visible UV extent, so it covers the frame (centered).
    bg_scale: [f32; 2],
    /// The recording's shadow on the backdrop: offset x, y and blur (pixels), strength.
    shadow: [f32; 4],
    /// Linear RGB shadow tint in `.xyz`; `framed` flag (1.0 when padded or rounded) in `.w`.
    shadow_color: [f32; 4],
    /// Samples across and down per output pixel (see [`area_taps`]).
    taps: [f32; 2],
    /// Source texture dimensions (pixels).
    src_dims: [f32; 2],
    /// Symmetric sample offsets and weights along X and Y (see area_kernel).
    kernel_x: [f32; 4],
    kernel_y: [f32; 4],
    /// Rects (x, y, w, h in output pixels) where the picture shows as blocks.
    mosaic: [[f32; 4]; MAX_MOSAICS],
    mosaic_count: f32,
    mosaic_px: f32,
    /// Target mip LOD (4..5) for `BgFill::Blur`.
    bg_blur_lod: f32,
    _pad4: f32,
}

const _: () = assert!(std::mem::size_of::<Uniforms>() == 352);

/// Lightweight GPU linear-light mipmap downsample shader (`Bgra8UnormSrgb` -> `Bgra8UnormSrgb`).
/// Hardware TMU decodes sRGB -> linear before bilinear 2x2 filtering and ROP encodes linear -> sRGB.
const MIP_BLIT_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vid: u32) -> VsOut {
    var corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = corners[vid];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = vec2<f32>(xy.x * 0.5 + 0.5, -xy.y * 0.5 + 0.5);
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    return textureSampleLevel(src_tex, src_samp, in.uv, 0.0);
}
"#;

/// GPU linear-light mipmap blit pipeline (present whenever `Bgra8UnormSrgb` supports
/// `RENDER_ATTACHMENT` + linear filtering on the active adapter).
struct MipBlitPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
}

/// Cap mip chain depth at 8 levels (covers up to 128x downscaling with minimal pass overhead).
const MAX_MIP_LEVELS: u32 = 8;

fn mip_count_for(w: u32, h: u32, enabled: bool) -> u32 {
    if !enabled || (w <= 1 && h <= 1) {
        return 1;
    }
    (w.max(h).ilog2() + 1).min(MAX_MIP_LEVELS)
}

fn build_mip_passes(
    device: &wgpu::Device,
    mip_blit: &MipBlitPipeline,
    sampler: &wgpu::Sampler,
    tex: &wgpu::Texture,
    mip_levels: u32,
) -> Vec<(wgpu::TextureView, wgpu::BindGroup)> {
    let mut passes = Vec::with_capacity(mip_levels.saturating_sub(1) as usize);
    if mip_levels <= 1 {
        return passes;
    }
    let views: Vec<wgpu::TextureView> = (0..mip_levels)
        .map(|lvl| {
            tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("vuoom-mip-level"),
                base_mip_level: lvl,
                mip_level_count: Some(1),
                ..Default::default()
            })
        })
        .collect();
    for lvl in 1..mip_levels as usize {
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vuoom-mip-blit-bg"),
            layout: &mip_blit.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[lvl - 1]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        passes.push((views[lvl].clone(), bg));
    }
    passes
}

fn encode_mip_passes(
    encoder: &mut wgpu::CommandEncoder,
    mip_blit: &MipBlitPipeline,
    passes: &[(wgpu::TextureView, wgpu::BindGroup)],
) {
    for (dst_view, bg) in passes {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("vuoom-mip-blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&mip_blit.pipeline);
        pass.set_bind_group(0, bg, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// Spare capacity left on a composited frame's buffer, for a trailer appended in place.
const READBACK_SPARE: usize = 64;

/// A mosaic block's side, as a fraction of the output's height: coarse enough that text
/// under it can't be read.
const MOSAIC_CELL: f32 = 0.022;

/// Finished frames kept to be filled again (see [`Compositor::recycle`]), bounded by both
/// count and total bytes (`SPARE_BYTES_CAP`) so 4K frames don't pin excess RAM on 8 GB PCs.
const SPARE_FRAMES: usize = 4;
const SPARE_BYTES_CAP: usize = 64 * 1024 * 1024;

/// Coordinates exclusive access to the two GPU readback staging slots so concurrent
/// single-frame previews/estimates and `ExportStream` never collide on the same staging buffer.
struct ReadbackSlotPool {
    busy: Mutex<[bool; 2]>,
    ready: Condvar,
}

struct SlotLease {
    pool: Arc<ReadbackSlotPool>,
    slot: usize,
}

impl ReadbackSlotPool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            busy: Mutex::new([false, false]),
            ready: Condvar::new(),
        })
    }

    fn acquire(self: &Arc<Self>, preferred: usize) -> SlotLease {
        let p = preferred & 1;
        let alt = p ^ 1;
        let mut busy = self.busy.lock().expect("readback slot pool poisoned");
        let slot = loop {
            if !busy[p] {
                busy[p] = true;
                break p;
            }
            if !busy[alt] {
                busy[alt] = true;
                break alt;
            }
            busy = self.ready.wait(busy).expect("readback slot pool poisoned");
        };
        SlotLease {
            pool: Arc::clone(self),
            slot,
        }
    }
}

impl SlotLease {
    fn buffer<T>(&self, slots: &mut [Option<Arc<T>>; 2], make: impl FnOnce() -> T) -> Arc<T> {
        Arc::clone(slots[self.slot].get_or_insert_with(|| Arc::new(make())))
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.pool.busy.lock() {
            busy[self.slot] = false;
            self.pool.ready.notify_one();
        }
    }
}

/// Most samples per axis the composite shader takes for one output pixel.
const MAX_TAPS: f64 = 4.0;
/// The most per axis while motion blur is on: the shader is already taking a dozen samples
/// along the camera's path, and the smear hides what a coarser average misses.
const MAX_TAPS_BLURRED: f64 = 2.0;

/// How many samples, across and down, cover the source pixels behind one output pixel when
/// `crop` (a normalized part) of a `src`-pixel-wide axis is drawn `dst` pixels wide.
fn area_taps(crop: f64, src: u32, dst: f64, max: f64) -> f32 {
    let footprint = crop * f64::from(src) / dst.max(1e-6);
    let raw: f64 = if footprint <= 1.03 {
        1.0
    } else if footprint <= 1.15 {
        2.0
    } else {
        4.0
    };
    raw.min(max) as f32
}

/// How far out the sharpening samples sit (in output pixels), and what each takes away: the
/// value of a Lanczos-2 kernel at that distance.
const LOBE_AT: f32 = 1.08;
const LOBE: f32 = 0.047;

/// Sample offsets (in output pixels) and weights along one axis, for `span` recording pixels
/// behind each output pixel: `[outer offset, inner offset, outer weight, inner weight]`, each
/// pair mirrored about the pixel's center.
///
/// The inner pair, a quarter pixel out, averages everything the pixel covers, so fine lines
/// keep an even weight at any reduction (one sample in the middle lets some through and drops
/// others). The outer pair takes back a little from the neighbors, which keeps text crisp.
/// Both ease in, so nothing jumps while a zoom sweeps through these sizes.
fn area_kernel(taps: u32, span: f64) -> [f32; 4] {
    let ramp = |lo: f64, hi: f64| ((span - lo) / (hi - lo)).clamp(0.0, 1.0) as f32;
    match taps {
        1 => [0.0, 0.0, 1.0, 0.0],
        2 => [0.25 * ramp(1.03, 1.15), 0.0, 0.5, 0.0],
        _ => {
            let lobe = LOBE * ramp(1.15, 1.4);
            [LOBE_AT, 0.25, -lobe, 0.5 + lobe]
        }
    }
}

/// Map a `BgFill::Blur { radius }` parameter (either normalized `0..=1` or pixel radius)
/// into the high mip level range (`4..=5.5`) of `src_tex`.
fn blur_lod_for_radius(radius: f32) -> f32 {
    if !radius.is_finite() || radius <= 0.0 {
        4.5
    } else if radius <= 1.0 {
        4.0 + radius
    } else {
        radius.log2().clamp(4.0, 5.5)
    }
}

#[inline]
fn srgb_f32_to_linear(v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn srgb_rgba_to_linear(c: [f32; 4]) -> [f32; 4] {
    [
        srgb_f32_to_linear(c[0]),
        srgb_f32_to_linear(c[1]),
        srgb_f32_to_linear(c[2]),
        c[3].clamp(0.0, 1.0),
    ]
}

/// A webcam frame for the scene's bubble.
#[derive(Debug, Clone, Copy)]
pub struct CameraImage<'a> {
    /// BGRA pixels, top row first.
    pub bgra: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Optional caller-assigned frame identity (e.g. camera track index). When equal to
    /// the previously uploaded frame of the same dimensions, GPU texture upload and mipmap
    /// regeneration are skipped.
    pub frame_id: Option<u64>,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CameraUniforms {
    out_size: [f32; 2],
    rect_min: [f32; 2],
    rect_size: [f32; 2],
    uv_min: [f32; 2],
    uv_size: [f32; 2],
    radius: f32,
    shadow: f32,
    cam_dims: [f32; 2],
    use_mips: f32,
    _pad: f32,
}

const _: () = assert!(std::mem::size_of::<CameraUniforms>() == 64);

/// The webcam texture, mip chain, and bind group, rebuilt when the camera's frame size changes.
struct CameraCache {
    width: u32,
    height: u32,
    tex: wgpu::Texture,
    mip_levels: u32,
    mip_passes: Vec<(wgpu::TextureView, wgpu::BindGroup)>,
    frame_id: Option<u64>,
    mips_valid: bool,
    ubuf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// The part of a `w`×`h` camera frame that fills a bubble of width over height `aspect`
/// (a centered crop), as texture-space `(min, size)`. Mirrored, it runs right to left.
fn camera_crop(w: u32, h: u32, aspect: f64, mirror: bool) -> ([f32; 2], [f32; 2]) {
    let frame = f64::from(w) / f64::from(h.max(1));
    let (sw, sh) = if frame > aspect {
        (aspect / frame, 1.0)
    } else {
        (1.0, frame / aspect)
    };
    let x = (1.0 - sw) / 2.0;
    let y = (1.0 - sh) / 2.0;
    let (x, uw) = if mirror { (x + sw, -sw) } else { (x, sw) };
    ([x as f32, y as f32], [uw as f32, sh as f32])
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ShapeUniforms {
    out_size: [f32; 2],
    _pad: [f32; 2],
}

const _: () = assert!(std::mem::size_of::<ShapeUniforms>() == 16);

/// `shaders/sprite.wgsl`'s uniforms: a textured rect faded as one, with an optional shadow.
#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct SpriteUniforms {
    out_size: [f32; 2],
    rect_min: [f32; 2],
    rect_size: [f32; 2],
    shadow_shift: [f32; 2],
    shadow_blur: f32,
    shadow_alpha: f32,
    opacity: f32,
    _pad: f32,
}

const _: () = assert!(std::mem::size_of::<SpriteUniforms>() == 48);

/// 9-tap Vogel-disk Gaussian shadow offsets and normalized weights (must match `sprite.wgsl`).
const VOGEL_9: [[f32; 3]; 9] = [
    [0.000_000, 0.000_000, 0.232_123],
    [-0.260_699, 0.238_822, 0.185_354],
    [0.043_713, -0.498_086, 0.148_008],
    [0.372_591, 0.485_979, 0.118_187],
    [-0.696_298, -0.123_165, 0.094_374],
    [0.667_047, -0.424_321, 0.075_359],
    [-0.224_824, 0.836_334, 0.060_176],
    [-0.431_139, -0.830_132, 0.048_051],
    [0.939_321, 0.343_039, 0.038_370],
];

/// The longest side the pointer picture is kept at: sharp on a zoomed-in 4K export, and
/// mipmapped below that, since it is mostly drawn far smaller.
const POINTER_MAX: u32 = 512;

/// The user's pointer picture on the GPU, mipmapped, with its sprite uniforms.
struct PointerSprite {
    _tex: wgpu::Texture,
    /// Its size at full resolution (after any shrinking to [`POINTER_MAX`]).
    width: u32,
    height: u32,
    /// CPU-side premultiplied BGRA mip chain (same data uploaded to `_tex`), reused by the
    /// plain-1:1 CPU cursor fast path so custom OS cursor sprites avoid GPU upload/readback.
    levels: Vec<(Vec<u8>, u32, u32)>,
    ubuf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[inline]
fn srgb_u8_to_linear(v: u8) -> f32 {
    let x = f32::from(v) * (1.0 / 255.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb_f32(lin: f32) -> f32 {
    if lin <= 0.0 {
        return 0.0;
    }
    if lin >= 1.0 {
        return 1.0;
    }
    if lin <= 0.003_130_8 {
        lin * 12.92
    } else {
        (1.055 * lin.powf(1.0 / 2.4) - 0.055).clamp(0.0, 1.0)
    }
}

/// Premultiply straight BGRA pixels by their alpha, so filtering never bleeds the color of
/// fully transparent pixels (often black) into the edges.
#[cfg(test)]
fn premultiply(px: &mut [u8]) {
    for p in px.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        for c in &mut p[..3] {
            *c = ((u32::from(*c) * a + 127) / 255) as u8;
        }
    }
}

/// Half the size of a `w`×`h` premultiplied linear-light `f32` BGRA picture by averaging each
/// 2×2 block (dropping an odd last row/column, matching GPU mip sizing). Never below 1×1.
fn halve_linear(px: &[[f32; 4]], w: u32, h: u32) -> (Vec<[f32; 4]>, u32, u32) {
    let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
    let (wu, hu) = (w as usize, h as usize);
    let mut out = Vec::with_capacity(nw as usize * nh as usize);
    for y in 0..nh as usize {
        let rows = [(y * 2).min(hu - 1), (y * 2 + 1).min(hu - 1)];
        for x in 0..nw as usize {
            let cols = [(x * 2).min(wu - 1), (x * 2 + 1).min(wu - 1)];
            let mut acc = [0.0f32; 4];
            for row in rows {
                for col in cols {
                    let p = px[row * wu + col];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                    acc[3] += p[3];
                }
            }
            out.push([acc[0] * 0.25, acc[1] * 0.25, acc[2] * 0.25, acc[3] * 0.25]);
        }
    }
    (out, nw, nh)
}

/// Encode a premultiplied linear-light `f32` BGRA mip level to premultiplied `Bgra8Unorm`
/// bytes for `sprite.wgsl` (`PREMULTIPLIED_ALPHA_BLENDING` into `Rgba8Unorm`).
/// Unpremultiplying in linear light, converting linear -> sRGB, and scaling by alpha preserves
/// optical luminance across mip levels (no mipmap darkening) while keeping translucent edges
/// and drop shadows fringe-free over both light and dark backgrounds.
fn encode_linear_premul_bgra8(px: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(px.len() * 4);
    for &p in px {
        let a = p[3].clamp(0.0, 1.0);
        if a <= 1e-6 {
            out.extend_from_slice(&[0, 0, 0, 0]);
        } else {
            let inv_a = 1.0 / a;
            let b = (linear_to_srgb_f32(p[0] * inv_a) * a * 255.0 + 0.5) as u8;
            let g = (linear_to_srgb_f32(p[1] * inv_a) * a * 255.0 + 0.5) as u8;
            let r = (linear_to_srgb_f32(p[2] * inv_a) * a * 255.0 + 0.5) as u8;
            let au = (a * 255.0 + 0.5) as u8;
            out.extend_from_slice(&[b, g, r, au]);
        }
    }
    out
}

/// Convert a straight-alpha BGRA picture into a linear-light premultiplied mip chain from
/// its full size (shrunk until its longest side fits `max`) down to 1×1.
fn mip_chain_linear(
    straight_bgra: &[u8],
    mut w: u32,
    mut h: u32,
    max: u32,
) -> Vec<(Vec<u8>, u32, u32)> {
    let px_count = w as usize * h as usize;
    let mut cur: Vec<[f32; 4]> = straight_bgra[..px_count * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let a = f32::from(p[3]) * (1.0 / 255.0);
            [
                srgb_u8_to_linear(p[0]) * a,
                srgb_u8_to_linear(p[1]) * a,
                srgb_u8_to_linear(p[2]) * a,
                a,
            ]
        })
        .collect();
    while w.max(h) > max {
        (cur, w, h) = halve_linear(&cur, w, h);
    }
    let mut levels = vec![(encode_linear_premul_bgra8(&cur), w, h)];
    while w > 1 || h > 1 {
        (cur, w, h) = halve_linear(&cur, w, h);
        levels.push((encode_linear_premul_bgra8(&cur), w, h));
    }
    levels
}

/// Where the pointer picture goes for `c`: as tall as the drawn pointer, its own width
/// for that height, its hotspot on the point; with its shadow when the pointer has one.
fn picture_uniforms(c: &ResolvedCursor, pic: (u32, u32), out: (u32, u32)) -> SpriteUniforms {
    let h = cursor_scale(c);
    let w = h * f64::from(pic.0) / f64::from(pic.1.max(1));
    let [hx, hy] = c.hotspot.map(f64::from);
    SpriteUniforms {
        out_size: [out.0 as f32, out.1 as f32],
        rect_min: [(c.x - hx * w) as f32, (c.y - hy * h) as f32],
        rect_size: [w as f32, h as f32],
        shadow_shift: [(0.03 * h) as f32, (0.06 * h) as f32],
        shadow_blur: (0.05 * h).max(1.0) as f32,
        shadow_alpha: if c.shadow { 0.35 } else { 0.0 },
        opacity: c.group_opacity() as f32,
        _pad: 0.0,
    }
}

/// Bounded `256×256` local cursor render target (256 KB vs 33 MB full-4K layer — 128× less
/// VRAM and fillrate) used for multi-part vector cursors and translucent vector cursors.
const POINTER_LAYER_SIZE: u32 = 256;

/// Compute the tight local `256×256` cursor transform and `SpriteUniforms` for rendering a
/// vector cursor into the bounded local [`PointerLayer`].
///
/// When `use_sprite_shadow` is true (multi-part vector cursors), per-part shadow polygons
/// are omitted and `sprite.wgsl` casts one unified 9-tap Vogel-disk Gaussian shadow from
/// the composited silhouette, eliminating shadow overlap blotches.
fn local_pointer_mapping(
    c: ResolvedCursor,
    out: (u32, u32),
    use_sprite_shadow: bool,
) -> (ResolvedCursor, SpriteUniforms) {
    let scale = cursor_scale(&c).max(1.0);
    let shadow_feather = (0.045 * scale).max(1.5);
    let (min_dx, min_dy, max_dx, max_dy) = match c.look {
        PointerLook::Dot => {
            let shift_max = CURSOR_SHADOW_SHIFT[0]
                .abs()
                .max(CURSOR_SHADOW_SHIFT[1].abs());
            let r = (DOT_RADIUS + CURSOR_SHADOW_GROW + shift_max) * scale + shadow_feather + 4.0;
            (-r, -r, r, r)
        }
        PointerLook::Classic | PointerLook::Image => {
            if pointer_parts(c.shape).is_some() {
                let ext = 1.15 * scale + 4.0;
                (-ext, -ext, ext, ext)
            } else {
                let pad = shadow_feather + 4.0;
                (
                    -0.25 * scale - pad,
                    -0.25 * scale - pad,
                    0.85 * scale + pad,
                    1.15 * scale + pad,
                )
            }
        }
    };
    // Snap box origin to whole output pixels so `k == 1.0` lands 1:1 on output pixel centers.
    let box_min_x = (c.x + min_dx).floor();
    let box_min_y = (c.y + min_dy).floor();
    let span_x = (c.x + max_dx).ceil() - box_min_x;
    let span_y = (c.y + max_dy).ceil() - box_min_y;
    let max_span = span_x.max(span_y).max(1.0);
    let layer_dim = f64::from(POINTER_LAYER_SIZE);
    let k = (layer_dim / max_span).min(1.0);
    let local_c = ResolvedCursor {
        x: (c.x - box_min_x) * k,
        y: (c.y - box_min_y) * k,
        size: c.size * k,
        ..c
    };
    let rect_side = (layer_dim / k) as f32;
    let (shadow_shift, shadow_blur, shadow_alpha) = if use_sprite_shadow && c.shadow {
        (
            [
                (CURSOR_SHADOW_SHIFT[0] * scale) as f32,
                (CURSOR_SHADOW_SHIFT[1] * scale) as f32,
            ],
            shadow_feather as f32,
            0.28_f32,
        )
    } else {
        ([0.0, 0.0], 0.0, 0.0)
    };
    let uniforms = SpriteUniforms {
        out_size: [out.0 as f32, out.1 as f32],
        rect_min: [box_min_x as f32, box_min_y as f32],
        rect_size: [rect_side, rect_side],
        shadow_shift,
        shadow_blur,
        shadow_alpha,
        opacity: c.group_opacity() as f32,
        _pad: 0.0,
    };
    (local_c, uniforms)
}

/// Lazily-allocated bounded `256×256` local cursor layer for fading translucent vector
/// cursors as one and giving multi-part cursors a clean unified shadow.
struct PointerLayer {
    _tex: wgpu::Texture,
    view: wgpu::TextureView,
    /// Constant `[256.0, 256.0]` shape uniform buffer for drawing into this local layer.
    _shape_ubuf: wgpu::Buffer,
    shape_bind_group: wgpu::BindGroup,
    ubuf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

/// Source-size-keyed GPU texture and linear-light mip chain, decoupled from output target
/// dimensions so switching between scrub/HiDPI/export output widths never reallocates
/// `src_tex`, re-uploads 33 MB, or rebuilds mipmaps.
struct SourceCache {
    src_w: u32,
    src_h: u32,
    generation: u64,
    src_tex: wgpu::Texture,
    src_view: wgpu::TextureView,
    src_mip_levels: u32,
    src_mip_passes: Vec<(wgpu::TextureView, wgpu::BindGroup)>,
    /// Number of mip levels currently valid for the uploaded mip 0 frame (`1..=src_mip_levels`).
    valid_mips: u32,
    /// The pixels now in `src_tex`, when the caller named them.
    source_id: Option<u64>,
}

/// Output-size-keyed GPU render target, readback staging pair, and vertex buffers.
/// Held in a 2-slot LRU array inside [`CacheState`] so preview scrub vs settled HiDPI or
/// estimate sizes stay warm concurrently.
struct TargetCache {
    out_w: u32,
    out_h: u32,
    last_used: u64,
    ubuf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// Source & backdrop generations that `bind_group` was built with.
    source_generation: u64,
    backdrop_generation: u64,
    /// Constant `[out_w, out_h]` shape uniforms uploaded once when this target is created.
    _shape_ubuf: wgpu::Buffer,
    shape_bind_group: wgpu::BindGroup,
    /// Reusable CPU scratch vertex buffers to eliminate per-frame heap allocations.
    shape_verts: Vec<ShapeVertex>,
    layer_verts: Vec<ShapeVertex>,
    /// Growable vertex buffers reused across frames to avoid per-frame GPU allocations.
    shape_vbuf: Option<(wgpu::Buffer, u64)>,
    layer_vbuf: Option<(wgpu::Buffer, u64)>,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    /// Double-buffered readback staging buffers so `ExportStream` can overlap GPU render +
    /// readback of frame N+1 with CPU encode of frame N.
    readback: [Option<Arc<wgpu::Buffer>>; 2],
    /// `bytes_per_row` of `readback`, rounded up to `COPY_BYTES_PER_ROW_ALIGNMENT` (256).
    padded_bpr: u32,
}

/// Decoupled GPU cache state: one source texture cache + a 2-slot LRU output target cache
/// + one shared bounded `256×256` local cursor layer.
#[derive(Default)]
struct CacheState {
    source: Option<SourceCache>,
    source_gen_counter: u64,
    targets: [Option<TargetCache>; 2],
    lru_tick: u64,
    pointer_layer: Option<PointerLayer>,
}

const GPU_FAILURE: &str = "The graphics card stopped responding. Try again.";
const SIZE_FAILURE: &str = "This picture is too large for the graphics card. Try a smaller size.";
const FRAME_FAILURE: &str = "A frame of this recording is damaged.";
const TEXT_FAILURE: &str =
    "The text is too large for the graphics card. Try a smaller text or output size.";
const VERTEX_FAILURE: &str = "There are too many drawings on screen at once.";

fn frame_fits(limits: &wgpu::Limits, w: u32, h: u32) -> bool {
    if w == 0 || h == 0 || w.max(h) > limits.max_texture_dimension_2d {
        return false;
    }
    let Some(stride) = w
        .checked_mul(4)
        .and_then(|n| n.checked_next_multiple_of(256))
    else {
        return false;
    };
    let bytes = u64::from(stride) * u64::from(h);
    bytes <= limits.max_buffer_size && bytes <= (isize::MAX as u64 - READBACK_SPARE as u64)
}

fn vertices_fit(count: usize, max: u64) -> bool {
    u32::try_from(count).is_ok() && count as u64 <= max / size_of::<ShapeVertex>() as u64
}

#[derive(Default)]
struct RenderFailures {
    first: Mutex<Option<&'static str>>,
    lost: AtomicBool,
}

impl RenderFailures {
    fn record(&self, message: &'static str) {
        self.first.lock().unwrap().get_or_insert(message);
    }

    fn device_failed(&self) {
        self.lost.store(true, Ordering::Release);
        self.record(GPU_FAILURE);
    }

    fn take(&self) -> Option<String> {
        self.first.lock().unwrap().take().map(String::from)
    }

    fn text_failed<T>(&self, key: &mut Option<T>) {
        *key = None;
        self.record(TEXT_FAILURE);
    }

    fn mapped(&self, status: u8) -> bool {
        if status != 1 || self.lost.load(Ordering::Acquire) {
            self.record(GPU_FAILURE);
            return false;
        }
        true
    }
}

/// A headless GPU compositor.
pub struct Compositor {
    failures: Arc<RenderFailures>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    mip_blit: Option<MipBlitPipeline>,
    shape_pipeline: wgpu::RenderPipeline,
    shape_bind_group_layout: wgpu::BindGroupLayout,
    camera_pipeline: wgpu::RenderPipeline,
    camera_bind_group_layout: wgpu::BindGroupLayout,
    /// Textured rects faded as one: the pointer picture and the bounded pointer layer.
    sprite_pipeline: wgpu::RenderPipeline,
    sprite_bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Trilinear, for the mipmapped source, backdrop, camera, and pointer textures.
    mip_sampler: wgpu::Sampler,
    /// The user's pointer picture, when one is set.
    pointer: Mutex<Option<PointerSprite>>,
    text: Mutex<TextState>,
    /// Decoupled source + 2-slot LRU target caches for the hot `composite_scene` path.
    cache: Mutex<CacheState>,
    /// The webcam bubble's texture, sized to the camera frames.
    camera_cache: Mutex<Option<CameraCache>>,
    /// The picture behind the framed recording, for picture backdrops.
    backdrop: Mutex<Backdrop>,
    /// The GPU in use (name, graphics API, type, driver), for diagnostics.
    adapter: String,
    /// True when the chosen adapter is a CPU software rasterizer (e.g. WARP/llvmpipe).
    is_software: bool,
    /// Finished frames to fill again (see [`Compositor::recycle`]).
    spare_frames: Mutex<Vec<Vec<u8>>>,
    /// Exclusive leases for the two readback staging slots.
    readback_slots: Arc<ReadbackSlotPool>,
}

/// A backdrop placeholder: one opaque black pixel.
const BLANK_BACKDROP: [u8; 4] = [0, 0, 0, 255];

/// The picture behind the framed recording when the backdrop is an image (the black
/// placeholder otherwise). `generation` changes with each new picture, so the composite
/// bind group knows to rebind.
struct Backdrop {
    _tex: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    has_mips: bool,
    generation: u64,
}

/// Upload a BGRA picture (top row first) as a linear-light mipmapped `Bgra8UnormSrgb`
/// backdrop texture so scaled wallpapers never shimmer.
fn make_backdrop(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    mip_blit: Option<&MipBlitPipeline>,
    sampler: &wgpu::Sampler,
    bgra: &[u8],
    (width, height): (u32, u32),
    generation: u64,
) -> Backdrop {
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let mip_levels = mip_count_for(width, height, mip_blit.is_some());
    let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
    if mip_levels > 1 {
        usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
    }
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("vuoom-backdrop"),
        size,
        mip_level_count: mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8UnormSrgb,
        usage,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &bgra[..width as usize * height as usize * 4],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        size,
    );
    if mip_levels > 1 {
        if let Some(blit) = mip_blit {
            let passes = build_mip_passes(device, blit, sampler, &tex, mip_levels);
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("vuoom-backdrop-mips"),
            });
            encode_mip_passes(&mut encoder, blit, &passes);
            queue.submit(Some(encoder.finish()));
        }
    }
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    Backdrop {
        _tex: tex,
        view,
        width,
        height,
        has_mips: mip_levels > 1,
        generation,
    }
}

/// The part of a `pic` (width, height) picture that covers a `frame` (width, height) output,
/// centered and cropped on its long side, as a UV extent.
fn cover_scale(frame: (u32, u32), pic: (u32, u32)) -> [f32; 2] {
    let aspect = |(w, h): (u32, u32)| f64::from(w) / f64::from(h.max(1));
    let (f, p) = (aspect(frame), aspect(pic));
    if f > p {
        [1.0, (p / f) as f32]
    } else {
        [(f / p) as f32, 1.0]
    }
}

/// "NVIDIA GeForce RTX 3060 (Dx12, DiscreteGpu, driver 560.94)".
fn describe_adapter(info: &wgpu::AdapterInfo) -> String {
    let driver = format!("{} {}", info.driver, info.driver_info);
    let driver = match driver.trim() {
        "" => "unknown",
        d => d,
    };
    format!(
        "{} ({:?}, {:?}, driver {driver})",
        info.name, info.backend, info.device_type
    )
}

fn software_last(kind: wgpu::DeviceType) -> bool {
    kind == wgpu::DeviceType::Cpu
}

async fn open_adapter(
    adapter: &wgpu::Adapter,
) -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    let info = adapter.get_info();
    // Everything the GPU can do on texture and buffer size: the defaults stop at 8192
    // pixels a side, under a framed 8K take or a very wide multi-monitor region.
    let most = adapter.limits();
    let limits = wgpu::Limits {
        max_texture_dimension_2d: most.max_texture_dimension_2d,
        max_buffer_size: most.max_buffer_size,
        ..wgpu::Limits::default()
    };
    match adapter
        .request_device(&wgpu::DeviceDescriptor {
            required_limits: limits,
            ..wgpu::DeviceDescriptor::default()
        })
        .await
    {
        Ok((device, queue)) => Some((adapter.clone(), device, queue)),
        Err(e) => {
            eprintln!("Could not open {}: {e}", describe_adapter(&info));
            None
        }
    }
}

async fn pick_device() -> Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
    let primary_backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
    let primary = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: primary_backends,
        ..Default::default()
    });
    let opts = wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: None,
    };
    let best = primary.request_adapter(&opts).await.ok();
    if let Some(hw) = best
        .as_ref()
        .filter(|a| !software_last(a.get_info().device_type))
    {
        if let Some(pair) = open_adapter(hw).await {
            return Some(pair);
        }
    }

    // Enumerate only on failure: another GPU on the same backend can still work.
    let all = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
    let mut candidates = all.enumerate_adapters(wgpu::Backends::all());
    candidates.sort_by_key(|a| software_last(a.get_info().device_type));
    for adapter in candidates {
        if let Some(pair) = open_adapter(&adapter).await {
            return Some(pair);
        }
    }
    if let Some(cpu) = best.filter(|a| software_last(a.get_info().device_type)) {
        if let Some(pair) = open_adapter(&cpu).await {
            return Some(pair);
        }
    }
    let fallback = primary
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: true,
            compatible_surface: None,
        })
        .await
        .ok()?;
    open_adapter(&fallback).await
}

impl Compositor {
    /// Check the texture and padded transfer sizes before starting a render.
    pub fn check_size(&self, src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Result<(), String> {
        let limits = self.device.limits();
        if frame_fits(&limits, src_w, src_h) && frame_fits(&limits, out_w, out_h) {
            Ok(())
        } else {
            Err(SIZE_FAILURE.into())
        }
    }

    fn valid_frame(&self, pixels: &[u8], w: u32, h: u32) -> bool {
        if self.is_lost() {
            self.failures.record(GPU_FAILURE);
            return false;
        }
        if !frame_fits(&self.device.limits(), w, h) {
            self.failures.record(SIZE_FAILURE);
            return false;
        }
        if pixels.len() < w as usize * h as usize * 4 {
            self.failures.record(FRAME_FAILURE);
            return false;
        }
        true
    }

    /// Why the last frame came back empty. The `composite_*` functions return no pixels when a
    /// frame couldn't be drawn; a stream keeps its own (see [`ExportStream::take_failure`]).
    #[must_use]
    pub fn take_failure(&self) -> String {
        self.failures.take().unwrap_or_else(|| GPU_FAILURE.into())
    }

    /// A failed device must be replaced even after the error has been taken.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.failures.lost.load(Ordering::Acquire)
    }

    /// The GPU this compositor renders on (name, graphics API, type, driver).
    #[must_use]
    pub fn adapter(&self) -> &str {
        &self.adapter
    }

    /// Whether the chosen GPU adapter is a CPU software rasterizer.
    #[must_use]
    pub fn is_software(&self) -> bool {
        self.is_software
    }

    /// Hand back a frame [`Self::composite_scene`] or [`ExportStream`] returned, for its
    /// memory to be used again: a 4K frame is 33 MB, and a fresh allocation has every page
    /// faulted in by the OS. Bounded by both count and byte cap (`SPARE_BYTES_CAP`) so 4K
    /// exports don't pin excess RAM on 8 GB machines.
    pub fn recycle(&self, frame: Vec<u8>) {
        if let Ok(mut spare) = self.spare_frames.lock() {
            let cur_bytes: usize = spare.iter().map(Vec::capacity).sum();
            let cap = frame.capacity();
            if spare.len() < SPARE_FRAMES
                && (spare.is_empty() || cur_bytes.saturating_add(cap) <= SPARE_BYTES_CAP)
            {
                spare.push(frame);
            }
        }
    }

    /// Bring up a headless GPU compositor, or `None` if no adapter is available.
    #[must_use]
    pub fn new() -> Option<Self> {
        pollster::block_on(Self::new_async())
    }

    async fn new_async() -> Option<Self> {
        // Overlap OS font enumeration (`FontSystem::new`) with GPU adapter/device bring-up.
        let font_thread = std::thread::spawn(|| {
            let mut fs = FontSystem::new();
            load_bundled_fonts(&mut fs);
            fs
        });
        let (adapter, device, queue) = match pick_device().await {
            Some(a) => a,
            None => {
                let _ = font_thread.join();
                return None;
            }
        };
        let info = adapter.get_info();
        let is_software = info.device_type == wgpu::DeviceType::Cpu;
        let adapter_desc = describe_adapter(&info);
        let failures = Arc::new(RenderFailures::default());
        let lost = Arc::clone(&failures);
        device.set_device_lost_callback(move |_, _| lost.device_failed());
        let uncaptured = Arc::clone(&failures);
        device.on_uncaptured_error(Box::new(move |_| uncaptured.device_failed()));

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vuoom-composite"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/composite.wgsl").into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vuoom-composite-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vuoom-composite-pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vuoom-composite-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    // Opaque fullscreen composite: disable ROP read-modify-write blending.
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("vuoom-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        // ── GPU linear-light mipmap blit pipeline (Bgra8UnormSrgb -> Bgra8UnormSrgb) ──
        let srgb_features =
            adapter.get_texture_format_features(wgpu::TextureFormat::Bgra8UnormSrgb);
        let supports_srgb_mip_blit = srgb_features.allowed_usages.contains(
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        ) && srgb_features
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE);
        let mip_blit = supports_srgb_mip_blit.then(|| {
            let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("vuoom-mip-blit"),
                source: wgpu::ShaderSource::Wgsl(MIP_BLIT_WGSL.into()),
            });
            let mip_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("vuoom-mip-blit-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
            let mip_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("vuoom-mip-blit-pl"),
                bind_group_layouts: &[&mip_bgl],
                push_constant_ranges: &[],
            });
            let mip_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("vuoom-mip-blit-pipeline"),
                layout: Some(&mip_pl),
                vertex: wgpu::VertexState {
                    module: &mip_shader,
                    entry_point: Some("vs"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &mip_shader,
                    entry_point: Some("fs"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Bgra8UnormSrgb,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });
            MipBlitPipeline {
                pipeline: mip_pipeline,
                bind_group_layout: mip_bgl,
            }
        });

        // ── Anti-aliased shape pipeline (ripples, vector cursor, highlights, strokes, arrows) ──
        let shape_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vuoom-shapes"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/shapes.wgsl").into()),
        });
        let shape_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("vuoom-shapes-bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });
        let shape_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vuoom-shapes-pl"),
            bind_group_layouts: &[&shape_bind_group_layout],
            push_constant_ranges: &[],
        });
        let shape_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vuoom-shapes-pipeline"),
            layout: Some(&shape_pl),
            vertex: wgpu::VertexState {
                module: &shape_shader,
                entry_point: Some("vs"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<ShapeVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x2,
                        },
                        wgpu::VertexAttribute {
                            offset: 8,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                        wgpu::VertexAttribute {
                            offset: 24,
                            shader_location: 2,
                            format: wgpu::VertexFormat::Float32x2,
                        },
                        wgpu::VertexAttribute {
                            offset: 32,
                            shader_location: 3,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                    ],
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shape_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // ── Webcam bubble ──
        let camera_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vuoom-camera"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/camera.wgsl").into()),
        });
        let camera_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("vuoom-camera-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let camera_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vuoom-camera-pl"),
            bind_group_layouts: &[&camera_bind_group_layout],
            push_constant_ranges: &[],
        });
        let camera_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vuoom-camera-pipeline"),
            layout: Some(&camera_pl),
            vertex: wgpu::VertexState {
                module: &camera_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &camera_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // ── Textured rects: the pointer picture and the pointer layer ──
        let sprite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vuoom-sprite"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/sprite.wgsl").into()),
        });
        // Same bindings as the webcam bubble's: uniforms, a texture and its sampler.
        let sprite_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("vuoom-sprite-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let sprite_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vuoom-sprite-pl"),
            bind_group_layouts: &[&sprite_bind_group_layout],
            push_constant_ranges: &[],
        });
        let sprite_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vuoom-sprite-pipeline"),
            layout: Some(&sprite_pl),
            vertex: wgpu::VertexState {
                module: &sprite_shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &sprite_shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let mip_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("vuoom-mip-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        // ── Text (glyphon) ──
        let glyph_cache = GlyphCache::new(&device);
        let viewport = Viewport::new(&device, &glyph_cache);
        let mut text_atlas = TextAtlas::new(
            &device,
            &queue,
            &glyph_cache,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let text_renderer = TextRenderer::new(
            &mut text_atlas,
            &device,
            wgpu::MultisampleState::default(),
            None,
        );
        let font_system = font_thread
            .join()
            .expect("bundled font system initialization panicked");
        let text = Mutex::new(TextState {
            font_system,
            swash_cache: SwashCache::new(),
            atlas: text_atlas,
            viewport,
            renderer: text_renderer,
            label_cache: Vec::new(),
            label_cache_gen: 0,
            caption_cache: None,
            caption_gen: 0,
            last_text_key: None,
            frames_since_trim: 0,
        });

        let backdrop = make_backdrop(
            &device,
            &queue,
            mip_blit.as_ref(),
            &sampler,
            &BLANK_BACKDROP,
            (1, 1),
            0,
        );
        Some(Self {
            failures,
            adapter: adapter_desc,
            is_software,
            device,
            queue,
            pipeline,
            bind_group_layout,
            mip_blit,
            shape_pipeline,
            shape_bind_group_layout,
            camera_pipeline,
            camera_bind_group_layout,
            sprite_pipeline,
            sprite_bind_group_layout,
            sampler,
            mip_sampler,
            pointer: Mutex::new(None),
            text,
            cache: Mutex::new(CacheState::default()),
            spare_frames: Mutex::new(Vec::new()),
            readback_slots: ReadbackSlotPool::new(),
            camera_cache: Mutex::new(None),
            backdrop: Mutex::new(backdrop),
        })
    }

    /// Set the picture drawn behind the framed recording, for frames whose
    /// [`BgFill::Image`] is selected: `(pixels, width, height)`, BGRA, top row first. `None` (or a
    /// picture of the wrong size) drops it.
    pub fn set_backdrop_image(&self, image: Option<(&[u8], u32, u32)>) {
        let max = self.device.limits().max_texture_dimension_2d;
        let usable = image.filter(|&(px, w, h)| {
            let sized = (1..=max).contains(&w) && (1..=max).contains(&h);
            sized && px.len() >= w as usize * h as usize * 4
        });
        let (px, w, h) = usable.unwrap_or((&BLANK_BACKDROP[..], 1, 1));
        let mut slot = self.backdrop.lock().expect("backdrop poisoned");
        let generation = slot.generation + 1;
        *slot = make_backdrop(
            &self.device,
            &self.queue,
            self.mip_blit.as_ref(),
            &self.sampler,
            px,
            (w, h),
            generation,
        );
    }

    /// Set the picture drawn as the pointer for scenes whose pointer look is a picture:
    /// `(pixels, width, height)`, BGRA with straight alpha, top row first. `None` (or a
    /// picture of the wrong size) drops it, and such pointers are drawn as Vuoom's own.
    pub fn set_pointer_image(&self, image: Option<(&[u8], u32, u32)>) {
        let usable = image.filter(|&(px, w, h)| {
            let sized = w > 0 && h > 0 && w.max(h) <= 16_384;
            sized && px.len() >= w as usize * h as usize * 4
        });
        let sprite =
            usable.map(|(px, w, h)| self.make_pointer(mip_chain_linear(px, w, h, POINTER_MAX)));
        *self.pointer.lock().expect("pointer poisoned") = sprite;
    }

    /// Upload a pointer picture's linear-light premultiplied mip chain (largest first) as
    /// one mipmapped texture, keeping the CPU levels for the plain-1:1 CPU cursor fast path.
    fn make_pointer(&self, levels: Vec<(Vec<u8>, u32, u32)>) -> PointerSprite {
        let (width, height) = (levels[0].1, levels[0].2);
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vuoom-pointer"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: levels.len() as u32,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        for (level, (px, w, h)) in levels.iter().enumerate() {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: level as u32,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                px,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(*h),
                },
                wgpu::Extent3d {
                    width: *w,
                    height: *h,
                    depth_or_array_layers: 1,
                },
            );
        }
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let ubuf = self.sprite_uniforms("vuoom-pointer-uniforms");
        let bind_group = self.bind_sprite(&ubuf, &view, &self.mip_sampler);
        PointerSprite {
            _tex: tex,
            width,
            height,
            levels,
            ubuf,
            bind_group,
        }
    }

    /// A uniform buffer for one sprite.
    fn sprite_uniforms(&self, label: &str) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: std::mem::size_of::<SpriteUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// A sprite's bind group: its uniforms, its texture and a sampler.
    fn bind_sprite(
        &self,
        ubuf: &wgpu::Buffer,
        view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vuoom-sprite-bg"),
            layout: &self.sprite_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ubuf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    /// Reuse (or grow) a GPU vertex buffer slot for `verts`, returning its active byte range
    /// when `verts` is non-empty.
    fn upload_vertices(
        &self,
        slot: &mut Option<(wgpu::Buffer, u64)>,
        label: &str,
        verts: &[ShapeVertex],
    ) -> Option<u64> {
        if verts.is_empty() {
            return None;
        }
        let bytes: &[u8] = bytemuck::cast_slice(verts);
        let needed = bytes.len() as u64;
        if slot.as_ref().is_none_or(|(_, cap)| *cap < needed) {
            // Doubling: a growing drawing doesn't reallocate on every frame.
            let max = self.device.limits().max_buffer_size;
            let cap = needed.max(4096).next_power_of_two().min(max);
            let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: cap,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            *slot = Some((buf, cap));
        }
        if let Some((buf, _)) = slot.as_ref() {
            self.queue.write_buffer(buf, 0, bytes);
        }
        Some(needed)
    }

    /// The composite pass's bind group: uniforms, the source frame, the sampler and the
    /// backdrop picture.
    fn bind_composite(
        &self,
        ubuf: &wgpu::Buffer,
        src: &wgpu::TextureView,
        backdrop: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vuoom-composite-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ubuf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(src),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.mip_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(backdrop),
                },
            ],
        })
    }

    fn offscreen(&self, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vuoom-offscreen"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    /// Read a `COPY_SRC` RGBA texture back into tightly-packed RGBA8 bytes. Only the
    /// `clear_to_rgba` smoke test uses this; the hot path uses `read_back_into`.
    #[cfg(test)]
    fn read_back(&self, texture: &wgpu::Texture, width: u32, height: u32) -> Vec<u8> {
        let unpadded = width * 4;
        let padded = unpadded.div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vuoom-readback"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let status = self.map_readback(&buffer);
        let out = if self.poll(wgpu::PollType::Wait)
            && self.failures.mapped(status.load(Ordering::Acquire))
        {
            self.extract_mapped_rgba(&buffer, padded, width, height)
        } else {
            Vec::new()
        };
        buffer.unmap();
        out
    }

    fn poll(&self, mode: wgpu::PollType) -> bool {
        if self.device.poll(mode).is_err() {
            self.failures.device_failed();
            return false;
        }
        true
    }

    fn map_readback(&self, buffer: &wgpu::Buffer) -> Arc<AtomicU8> {
        let status = Arc::new(AtomicU8::new(0));
        let ready = Arc::clone(&status);
        let failures = Arc::clone(&self.failures);
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            if res.is_err() {
                failures.record(GPU_FAILURE);
            }
            ready.store(if res.is_ok() { 1 } else { 2 }, Ordering::Release);
        });
        status
    }

    fn take_spare_buffer(&self, len: usize) -> Vec<u8> {
        let spare = self.spare_frames.lock().ok().and_then(|mut s| s.pop());
        let mut out = spare.unwrap_or_default();
        out.clear();
        // A little spare room, so the preview can append its frame trailer in place.
        out.reserve(len + READBACK_SPARE);
        out
    }

    /// Copy tightly-packed RGBA8 bytes out of an already-mapped staging buffer into a
    /// recycled frame buffer. Caller must ensure `buffer` is currently mapped and call
    /// `buffer.unmap()` afterwards.
    fn extract_mapped_rgba(
        &self,
        buffer: &wgpu::Buffer,
        padded: u32,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        let unpadded = width as usize * 4;
        let len = unpadded * height as usize;
        let mut out = self.take_spare_buffer(len);
        let slice = buffer.slice(..);
        let data = slice.get_mapped_range();
        if padded as usize == unpadded {
            // No row padding (widths that are a multiple of 64): one straight copy.
            out.extend_from_slice(&data[..len]);
        } else if len >= 262_144 {
            let padded_u = padded as usize;
            let spare = &mut out.spare_capacity_mut()[..len];
            spare
                .par_chunks_mut(unpadded)
                .enumerate()
                .for_each(|(row, dst_row)| {
                    let start = row * padded_u;
                    let src_row = &data[start..start + unpadded];
                    // SAFETY: src_row and dst_row have identical length `unpadded`, and
                    // MaybeUninit<u8> has the same layout as u8.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src_row.as_ptr(),
                            dst_row.as_mut_ptr().cast::<u8>(),
                            unpadded,
                        );
                    }
                });
            // SAFETY: every row in `0..height` wrote all `unpadded` bytes (`len` total).
            unsafe {
                out.set_len(len);
            }
        } else {
            let padded_u = padded as usize;
            for row in 0..height as usize {
                let start = row * padded_u;
                out.extend_from_slice(&data[start..start + unpadded]);
            }
        }
        drop(data);
        out
    }

    fn make_shape_uniforms(
        &self,
        label: &str,
        out_w: u32,
        out_h: u32,
    ) -> (wgpu::Buffer, wgpu::BindGroup) {
        let ubuf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: std::mem::size_of::<ShapeUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniforms = ShapeUniforms {
            out_size: [out_w as f32, out_h as f32],
            _pad: [0.0, 0.0],
        };
        self.queue
            .write_buffer(&ubuf, 0, bytemuck::bytes_of(&uniforms));
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vuoom-shape-bg"),
            layout: &self.shape_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: ubuf.as_entire_binding(),
            }],
        });
        (ubuf, bind_group)
    }

    fn build_pointer_layer(&self) -> PointerLayer {
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vuoom-pointer-layer-local"),
            size: wgpu::Extent3d {
                width: POINTER_LAYER_SIZE,
                height: POINTER_LAYER_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let (shape_ubuf, shape_bind_group) = self.make_shape_uniforms(
            "vuoom-pointer-layer-shape-uniforms",
            POINTER_LAYER_SIZE,
            POINTER_LAYER_SIZE,
        );
        let ubuf = self.sprite_uniforms("vuoom-layer-uniforms");
        let bind_group = self.bind_sprite(&ubuf, &view, &self.sampler);
        PointerLayer {
            _tex: tex,
            view,
            _shape_ubuf: shape_ubuf,
            shape_bind_group,
            ubuf,
            bind_group,
        }
    }

    /// Build the source-size-keyed GPU texture and mipmap passes (decoupled from output size).
    fn build_source_cache(&self, src_w: u32, src_h: u32, generation: u64) -> SourceCache {
        let src_mip_levels = mip_count_for(src_w, src_h, self.mip_blit.is_some());
        let mut src_usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        if src_mip_levels > 1 {
            src_usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let src_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vuoom-source"),
            size: wgpu::Extent3d {
                width: src_w,
                height: src_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: src_mip_levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            usage: src_usage,
            view_formats: &[],
        });
        let src_view = src_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let src_mip_passes = match self.mip_blit.as_ref() {
            Some(blit) if src_mip_levels > 1 => {
                build_mip_passes(&self.device, blit, &self.sampler, &src_tex, src_mip_levels)
            }
            _ => Vec::new(),
        };
        SourceCache {
            src_w,
            src_h,
            generation,
            src_tex,
            src_view,
            src_mip_levels,
            src_mip_passes,
            valid_mips: 1,
            source_id: None,
        }
    }

    /// Build an output-size-keyed render target, readback staging pair, and vertex/uniform
    /// buffers. Constant `shape_ubuf` is uploaded once here instead of every frame.
    fn build_target_cache(
        &self,
        out_w: u32,
        out_h: u32,
        last_used: u64,
        source: &SourceCache,
        backdrop: &Backdrop,
    ) -> TargetCache {
        let ubuf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vuoom-uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = self.bind_composite(&ubuf, &source.src_view, &backdrop.view);
        let (shape_ubuf, shape_bind_group) =
            self.make_shape_uniforms("vuoom-shape-uniforms", out_w, out_h);

        let target = self.offscreen(out_w, out_h);
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());

        let padded_bpr = (out_w * 4).div_ceil(256) * 256;

        TargetCache {
            out_w,
            out_h,
            last_used,
            ubuf,
            bind_group,
            source_generation: source.generation,
            backdrop_generation: backdrop.generation,
            _shape_ubuf: shape_ubuf,
            shape_bind_group,
            shape_verts: Vec::new(),
            layer_verts: Vec::new(),
            shape_vbuf: None,
            layer_vbuf: None,
            target,
            target_view,
            readback: [None, None],
            padded_bpr,
        }
    }

    /// Build the webcam bubble's linear-light mipmapped texture and bind group for
    /// `width`×`height` frames.
    fn build_camera_cache(&self, width: u32, height: u32) -> CameraCache {
        let mip_levels = mip_count_for(width, height, self.mip_blit.is_some());
        let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        if mip_levels > 1 {
            usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vuoom-camera-frame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: mip_levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            usage,
            view_formats: &[],
        });
        let mip_passes = match self.mip_blit.as_ref() {
            Some(blit) if mip_levels > 1 => {
                build_mip_passes(&self.device, blit, &self.sampler, &tex, mip_levels)
            }
            _ => Vec::new(),
        };
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let ubuf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vuoom-camera-uniforms"),
            size: std::mem::size_of::<CameraUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vuoom-camera-bg"),
            layout: &self.camera_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ubuf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.mip_sampler),
                },
            ],
        });
        CameraCache {
            width,
            height,
            tex,
            mip_levels,
            mip_passes,
            frame_id: None,
            mips_valid: false,
            ubuf,
            bind_group,
        }
    }

    /// Upload a webcam frame (skipping upload & mip regen when `frame_id` matches the cached
    /// frame) and the bubble's placement. Returns `(draw_bubble, regen_cam_mips)`.
    fn prepare_camera(
        &self,
        guard: &mut Option<CameraCache>,
        scene: &Scene,
        image: Option<CameraImage<'_>>,
        out: (u32, u32),
    ) -> (bool, bool) {
        let (Some(bubble), Some(img)) = (scene.camera, image) else {
            return (false, false);
        };
        let expected = img.width as usize * img.height as usize * 4;
        if img.width == 0 || img.height == 0 || img.bgra.len() < expected {
            return (false, false);
        }
        if !guard
            .as_ref()
            .is_some_and(|c| c.width == img.width && c.height == img.height)
        {
            *guard = Some(self.build_camera_cache(img.width, img.height));
        }
        let Some(cache) = guard.as_mut() else {
            return (false, false);
        };
        let same_frame = img.frame_id.is_some() && cache.frame_id == img.frame_id;
        cache.frame_id = img.frame_id;
        if !same_frame {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &cache.tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &img.bgra[..expected],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(img.width * 4),
                    rows_per_image: Some(img.height),
                },
                wgpu::Extent3d {
                    width: img.width,
                    height: img.height,
                    depth_or_array_layers: 1,
                },
            );
            cache.mips_valid = false;
        }
        let regen_mips = self.mip_blit.is_some() && cache.mip_levels > 1 && !cache.mips_valid;
        let aspect = bubble.w / bubble.h.max(1e-9);
        let (uv_min, uv_size) = camera_crop(img.width, img.height, aspect, bubble.mirror);
        let uniforms = CameraUniforms {
            out_size: [out.0 as f32, out.1 as f32],
            rect_min: [bubble.x as f32, bubble.y as f32],
            rect_size: [bubble.w as f32, bubble.h as f32],
            uv_min,
            uv_size,
            radius: bubble.radius as f32,
            shadow: (bubble.h * 0.06).max(2.0) as f32,
            cam_dims: [img.width as f32, img.height as f32],
            use_mips: if regen_mips || cache.mips_valid {
                (cache.mip_levels - 1) as f32
            } else {
                0.0
            },
            _pad: 0.0,
        };
        self.queue
            .write_buffer(&cache.ubuf, 0, bytemuck::bytes_of(&uniforms));
        (true, regen_mips)
    }

    /// Render an offscreen RGBA texture cleared to `color` and read it back (a smoke test
    /// for the device + render-pass + readback path).
    #[cfg(test)]
    #[must_use]
    pub fn clear_to_rgba(&self, width: u32, height: u32, color: [f64; 4]) -> Vec<u8> {
        if self.check_size(width, height, width, height).is_err() {
            self.failures.record(SIZE_FAILURE);
            return Vec::new();
        }
        let texture = self.offscreen(width, height);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("vuoom-clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: color[0],
                            g: color[1],
                            b: color[2],
                            a: color[3],
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        self.queue.submit(Some(encoder.finish()));
        self.read_back(&texture, width, height)
    }
}

/// Shared check for an unstyled 1:1 frame (no padding, crop, zoom, rounded corners,
/// motion blur, webcam bubble, labels, captions, arrows, highlights, strokes, or masks).
fn is_plain_1to1_base(
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    scene: &Scene,
    camera: Option<CameraImage<'_>>,
) -> bool {
    let l = &scene.layout;
    let eps = 1e-6;
    src_w == out_w
        && src_h == out_h
        && l.corner_radius_px <= 0.0
        && l.src_rect.x.abs() < eps
        && l.src_rect.y.abs() < eps
        && (l.src_rect.w - 1.0).abs() < eps
        && (l.src_rect.h - 1.0).abs() < eps
        && l.dst_rect.x.abs() < eps
        && l.dst_rect.y.abs() < eps
        && (l.dst_rect.w - f64::from(out_w)).abs() < eps
        && (l.dst_rect.h - f64::from(out_h)).abs() < eps
        && scene.blur_from.is_none()
        && scene.blur_to.is_none()
        && (scene.camera.is_none() || camera.is_none())
        && scene.caption.is_none()
        && scene.texts.is_empty()
        && scene.arrows.is_empty()
        && scene.highlights.is_empty()
        && scene.spot_corners.is_empty()
        && scene.strokes.is_empty()
        && scene.key_chips.is_empty()
        && scene.key_texts.is_empty()
        && scene.masks.is_empty()
        && scene.mosaics.is_empty()
}

/// Returns true when the composited output is an exact 1:1 unstyled copy of `source_bgra`
/// (allowing callers like MP4 export to convert BGRA -> NV12 directly without GPU upload/readback
/// or an intermediate 33 MB RGBA copy).
#[must_use]
pub fn is_plain_1to1(
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    scene: &Scene,
    camera: Option<CameraImage<'_>>,
) -> bool {
    is_plain_1to1_base(src_w, src_h, out_w, out_h, scene, camera)
        && scene.cursor.is_none()
        && scene.ripples.is_empty()
}

/// Returns true when a plain 1:1 frame only overlays a cursor and/or click ripples,
/// enabling direct CPU software blending without a 33 MB 4K GPU upload + readback round-trip.
fn is_plain_1to1_with_cursor(
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    scene: &Scene,
    camera: Option<CameraImage<'_>>,
) -> bool {
    is_plain_1to1_base(src_w, src_h, out_w, out_h, scene, camera)
        && scene.ripples.iter().all(|r| r.ellipse)
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn sd_ellipse_cpu(px: f32, py: f32, rx: f32, ry: f32) -> f32 {
    let qx = px / rx;
    let qy = py / ry;
    let k0 = qx.hypot(qy);
    if k0 < 1e-5 {
        return -rx.min(ry);
    }
    let k1 = (px / (rx * rx)).hypot(py / (ry * ry));
    k0 * (k0 - 1.0) / k1.max(1e-6)
}

/// Exact Euclidean signed distance from point `p` to closed polygon `poly` (negative inside).
fn sd_polygon_cpu(p: [f32; 2], poly: &[[f32; 2]]) -> f32 {
    let n = poly.len();
    if n < 3 {
        return f32::INFINITY;
    }
    let mut d2 = (p[0] - poly[0][0]).powi(2) + (p[1] - poly[0][1]).powi(2);
    let mut sign = 1.0_f32;
    let mut j = n - 1;
    for i in 0..n {
        let a = poly[j];
        let b = poly[i];
        let ex = a[0] - b[0];
        let ey = a[1] - b[1];
        let wx = p[0] - b[0];
        let wy = p[1] - b[1];
        let t = ((wx * ex + wy * ey) / (ex * ex + ey * ey).max(1e-12)).clamp(0.0, 1.0);
        let bx = wx - ex * t;
        let by = wy - ey * t;
        d2 = d2.min(bx * bx + by * by);
        let c1 = p[1] >= b[1];
        let c2 = p[1] < a[1];
        let c3 = ex * wy > ey * wx;
        if (c1 && c2 && c3) || (!c1 && !c2 && !c3) {
            sign = -sign;
        }
        j = i;
    }
    sign * d2.sqrt()
}

#[inline]
fn sdf_coverage(d: f32, feather: f32) -> f32 {
    if feather <= 0.501 {
        (0.5 - d).clamp(0.0, 1.0)
    } else {
        smoothstep_f32(feather, -feather, d)
    }
}

#[inline]
fn blend_premul_rgba(dst: &mut [u8], sr: f32, sg: f32, sb: f32, sa: f32) {
    if sa <= 1e-5 {
        return;
    }
    let inv_a = (1.0 - sa).max(0.0);
    let d0 = f32::from(dst[0]) * (1.0 / 255.0);
    let d1 = f32::from(dst[1]) * (1.0 / 255.0);
    let d2 = f32::from(dst[2]) * (1.0 / 255.0);
    let d3 = f32::from(dst[3]) * (1.0 / 255.0);
    dst[0] = ((sr + d0 * inv_a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    dst[1] = ((sg + d1 * inv_a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    dst[2] = ((sb + d2 * inv_a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    dst[3] = ((sa + d3 * inv_a).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
}

#[inline]
fn layer_over_premul(acc: &mut [f32; 4], color: [f32; 4], cov: f32) {
    let sa = (color[3] * cov).clamp(0.0, 1.0);
    if sa <= 1e-5 {
        return;
    }
    let inv = 1.0 - sa;
    acc[0] = color[0] * sa + acc[0] * inv;
    acc[1] = color[1] * sa + acc[1] * inv;
    acc[2] = color[2] * sa + acc[2] * inv;
    acc[3] = sa + acc[3] * inv;
}

fn cpu_blend_ellipse(
    rgba: &mut [u8],
    (out_w, out_h): (u32, u32),
    [cx, cy]: [f32; 2],
    [rx, ry]: [f32; 2],
    thickness: f32,
    color: [f32; 4],
) {
    if rx <= 0.0 || ry <= 0.0 || color[3] <= 1e-5 {
        return;
    }
    let pad = 1.5;
    let x0 = ((cx - rx - pad).floor().max(0.0) as u32).min(out_w);
    let y0 = ((cy - ry - pad).floor().max(0.0) as u32).min(out_h);
    let x1 = ((cx + rx + pad).ceil().max(0.0) as u32).min(out_w);
    let y1 = ((cy + ry + pad).ceil().max(0.0) as u32).min(out_h);
    let r_in_x = rx - thickness;
    let r_in_y = ry - thickness;
    let has_hole = thickness > 0.0 && r_in_x > 0.0 && r_in_y > 0.0;
    let wu = out_w as usize;
    for y in y0..y1 {
        let py = y as f32 + 0.5 - cy;
        let row = y as usize * wu;
        for x in x0..x1 {
            let px = x as f32 + 0.5 - cx;
            let mut d = sd_ellipse_cpu(px, py, rx, ry);
            if has_hole {
                d = d.max(-sd_ellipse_cpu(px, py, r_in_x, r_in_y));
            }
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let sa = color[3] * cov;
                let o = (row + x as usize) * 4;
                blend_premul_rgba(
                    &mut rgba[o..o + 4],
                    color[0] * sa,
                    color[1] * sa,
                    color[2] * sa,
                    sa,
                );
            }
        }
    }
}

fn cpu_blend_dot_cursor(rgba: &mut [u8], out_w: u32, out_h: u32, c: &ResolvedCursor) {
    let scale = cursor_scale(c);
    let body = c.color.map_or(CURSOR_BODY, |[r, g, b]| [r, g, b, 1.0]);
    let luma = 0.2126 * body[0] + 0.7152 * body[1] + 0.0722 * body[2];
    let outline_color = if luma < 0.4 {
        CURSOR_LIGHT_OUTLINE
    } else {
        CURSOR_OUTLINE
    };
    let shadow_feather = (0.045 * scale).max(1.5) as f32;
    let r_body = (DOT_RADIUS * scale) as f32;
    let r_out = ((DOT_RADIUS + CURSOR_OUTLINE_GROW) * scale) as f32;
    let r_shad = ((DOT_RADIUS + CURSOR_SHADOW_GROW) * scale) as f32;
    let cx = c.x as f32;
    let cy = c.y as f32;
    let scx = (c.x + CURSOR_SHADOW_SHIFT[0] * scale) as f32;
    let scy = (c.y + CURSOR_SHADOW_SHIFT[1] * scale) as f32;
    let max_r = if c.shadow {
        r_shad
            + shadow_feather
            + (CURSOR_SHADOW_SHIFT[0]
                .abs()
                .max(CURSOR_SHADOW_SHIFT[1].abs())
                * scale) as f32
            + 2.0
    } else {
        r_out + 2.0
    };
    let x0 = ((cx - max_r).floor().max(0.0) as u32).min(out_w);
    let y0 = ((cy - max_r).floor().max(0.0) as u32).min(out_h);
    let x1 = ((cx + max_r).ceil().max(0.0) as u32).min(out_w);
    let y1 = ((cy + max_r).ceil().max(0.0) as u32).min(out_h);
    let op = c.group_opacity() as f32;
    let wu = out_w as usize;
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = y as usize * wu;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let mut acc = [0.0f32; 4];
            if c.shadow {
                let ds = (px - scx).hypot(py - scy) - r_shad;
                layer_over_premul(&mut acc, CURSOR_SHADOW, sdf_coverage(ds, shadow_feather));
            }
            let dist = (px - cx).hypot(py - cy);
            layer_over_premul(
                &mut acc,
                outline_color,
                (0.5 - (dist - r_out)).clamp(0.0, 1.0),
            );
            layer_over_premul(&mut acc, body, (0.5 - (dist - r_body)).clamp(0.0, 1.0));
            if acc[3] > 1e-5 {
                let o = (row + x as usize) * 4;
                blend_premul_rgba(
                    &mut rgba[o..o + 4],
                    acc[0] * op,
                    acc[1] * op,
                    acc[2] * op,
                    acc[3] * op,
                );
            }
        }
    }
}

fn cpu_blend_classic_cursor(rgba: &mut [u8], out_w: u32, out_h: u32, c: &ResolvedCursor) {
    let scale = cursor_scale(c);
    let body_color = c.color.map_or(CURSOR_BODY, |[r, g, b]| [r, g, b, 1.0]);
    let luma = 0.2126 * body_color[0] + 0.7152 * body_color[1] + 0.0722 * body_color[2];
    let outline_color = if luma < 0.4 {
        CURSOR_LIGHT_OUTLINE
    } else {
        CURSOR_OUTLINE
    };
    let shadow_feather = (0.045 * scale).max(1.5) as f32;
    let to_px = |poly: &[[f64; 2]], shift: [f64; 2]| -> Vec<[f32; 2]> {
        poly.iter()
            .map(|p| {
                [
                    (c.x + (p[0] + shift[0]) * scale) as f32,
                    (c.y + (p[1] + shift[1]) * scale) as f32,
                ]
            })
            .collect()
    };
    type Poly2 = Vec<[f32; 2]>;
    let (body_polys, outline_polys, shadow_polys): (Vec<Poly2>, Vec<Poly2>, Vec<Poly2>) =
        if let Some(parts) = pointer_parts(c.shape) {
            let bp = parts.iter().map(|p| to_px(p, [0.0, 0.0])).collect();
            let op = parts
                .iter()
                .map(|p| to_px(&offset_polygon(p, CURSOR_OUTLINE_GROW), [0.0, 0.0]))
                .collect();
            let sp = if c.shadow {
                parts
                    .iter()
                    .map(|p| to_px(&offset_polygon(p, CURSOR_SHADOW_GROW), CURSOR_SHADOW_SHIFT))
                    .collect()
            } else {
                Vec::new()
            };
            (bp, op, sp)
        } else {
            let bp = vec![to_px(&ARROW, [0.0, 0.0])];
            let op = vec![to_px(
                &offset_polygon(&ARROW, CURSOR_OUTLINE_GROW),
                [0.0, 0.0],
            )];
            let sp = if c.shadow {
                vec![to_px(
                    &offset_polygon(&ARROW, CURSOR_SHADOW_GROW),
                    CURSOR_SHADOW_SHIFT,
                )]
            } else {
                Vec::new()
            };
            (bp, op, sp)
        };

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for poly in outline_polys.iter().chain(&shadow_polys) {
        for &[x, y] in poly {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if !min_x.is_finite() {
        return;
    }
    let pad = if c.shadow { shadow_feather + 2.0 } else { 2.0 };
    let x0 = ((min_x - pad).floor().max(0.0) as u32).min(out_w);
    let y0 = ((min_y - pad).floor().max(0.0) as u32).min(out_h);
    let x1 = ((max_x + pad).ceil().max(0.0) as u32).min(out_w);
    let y1 = ((max_y + pad).ceil().max(0.0) as u32).min(out_h);
    let op = c.group_opacity() as f32;
    let wu = out_w as usize;
    let union_sd = |p: [f32; 2], polys: &[Vec<[f32; 2]>]| -> f32 {
        polys
            .iter()
            .fold(f32::INFINITY, |d, poly| d.min(sd_polygon_cpu(p, poly)))
    };

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = y as usize * wu;
        for x in x0..x1 {
            let pt = [x as f32 + 0.5, py];
            let mut acc = [0.0f32; 4];
            if c.shadow {
                let ds = union_sd(pt, &shadow_polys);
                layer_over_premul(&mut acc, CURSOR_SHADOW, sdf_coverage(ds, shadow_feather));
            }
            let do_ = union_sd(pt, &outline_polys);
            layer_over_premul(&mut acc, outline_color, (0.5 - do_).clamp(0.0, 1.0));
            let db = union_sd(pt, &body_polys);
            layer_over_premul(&mut acc, body_color, (0.5 - db).clamp(0.0, 1.0));
            if acc[3] > 1e-5 {
                let o = (row + x as usize) * 4;
                blend_premul_rgba(
                    &mut rgba[o..o + 4],
                    acc[0] * op,
                    acc[1] * op,
                    acc[2] * op,
                    acc[3] * op,
                );
            }
        }
    }
}

/// Bilinearly sample a premultiplied BGRA mip level in `[0, 1]` UV space, returning
/// premultiplied RGBA `f32` (0 outside `[0, 1]`, matching `shaders/sprite.wgsl::texel`).
fn sample_bgra_level_rgba(px: &[u8], w: u32, h: u32, u: f32, v: f32) -> [f32; 4] {
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) || w == 0 || h == 0 {
        return [0.0; 4];
    }
    let wf = w as f32;
    let hf = h as f32;
    let tx = (u * wf - 0.5).clamp(0.0, (wf - 1.0).max(0.0));
    let ty = (v * hf - 0.5).clamp(0.0, (hf - 1.0).max(0.0));
    let x0 = tx.floor() as usize;
    let y0 = ty.floor() as usize;
    let x1 = (x0 + 1).min(w as usize - 1);
    let y1 = (y0 + 1).min(h as usize - 1);
    let fx = tx - x0 as f32;
    let fy = ty - y0 as f32;
    let wu = w as usize;
    let at = |x: usize, y: usize| -> [f32; 4] {
        let i = (y * wu + x) * 4;
        [
            f32::from(px[i + 2]) * (1.0 / 255.0),
            f32::from(px[i + 1]) * (1.0 / 255.0),
            f32::from(px[i]) * (1.0 / 255.0),
            f32::from(px[i + 3]) * (1.0 / 255.0),
        ]
    };
    let c00 = at(x0, y0);
    let c10 = at(x1, y0);
    let c01 = at(x0, y1);
    let c11 = at(x1, y1);
    let mut out = [0.0f32; 4];
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    for k in 0..4 {
        out[k] = c00[k] * w00 + c10[k] * w10 + c01[k] * w01 + c11[k] * w11;
    }
    out
}

fn cpu_blend_picture_cursor(
    rgba: &mut [u8],
    out_w: u32,
    out_h: u32,
    c: &ResolvedCursor,
    pic: &PointerSprite,
) {
    let u = picture_uniforms(c, (pic.width, pic.height), (out_w, out_h));
    let size_x = u.rect_size[0].max(1.0);
    let size_y = u.rect_size[1].max(1.0);
    let grow = u.shadow_blur * 2.0;
    let lo_x = u.rect_min[0] + u.shadow_shift[0].min(0.0) - grow;
    let lo_y = u.rect_min[1] + u.shadow_shift[1].min(0.0) - grow;
    let hi_x = u.rect_min[0] + size_x + u.shadow_shift[0].max(0.0) + grow;
    let hi_y = u.rect_min[1] + size_y + u.shadow_shift[1].max(0.0) + grow;
    let x0 = (lo_x.floor().max(0.0) as u32).min(out_w);
    let y0 = (lo_y.floor().max(0.0) as u32).min(out_h);
    let x1 = (hi_x.ceil().max(0.0) as u32).min(out_w);
    let y1 = (hi_y.ceil().max(0.0) as u32).min(out_h);

    let max_lvl = pic.levels.len().saturating_sub(1);
    let ratio = (pic.width as f32 / size_x).max(pic.height as f32 / size_y);
    let lod = ratio.max(1.0).log2().clamp(0.0, max_lvl as f32);
    let l0 = lod.floor() as usize;
    let l1 = (l0 + 1).min(max_lvl);
    let lf = lod - l0 as f32;
    let (p0, w0, h0) = &pic.levels[l0];
    let (p1, w1, h1) = &pic.levels[l1];
    let sample = |su: f32, sv: f32| -> [f32; 4] {
        let a = sample_bgra_level_rgba(p0, *w0, *h0, su, sv);
        if l0 == l1 || lf <= 1e-4 {
            return a;
        }
        let b = sample_bgra_level_rgba(p1, *w1, *h1, su, sv);
        [
            a[0] + (b[0] - a[0]) * lf,
            a[1] + (b[1] - a[1]) * lf,
            a[2] + (b[2] - a[2]) * lf,
            a[3] + (b[3] - a[3]) * lf,
        ]
    };

    let bx = (u.shadow_blur * 1.45) / size_x;
    let by = (u.shadow_blur * 1.45) / size_y;
    let wu = out_w as usize;
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let uv_y = (py - u.rect_min[1]) / size_y;
        let suv_y = (py - u.shadow_shift[1] - u.rect_min[1]) / size_y;
        let row = y as usize * wu;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let uv_x = (px - u.rect_min[0]) / size_x;
            let col = sample(uv_x, uv_y);
            let mut shade = 0.0f32;
            if u.shadow_alpha > 0.001 {
                let suv_x = (px - u.shadow_shift[0] - u.rect_min[0]) / size_x;
                let mut cover = 0.0f32;
                for &[ox, oy, w] in &VOGEL_9 {
                    cover += sample(suv_x + ox * bx, suv_y + oy * by)[3] * w;
                }
                shade = u.shadow_alpha * cover;
            }
            let alpha = (col[3] + shade * (1.0 - col[3])) * u.opacity;
            if alpha > 1e-5 {
                let o = (row + x as usize) * 4;
                blend_premul_rgba(
                    &mut rgba[o..o + 4],
                    col[0] * u.opacity,
                    col[1] * u.opacity,
                    col[2] * u.opacity,
                    alpha,
                );
            }
        }
    }
}

struct PendingReadback {
    _lease: SlotLease,
    buf: Arc<wgpu::Buffer>,
    sub_idx: wgpu::SubmissionIndex,
    /// `0` = pending, `1` = mapped ok, `2` = mapping failed.
    status: Arc<AtomicU8>,
    padded_bpr: u32,
    width: u32,
    height: u32,
}

/// Pipelined GPU export helper using double-buffered readback staging buffers so
/// rendering/copying frame `N + 1` on the GPU overlaps with encoding frame `N` on CPU.
pub struct ExportStream<'a> {
    compositor: &'a Compositor,
    slot: usize,
    pending: Option<PendingReadback>,
    last_dims: Option<(u32, u32, u32, u32)>,
    quality: RenderQuality,
    failure: Option<String>,
}

impl<'a> ExportStream<'a> {
    /// Why a frame pushed so far never reached `emit`, if one didn't. Check it after every
    /// push and flush: past a lost frame, the ones that follow no longer line up with time.
    pub fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    fn lost_frame(&mut self) {
        let why = self.compositor.take_failure();
        self.failure.get_or_insert(why);
    }

    /// Override the rendering quality used for frames pushed through this stream
    /// (defaults to [`RenderQuality::Export`]).
    #[must_use]
    pub fn with_quality(mut self, quality: RenderQuality) -> Self {
        self.quality = quality;
        self
    }

    /// Drain any in-flight GPU frame and emit it before flushing or closing.
    pub fn finish<E>(mut self, emit: &mut dyn FnMut(Vec<u8>) -> Result<(), E>) -> Result<(), E> {
        self.flush(emit)
    }

    /// Wait for the currently in-flight GPU frame (if any) and pass its RGBA bytes to `emit`.
    pub fn flush<E>(&mut self, emit: &mut dyn FnMut(Vec<u8>) -> Result<(), E>) -> Result<(), E> {
        if let Some(p) = self.pending.take() {
            if !consume_pending(self.compositor, p, emit)? {
                self.lost_frame();
            }
        }
        Ok(())
    }

    /// Drain any in-flight GPU frame and expose its mapped staging rows directly to `emit`
    /// (`(rgba_rows, padded_bpr, width, height)`), avoiding an intermediate RGBA `Vec<u8>` copy.
    pub fn finish_mapped<E, F>(mut self, emit: &mut F) -> Result<(), E>
    where
        F: FnMut(&[u8], u32, u32, u32) -> Result<(), E>,
    {
        self.flush_mapped(emit)
    }

    /// Wait for the currently in-flight GPU frame (if any) and pass its mapped staging rows
    /// `(rgba_rows, padded_bpr, width, height)` directly to `emit` without copying.
    pub fn flush_mapped<E, F>(&mut self, emit: &mut F) -> Result<(), E>
    where
        F: FnMut(&[u8], u32, u32, u32) -> Result<(), E>,
    {
        if let Some(p) = self.pending.take() {
            if !consume_pending_mapped(self.compositor, p, emit)? {
                self.lost_frame();
            }
        }
        Ok(())
    }

    /// Push one frame through either the CPU fast path (when plain 1:1 or plain 1:1 with
    /// cursor/ripples) or double-buffered GPU compositing. Whenever a previously submitted
    /// frame finishes reading back, `emit` receives its RGBA8 bytes in strict submission order.
    #[allow(clippy::too_many_arguments)]
    pub fn push<E>(
        &mut self,
        source_bgra: &[u8],
        source_id: Option<u64>,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        scene: &Scene,
        bg: BgFill,
        camera: Option<CameraImage<'_>>,
        emit: &mut dyn FnMut(Vec<u8>) -> Result<(), E>,
    ) -> Result<(), E> {
        if is_plain_1to1_with_cursor(src_w, src_h, out_w, out_h, scene, camera) {
            self.flush(emit)?;
            if !self.compositor.valid_frame(source_bgra, src_w, src_h) {
                self.lost_frame();
                return Ok(());
            }
            let rgba = self.compositor.fast_plain_bgra_to_rgba_with_cursor(
                source_bgra,
                out_w,
                out_h,
                scene,
            );
            return emit(rgba);
        }
        if self
            .last_dims
            .is_some_and(|d| d != (src_w, src_h, out_w, out_h))
        {
            self.flush(emit)?;
        }
        self.last_dims = Some((src_w, src_h, out_w, out_h));

        let prev = self.pending.take();
        let next = self.compositor.submit_render_and_copy(
            self.slot,
            source_bgra,
            source_id,
            src_w,
            src_h,
            out_w,
            out_h,
            scene,
            bg,
            camera,
            self.quality,
        );
        if next.is_none() {
            self.lost_frame();
        }
        self.pending = next;
        self.slot ^= 1;
        if let Some(prev) = prev {
            if !consume_pending(self.compositor, prev, emit)? {
                self.lost_frame();
            }
        }
        Ok(())
    }

    /// Zero-copy readback variant of [`Self::push`]: whenever a previously submitted frame
    /// completes, `emit` reads directly from the mapped GPU staging buffer rows
    /// `(rgba_rows, padded_bpr, width, height)` without copying 33 MB into an intermediate
    /// RGBA `Vec<u8>`.
    #[allow(clippy::too_many_arguments)]
    pub fn push_mapped<E, F>(
        &mut self,
        source_bgra: &[u8],
        source_id: Option<u64>,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        scene: &Scene,
        bg: BgFill,
        camera: Option<CameraImage<'_>>,
        emit: &mut F,
    ) -> Result<(), E>
    where
        F: FnMut(&[u8], u32, u32, u32) -> Result<(), E>,
    {
        if is_plain_1to1_with_cursor(src_w, src_h, out_w, out_h, scene, camera) {
            self.flush_mapped(emit)?;
            if !self.compositor.valid_frame(source_bgra, src_w, src_h) {
                self.lost_frame();
                return Ok(());
            }
            let rgba = self.compositor.fast_plain_bgra_to_rgba_with_cursor(
                source_bgra,
                out_w,
                out_h,
                scene,
            );
            let res = emit(&rgba, out_w * 4, out_w, out_h);
            self.compositor.recycle(rgba);
            return res;
        }
        if self
            .last_dims
            .is_some_and(|d| d != (src_w, src_h, out_w, out_h))
        {
            self.flush_mapped(emit)?;
        }
        self.last_dims = Some((src_w, src_h, out_w, out_h));

        let prev = self.pending.take();
        let next = self.compositor.submit_render_and_copy(
            self.slot,
            source_bgra,
            source_id,
            src_w,
            src_h,
            out_w,
            out_h,
            scene,
            bg,
            camera,
            self.quality,
        );
        if next.is_none() {
            self.lost_frame();
        }
        self.pending = next;
        self.slot ^= 1;
        if let Some(prev) = prev {
            if !consume_pending_mapped(self.compositor, prev, emit)? {
                self.lost_frame();
            }
        }
        Ok(())
    }
}

impl Drop for ExportStream<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.pending.take() {
            let _ = wait_for_pending(self.compositor, &p);
            p.buf.unmap();
        }
    }
}

/// Wait specifically for `p.sub_idx` and drive its `map_async` callback without issuing a
/// global `PollType::Wait` stall while frame `N + 1` is still running on the GPU.
fn wait_for_pending(compositor: &Compositor, p: &PendingReadback) -> bool {
    let wait = || compositor.poll(wgpu::PollType::WaitForSubmissionIndex(p.sub_idx.clone()));
    if !wait() {
        return false;
    }
    if p.status.load(Ordering::Acquire) == 0 {
        for attempt in 0..64 {
            if !compositor.poll(wgpu::PollType::Poll) {
                return false;
            }
            if p.status.load(Ordering::Acquire) != 0 {
                break;
            }
            if attempt >= 4 {
                std::thread::yield_now();
            }
        }
    }
    if p.status.load(Ordering::Acquire) == 0 && (!wait() || !compositor.poll(wgpu::PollType::Poll))
    {
        return false;
    }
    if p.status.load(Ordering::Acquire) == 0 && !compositor.poll(wgpu::PollType::Wait) {
        return false;
    }
    compositor.failures.mapped(p.status.load(Ordering::Acquire))
}

/// Hand a finished frame to `emit`. `false` when there is none: the readback failed.
fn consume_pending<E>(
    compositor: &Compositor,
    p: PendingReadback,
    emit: &mut dyn FnMut(Vec<u8>) -> Result<(), E>,
) -> Result<bool, E> {
    let rgba = compositor.finish_single_readback(p);
    if rgba.is_empty() {
        return Ok(false);
    }
    emit(rgba).map(|()| true)
}

fn consume_pending_mapped<E, F>(
    compositor: &Compositor,
    p: PendingReadback,
    emit: &mut F,
) -> Result<bool, E>
where
    F: FnMut(&[u8], u32, u32, u32) -> Result<(), E>,
{
    let ok = wait_for_pending(compositor, &p);
    let res = if ok {
        let slice = p.buf.slice(..);
        let data = slice.get_mapped_range();
        let r = emit(&data, p.padded_bpr, p.width, p.height);
        drop(data);
        r.map(|()| true)
    } else {
        Ok(false)
    };
    p.buf.unmap();
    drop(p._lease);
    res
}

impl Compositor {
    /// Start a double-buffered GPU export stream overlapping frame `N + 1` GPU rendering +
    /// readback with frame `N` CPU encoding.
    #[must_use]
    pub fn begin_export_stream(&self) -> ExportStream<'_> {
        ExportStream {
            compositor: self,
            slot: 0,
            pending: None,
            last_dims: None,
            quality: RenderQuality::Export,
            failure: None,
        }
    }

    /// Parallel CPU fast-path for unstyled 1:1 frames (zero GPU upload/shader/readback and
    /// zero single-threaded zero-fill overhead).
    fn fast_plain_bgra_to_rgba(&self, source_bgra: &[u8], w: u32, h: u32) -> Vec<u8> {
        let len = (w as usize) * (h as usize) * 4;
        let mut out = self.take_spare_buffer(len);
        if source_bgra.len() >= len {
            let spare = &mut out.spare_capacity_mut()[..len];
            spare
                .par_chunks_mut(65_536)
                .zip(source_bgra[..len].par_chunks(65_536))
                .for_each(|(dst, src)| {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        d[0] = MaybeUninit::new(s[2]);
                        d[1] = MaybeUninit::new(s[1]);
                        d[2] = MaybeUninit::new(s[0]);
                        d[3] = MaybeUninit::new(s[3]);
                    }
                });
            // SAFETY: `len` is a multiple of 4 and every 4-byte chunk in `0..len` was initialized.
            unsafe {
                out.set_len(len);
            }
        } else {
            out.resize(len, 0);
        }
        out
    }

    /// CPU fast-path for plain 1:1 frames with click ripples and/or a cursor (Dot, Classic,
    /// or Picture), avoiding a 33 MB 4K GPU upload + readback round-trip while preserving
    /// exact premultiplied alpha blending and analytic SDF anti-aliasing.
    fn fast_plain_bgra_to_rgba_with_cursor(
        &self,
        source_bgra: &[u8],
        out_w: u32,
        out_h: u32,
        scene: &Scene,
    ) -> Vec<u8> {
        let mut out = self.fast_plain_bgra_to_rgba(source_bgra, out_w, out_h);
        for r in &scene.ripples {
            let cx = (r.x + r.w / 2.0) as f32;
            let cy = (r.y + r.h / 2.0) as f32;
            let rx = (r.w / 2.0) as f32;
            let ry = (r.h / 2.0) as f32;
            let thickness = if r.filled {
                0.0
            } else {
                (r.thickness_px as f32).max(1.0)
            };
            let color = [r.color.r, r.color.g, r.color.b, r.color.a];
            cpu_blend_ellipse(
                &mut out,
                (out_w, out_h),
                [cx, cy],
                [rx, ry],
                thickness,
                color,
            );
        }
        if let Some(c) = scene.cursor {
            if c.halo {
                let rad = (cursor_scale(&c) * CURSOR_HALO_RADIUS) as f32;
                let [r, g, b, a] = CURSOR_HALO;
                cpu_blend_ellipse(
                    &mut out,
                    (out_w, out_h),
                    [c.x as f32, c.y as f32],
                    [rad, rad],
                    0.0,
                    [r, g, b, a * c.group_opacity() as f32],
                );
            }
            let pointer_guard = self.pointer.lock().expect("pointer poisoned");
            match (c.look, pointer_guard.as_ref()) {
                (PointerLook::Image, Some(pic)) => {
                    cpu_blend_picture_cursor(&mut out, out_w, out_h, &c, pic);
                }
                (PointerLook::Dot, _) => {
                    cpu_blend_dot_cursor(&mut out, out_w, out_h, &c);
                }
                (PointerLook::Classic, _) | (PointerLook::Image, None) => {
                    cpu_blend_classic_cursor(&mut out, out_w, out_h, &c);
                }
            }
        }
        out
    }

    /// Composite a frame at full [`RenderQuality::Export`] quality and overlay the scene's
    /// shape annotations (highlight boxes and arrows). Text is drawn by the separate glyphon
    /// pass. Returns RGBA8 bytes.
    ///
    /// `source_id`, when given, names the pixels: a frame with the id of the last one drawn
    /// isn't uploaded again, which is most of the cost of a zoom gliding over a still screen.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn composite_scene(
        &self,
        source_bgra: &[u8],
        source_id: Option<u64>,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        scene: &Scene,
        bg: BgFill,
        camera: Option<CameraImage<'_>>,
    ) -> Vec<u8> {
        self.composite_scene_with_quality(
            source_bgra,
            source_id,
            src_w,
            src_h,
            out_w,
            out_h,
            scene,
            bg,
            camera,
            RenderQuality::Export,
        )
    }

    /// Composite a frame at the requested [`RenderQuality`] (`Preview` skips motion blur and
    /// uses a lightweight 4-tap mip-assisted area filter; `Export` uses full cinematic quality).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn composite_scene_with_quality(
        &self,
        source_bgra: &[u8],
        source_id: Option<u64>,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        scene: &Scene,
        bg: BgFill,
        camera: Option<CameraImage<'_>>,
        quality: RenderQuality,
    ) -> Vec<u8> {
        if is_plain_1to1_with_cursor(src_w, src_h, out_w, out_h, scene, camera) {
            if !self.valid_frame(source_bgra, src_w, src_h) {
                return Vec::new();
            }
            return self.fast_plain_bgra_to_rgba_with_cursor(source_bgra, out_w, out_h, scene);
        }
        let pending = self.submit_render_and_copy(
            0,
            source_bgra,
            source_id,
            src_w,
            src_h,
            out_w,
            out_h,
            scene,
            bg,
            camera,
            quality,
        );
        pending.map_or_else(Vec::new, |p| self.finish_single_readback(p))
    }

    fn finish_single_readback(&self, pending: PendingReadback) -> Vec<u8> {
        let ok = wait_for_pending(self, &pending);
        let out = if ok {
            self.extract_mapped_rgba(
                &pending.buf,
                pending.padded_bpr,
                pending.width,
                pending.height,
            )
        } else {
            Vec::new()
        };
        pending.buf.unmap();
        drop(pending._lease);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_render_and_copy(
        &self,
        preferred_slot: usize,
        source_bgra: &[u8],
        source_id: Option<u64>,
        src_w: u32,
        src_h: u32,
        out_w: u32,
        out_h: u32,
        scene: &Scene,
        bg: BgFill,
        camera: Option<CameraImage<'_>>,
        quality: RenderQuality,
    ) -> Option<PendingReadback> {
        if !self.valid_frame(source_bgra, src_w, src_h)
            || camera.is_some_and(|img| !self.valid_frame(img.bgra, img.width, img.height))
        {
            return None;
        }
        if !frame_fits(&self.device.limits(), out_w, out_h) {
            self.failures.record(SIZE_FAILURE);
            return None;
        }
        let lease = self.readback_slots.acquire(preferred_slot);
        let layout = &scene.layout;

        let mut cache_guard = self.cache.lock().expect("composite cache poisoned");
        let backdrop = self.backdrop.lock().expect("backdrop poisoned");
        let CacheState {
            source: source_slot,
            source_gen_counter,
            targets,
            lru_tick,
            pointer_layer,
        } = &mut *cache_guard;

        if !source_slot
            .as_ref()
            .is_some_and(|s| s.src_w == src_w && s.src_h == src_h)
        {
            *source_gen_counter += 1;
            *source_slot = Some(self.build_source_cache(src_w, src_h, *source_gen_counter));
        }
        let source = source_slot.as_mut().expect("source cache just populated");

        *lru_tick += 1;
        let tick = *lru_tick;
        let target_idx = if targets[0]
            .as_ref()
            .is_some_and(|t| t.out_w == out_w && t.out_h == out_h)
        {
            0
        } else if targets[1]
            .as_ref()
            .is_some_and(|t| t.out_w == out_w && t.out_h == out_h)
        {
            1
        } else {
            let idx = if targets[0].is_none() {
                0
            } else if targets[1].is_none() {
                1
            } else {
                let t0 = targets[0].as_ref().map_or(0, |t| t.last_used);
                let t1 = targets[1].as_ref().map_or(0, |t| t.last_used);
                usize::from(t1 < t0)
            };
            targets[idx] = Some(self.build_target_cache(out_w, out_h, tick, source, &backdrop));
            idx
        };
        let target = targets[target_idx]
            .as_mut()
            .expect("target cache just populated");
        target.last_used = tick;

        if target.source_generation != source.generation
            || target.backdrop_generation != backdrop.generation
        {
            target.bind_group = self.bind_composite(&target.ubuf, &source.src_view, &backdrop.view);
            target.source_generation = source.generation;
            target.backdrop_generation = backdrop.generation;
        }

        let uploaded = source_id.is_some() && source.source_id == source_id;
        source.source_id = source_id;

        if !uploaded {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &source.src_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                source_bgra,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(src_w * 4),
                    rows_per_image: Some(src_h),
                },
                wgpu::Extent3d {
                    width: src_w,
                    height: src_h,
                    depth_or_array_layers: 1,
                },
            );
            source.valid_mips = 1;
        }

        let (src, dst, shadow) = (layout.src_rect, layout.dst_rect, layout.shadow);
        let is_preview = quality == RenderQuality::Preview;
        let blur_active = scene.blur_from.is_some() && !self.is_software && !is_preview;
        let (prev_rect, cur_rect) = if blur_active {
            (scene.blur_from.unwrap_or(src), scene.blur_to.unwrap_or(src))
        } else {
            (src, src)
        };

        let span_of = |r: NormRect| -> f64 {
            ((r.w * f64::from(src_w)) / dst.w.max(1e-6))
                .max((r.h * f64::from(src_h)) / dst.h.max(1e-6))
        };
        let mut max_span = span_of(src);
        if blur_active {
            max_span = max_span.max(span_of(prev_rect)).max(span_of(cur_rect));
        }
        // Cap mip generation to the levels actually needed by `max_span` (across both
        // current crop and motion-blur endpoints), or full mips when `BgFill::Blur` is on.
        let needed_mips = if self.mip_blit.is_none() || source.src_mip_levels <= 1 {
            1
        } else if matches!(bg, BgFill::Blur { .. }) {
            source.src_mip_levels
        } else if max_span > 2.0 {
            let highest = (max_span.log2().ceil() as u32).max(1);
            (highest + 1).min(source.src_mip_levels)
        } else {
            1
        };
        let mip_pass_range = if self.mip_blit.is_some() && needed_mips > source.valid_mips {
            let start = source.valid_mips.saturating_sub(1) as usize;
            let end = needed_mips.saturating_sub(1) as usize;
            Some(start..end)
        } else {
            None
        };

        let blur = if blur_active { 1.0 } else { 0.0 };
        let max_taps = if blur_active || is_preview {
            MAX_TAPS_BLURRED
        } else {
            MAX_TAPS
        };
        let taps = if self.is_software {
            [1.0, 1.0]
        } else {
            [
                area_taps(src.w, src_w, dst.w, max_taps),
                area_taps(src.h, src_h, dst.h, max_taps),
            ]
        };
        let kernel_x = area_kernel(taps[0] as u32, src.w * f64::from(src_w) / dst.w.max(1e-6));
        let kernel_y = area_kernel(taps[1] as u32, src.h * f64::from(src_h) / dst.h.max(1e-6));
        let quality_mode = if self.is_software {
            2.0
        } else if is_preview {
            1.0
        } else {
            0.0
        };
        let (bg_c0, bg_c1, bg_dir, bg_mode, bg_blur_lod) = match bg {
            BgFill::Solid(c) => {
                let lin = srgb_rgba_to_linear(c);
                (lin, lin, [0.0, 1.0], 0.0, 4.5)
            }
            BgFill::Gradient { color, color2, dir } => (
                srgb_rgba_to_linear(color),
                srgb_rgba_to_linear(color2),
                dir,
                0.0,
                4.5,
            ),
            BgFill::Image => ([0.0; 4], [0.0; 4], [0.0, 1.0], 1.0, 4.5),
            BgFill::Blur { radius } => (
                [0.0; 4],
                [0.0; 4],
                [0.0, 1.0],
                2.0,
                blur_lod_for_radius(radius),
            ),
        };
        let has_pad = dst.x > 0.5
            || dst.y > 0.5
            || (dst.x + dst.w) < f64::from(out_w) - 0.5
            || (dst.y + dst.h) < f64::from(out_h) - 0.5;
        let framed = has_pad || layout.corner_radius_px > 0.0;

        let uniforms = Uniforms {
            out_size: [out_w as f32, out_h as f32],
            src_min: [cur_rect.x as f32, cur_rect.y as f32],
            src_size: [cur_rect.w as f32, cur_rect.h as f32],
            dst_min: [dst.x as f32, dst.y as f32],
            dst_size: [dst.w as f32, dst.h as f32],
            corner_px: layout.corner_radius_px as f32,
            quality: quality_mode,
            bg: bg_c0,
            bg2: bg_c1,
            bg_dir,
            use_mips: source.valid_mips.max(needed_mips).saturating_sub(1) as f32,
            bg_use_mips: if backdrop.has_mips { 1.0 } else { 0.0 },
            prev_min: [prev_rect.x as f32, prev_rect.y as f32],
            prev_size: [prev_rect.w as f32, prev_rect.h as f32],
            blur,
            bg_mode,
            bg_scale: cover_scale((out_w, out_h), (backdrop.width, backdrop.height)),
            shadow: [
                shadow.dx as f32,
                shadow.dy as f32,
                shadow.blur as f32,
                shadow.strength as f32,
            ],
            shadow_color: [
                srgb_f32_to_linear(shadow.color[0]),
                srgb_f32_to_linear(shadow.color[1]),
                srgb_f32_to_linear(shadow.color[2]),
                if framed { 1.0 } else { 0.0 },
            ],
            taps,
            src_dims: [src_w as f32, src_h as f32],
            kernel_x,
            kernel_y,
            mosaic: {
                let mut rects = [[0.0; 4]; MAX_MOSAICS];
                for (m_slot, rect) in rects.iter_mut().zip(&scene.mosaics) {
                    *m_slot = *rect;
                }
                rects
            },
            mosaic_count: scene.mosaics.len().min(MAX_MOSAICS) as f32,
            mosaic_px: (out_h as f32 * MOSAIC_CELL).max(4.0),
            bg_blur_lod,
            _pad4: 0.0,
        };
        self.queue
            .write_buffer(&target.ubuf, 0, bytemuck::bytes_of(&uniforms));

        let mut camera_guard = self.camera_cache.lock().expect("camera cache poisoned");
        let (bubble, regen_cam_mips) =
            self.prepare_camera(&mut camera_guard, scene, camera, (out_w, out_h));

        let has_text =
            !scene.texts.is_empty() || !scene.key_texts.is_empty() || scene.caption.is_some();
        let mut text_guard = if has_text {
            Some(self.text.lock().expect("text state poisoned"))
        } else {
            None
        };
        let mut caption_plate = None;
        let mut highlights = std::borrow::Cow::Borrowed(scene.highlights.as_slice());
        let mut key_shift = 0.0;
        let mut prepared_key: Option<PreparedTextKey> = None;
        if let Some(text_guard) = text_guard.as_deref_mut() {
            let TextState {
                font_system,
                label_cache,
                label_cache_gen,
                caption_cache,
                caption_gen,
                ..
            } = text_guard;
            let label_count = scene.texts.len() + scene.key_texts.len();
            let mut areas = Vec::with_capacity(label_count);
            if label_count > 0 {
                let any_miss = scene
                    .texts
                    .iter()
                    .chain(&scene.key_texts)
                    .any(|label| !label_cache.iter().any(|(k, _, _)| k.matches(label)));
                if label_cache.len() > MAX_LABEL_CACHE && any_miss {
                    label_cache.clear();
                    *label_cache_gen += 1;
                }
                for label in scene.texts.iter().chain(&scene.key_texts) {
                    let idx = if let Some(pos) =
                        label_cache.iter().position(|(k, _, _)| k.matches(label))
                    {
                        pos
                    } else {
                        let metrics =
                            Metrics::new(label.font_px as f32, label.font_px as f32 * 1.25);
                        let mut buf = TextBuffer::new(font_system, metrics);
                        let family = if label.font.is_empty() {
                            Family::SansSerif
                        } else {
                            Family::Name(label.font.as_str())
                        };
                        let mut attrs = Attrs::new().family(family);
                        if label.bold {
                            attrs = attrs.weight(Weight::BOLD);
                        }
                        if label.italic {
                            attrs = attrs.style(Style::Italic);
                        }
                        buf.set_text(font_system, &label.text, &attrs, Shaping::Advanced);
                        let size = label_size(&buf, f64::from(metrics.line_height));
                        label_cache.push((LabelKey::from_label(label), buf, size));
                        label_cache.len() - 1
                    };
                    let (mut left, mut top) = (label.x, label.y);
                    if let Some(i) = label.backing {
                        let size = label_cache[idx].2;
                        if let Some(disc) = highlights.get(i).filter(|h| h.ellipse) {
                            (left, top) = size.centered(disc);
                        } else if let Some(plate) = highlights.to_mut().get_mut(i) {
                            size.fit_plate(plate, label.font_px);
                        }
                    }
                    areas.push(TextAreaSig {
                        label_idx: idx,
                        left_bits: (left as f32).to_bits(),
                        top_bits: (top as f32).to_bits(),
                        rgba: [
                            (label.color.r * 255.0) as u8,
                            (label.color.g * 255.0) as u8,
                            (label.color.b * 255.0) as u8,
                            (label.color.a * 255.0) as u8,
                        ],
                    });
                }
            }
            let cap_gen_opt = if let Some(c) = scene.caption.as_ref() {
                if caption_cache.as_ref().is_none_or(|(k, _)| !k.matches(c)) {
                    let cap_key = CaptionKey {
                        text: c.text.clone(),
                        font_px: c.font_px,
                        max_w: c.max_w,
                        center_x: c.center_x,
                        edge_y: c.edge_y,
                        from_top: c.from_top,
                    };
                    *caption_cache = Some((cap_key, shape_caption(font_system, c)));
                    *caption_gen += 1;
                }
                caption_plate = caption_cache.as_ref().map(|(_, ct)| ct.plate);
                if !c.from_top {
                    if let (Some(plate), Some(chip)) = (caption_plate, scene.key_chips.first()) {
                        key_shift = chip_shift(chip, plate.y, f64::from(out_h));
                        for area in &mut areas[scene.texts.len()..] {
                            let y = f32::from_bits(area.top_bits);
                            area.top_bits = (y + key_shift as f32).to_bits();
                        }
                    }
                }
                Some(*caption_gen)
            } else {
                None
            };
            prepared_key = Some(PreparedTextKey {
                out_w,
                out_h,
                label_cache_gen: *label_cache_gen,
                areas,
                caption_gen: cap_gen_opt,
            });
        }

        target.shape_verts.clear();
        target.layer_verts.clear();
        fill_shape_vertices(
            &mut target.shape_verts,
            scene,
            &highlights,
            key_shift,
            caption_plate.as_ref(),
            (out_w, out_h),
        );

        let pointer_guard = self.pointer.lock().expect("pointer poisoned");
        let mut picture = None;
        if let Some(mut c) = scene.cursor {
            let wants_picture = c.look == PointerLook::Image;
            match (wants_picture, pointer_guard.as_ref()) {
                (true, Some(pic)) => {
                    let uniforms = picture_uniforms(&c, (pic.width, pic.height), (out_w, out_h));
                    self.queue
                        .write_buffer(&pic.ubuf, 0, bytemuck::bytes_of(&uniforms));
                    picture = Some(pic);
                }
                _ => {
                    if wants_picture {
                        c.look = PointerLook::Classic;
                    }
                    let is_multipart =
                        c.look == PointerLook::Classic && pointer_parts(c.shape).is_some();
                    let opacity = c.group_opacity();
                    if is_multipart || opacity < 0.999 {
                        let layer = pointer_layer.get_or_insert_with(|| self.build_pointer_layer());
                        let (local_c, uniforms) =
                            local_pointer_mapping(c, (out_w, out_h), is_multipart);
                        self.queue
                            .write_buffer(&layer.ubuf, 0, bytemuck::bytes_of(&uniforms));
                        fill_pointer_vertices_ex(&mut target.layer_verts, &local_c, !is_multipart);
                    } else {
                        fill_pointer_vertices(&mut target.shape_verts, &c);
                    }
                }
            }
        }

        let max = self.device.limits().max_buffer_size;
        if !vertices_fit(target.shape_verts.len(), max)
            || !vertices_fit(target.layer_verts.len(), max)
        {
            self.failures.record(VERTEX_FAILURE);
            return None;
        }
        let shape_bytes = self.upload_vertices(
            &mut target.shape_vbuf,
            "vuoom-shape-verts",
            &target.shape_verts,
        );
        let layer_bytes = self.upload_vertices(
            &mut target.layer_vbuf,
            "vuoom-layer-verts",
            &target.layer_verts,
        );

        if let (Some(text_guard), Some(key)) = (text_guard.as_deref_mut(), prepared_key) {
            if text_guard.last_text_key.as_ref() != Some(&key) {
                let TextState {
                    font_system,
                    swash_cache,
                    atlas,
                    viewport,
                    renderer,
                    label_cache,
                    caption_cache,
                    last_text_key,
                    ..
                } = text_guard;
                viewport.update(
                    &self.queue,
                    Resolution {
                        width: out_w,
                        height: out_h,
                    },
                );
                let mut text_areas: Vec<TextArea> = key
                    .areas
                    .iter()
                    .map(|area| TextArea {
                        buffer: &label_cache[area.label_idx].1,
                        left: f32::from_bits(area.left_bits),
                        top: f32::from_bits(area.top_bits),
                        scale: 1.0,
                        bounds: TextBounds {
                            left: 0,
                            top: 0,
                            right: out_w as i32,
                            bottom: out_h as i32,
                        },
                        default_color: GlyphColor::rgba(
                            area.rgba[0],
                            area.rgba[1],
                            area.rgba[2],
                            area.rgba[3],
                        ),
                        custom_glyphs: &[],
                    })
                    .collect();
                if scene.caption.is_some() {
                    if let Some((_, c)) = caption_cache.as_ref() {
                        text_areas.push(TextArea {
                            buffer: &c.buffer,
                            left: c.left,
                            top: c.top,
                            scale: 1.0,
                            bounds: TextBounds {
                                left: 0,
                                top: 0,
                                right: out_w as i32,
                                bottom: out_h as i32,
                            },
                            default_color: GlyphColor::rgb(255, 255, 255),
                            custom_glyphs: &[],
                        });
                    }
                }
                let prepared = prepare_with_retry(|retry| {
                    if retry {
                        atlas.trim();
                    }
                    renderer
                        .prepare(
                            &self.device,
                            &self.queue,
                            font_system,
                            atlas,
                            viewport,
                            text_areas.iter().cloned(),
                            swash_cache,
                        )
                        .is_ok()
                });
                if !prepared {
                    self.failures.text_failed(last_text_key);
                    return None;
                }
                *last_text_key = Some(key);
            }
        }

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        if let Some(range) = mip_pass_range {
            if let Some(blit) = self.mip_blit.as_ref() {
                encode_mip_passes(&mut encoder, blit, &source.src_mip_passes[range]);
            }
        }
        if regen_cam_mips {
            if let (Some(blit), Some(cam)) = (self.mip_blit.as_ref(), camera_guard.as_ref()) {
                encode_mip_passes(&mut encoder, blit, &cam.mip_passes);
            }
        }
        if let (Some(bytes), Some((vbuf, _)), Some(layer)) =
            (layer_bytes, &target.layer_vbuf, pointer_layer.as_ref())
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("vuoom-pointer-layer-local"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &layer.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.shape_pipeline);
            pass.set_bind_group(0, &layer.shape_bind_group, &[]);
            pass.set_vertex_buffer(0, vbuf.slice(0..bytes));
            pass.draw(0..target.layer_verts.len() as u32, 0..1);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("vuoom-composite-scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &target.bind_group, &[]);
            pass.draw(0..3, 0..1);
            if let Some(cam) = camera_guard.as_ref().filter(|_| bubble) {
                pass.set_pipeline(&self.camera_pipeline);
                pass.set_bind_group(0, &cam.bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
            if let (Some(bytes), Some((vbuf, _))) = (shape_bytes, &target.shape_vbuf) {
                pass.set_pipeline(&self.shape_pipeline);
                pass.set_bind_group(0, &target.shape_bind_group, &[]);
                pass.set_vertex_buffer(0, vbuf.slice(0..bytes));
                pass.draw(0..target.shape_verts.len() as u32, 0..1);
            }
            let sprite = match picture {
                Some(pic) => Some(&pic.bind_group),
                None => layer_bytes.and_then(|_| pointer_layer.as_ref().map(|l| &l.bind_group)),
            };
            if let Some(bind_group) = sprite {
                pass.set_pipeline(&self.sprite_pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
            if let Some(text_guard) = text_guard.as_deref_mut() {
                if text_guard
                    .renderer
                    .render(&text_guard.atlas, &text_guard.viewport, &mut pass)
                    .is_err()
                {
                    self.failures.text_failed(&mut text_guard.last_text_key);
                    return None;
                }
            }
        }

        // Single-frame previews usually need only one slot.
        let size = u64::from(target.padded_bpr) * u64::from(out_h);
        let buf = lease.buffer(&mut target.readback, || {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("vuoom-readback"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.padded_bpr),
                    rows_per_image: Some(out_h),
                },
            },
            wgpu::Extent3d {
                width: out_w,
                height: out_h,
                depth_or_array_layers: 1,
            },
        );
        let sub_idx = self.queue.submit(Some(encoder.finish()));
        // A rejected frame never submitted its mip passes.
        source.valid_mips = source.valid_mips.max(needed_mips);
        if regen_cam_mips {
            if let Some(cam) = camera_guard.as_mut() {
                cam.mips_valid = true;
            }
        }
        if let Some(text_guard) = text_guard.as_deref_mut() {
            text_guard.frames_since_trim += 1;
            if text_guard.frames_since_trim >= ATLAS_TRIM_INTERVAL {
                text_guard.atlas.trim();
                text_guard.frames_since_trim = 0;
                text_guard.last_text_key = None;
            }
        }

        let status = self.map_readback(&buf);
        Some(PendingReadback {
            _lease: lease,
            buf,
            sub_idx,
            status,
            padded_bpr: target.padded_bpr,
            width: out_w,
            height: out_h,
        })
    }
}

/// A caption ready to draw: its shaped text, the plate behind it, and where the text goes.
struct CaptionText {
    buffer: TextBuffer,
    plate: ResolvedHighlight,
    left: f32,
    top: f32,
}

// Glyphon can run out of atlas space while earlier frames still pin their glyphs.
fn prepare_with_retry(mut prepare: impl FnMut(bool) -> bool) -> bool {
    prepare(false) || prepare(true)
}

#[derive(Clone, Copy)]
struct LabelSize {
    w: f64,
    h: f64,
}

impl LabelSize {
    fn centered(self, disc: &ResolvedHighlight) -> (f64, f64) {
        (
            disc.x + (disc.w - self.w) / 2.0,
            disc.y + (disc.h - self.h) / 2.0,
        )
    }

    fn fit_plate(self, plate: &mut ResolvedHighlight, font: f64) {
        plate.w = self.w + font * 0.6;
        plate.h = self.h + font * 0.32;
        plate.corner_radius_px = (font * 0.25).min(plate.h * 0.45);
    }
}

fn label_size(buffer: &TextBuffer, line_h: f64) -> LabelSize {
    let mut widest = 0.0_f64;
    let mut lines = 0_u32;
    for run in buffer.layout_runs() {
        widest = widest.max(f64::from(run.line_w));
        lines += 1;
    }
    LabelSize {
        w: widest,
        h: f64::from(lines.max(1)) * line_h,
    }
}

fn chip_shift(chip: &ResolvedHighlight, plate_top: f64, oh: f64) -> f64 {
    (oh * 0.94).min(plate_top - 0.012 * oh) - (chip.y + chip.h)
}

/// Wrap a caption to its width, center every line, and measure it to size its plate.
fn shape_caption(fs: &mut FontSystem, c: &ResolvedCaption) -> CaptionText {
    let line_h = c.font_px * ResolvedCaption::LINE;
    let metrics = Metrics::new(c.font_px as f32, line_h as f32);
    let mut buffer = TextBuffer::new(fs, metrics);
    buffer.set_size(fs, Some(c.max_w as f32), None);
    let sans = Attrs::new().family(Family::SansSerif);
    let attrs = sans.weight(Weight::SEMIBOLD);
    buffer.set_text(fs, &c.text, &attrs, Shaping::Advanced);
    for line in &mut buffer.lines {
        line.set_align(Some(glyphon::cosmic_text::Align::Center));
    }
    buffer.shape_until_scroll(fs, false);
    let LabelSize {
        w: widest,
        h: text_h,
    } = label_size(&buffer, line_h);
    let pad_x = c.font_px * ResolvedCaption::PAD_X;
    let pad_y = c.font_px * ResolvedCaption::PAD_Y;
    let top = if c.from_top {
        c.edge_y + pad_y
    } else {
        c.edge_y - pad_y - text_h
    };
    let plate_w = widest + 2.0 * pad_x;
    let plate_h = text_h + 2.0 * pad_y;
    let plate = ResolvedHighlight {
        x: c.center_x - plate_w / 2.0,
        y: top - pad_y,
        w: plate_w,
        h: plate_h,
        thickness_px: 0.0,
        filled: true,
        ellipse: false,
        corner_radius_px: (c.font_px * 0.30).min(plate_h * 0.45),
        rim: true,
        inverted: false,
        color: Color::rgb(0.04, 0.04, 0.05).with_alpha(0.75),
    };
    CaptionText {
        buffer,
        plate,
        left: (c.center_x - c.max_w / 2.0) as f32,
        top: top as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_labels_fit_proportional_text_and_center_badges() {
        let mut fs = FontSystem::new_with_locale_and_db("en-US".into(), fontdb::Database::new());
        load_bundled_fonts(&mut fs);
        let mut buf = TextBuffer::new(&mut fs, Metrics::new(20.0, 25.0));
        let attrs = Attrs::new()
            .family(Family::Name("Poppins"))
            .weight(Weight::BOLD);
        buf.set_text(&mut fs, "iiii", &attrs, Shaping::Advanced);
        let narrow = label_size(&buf, 25.0);
        buf.set_text(&mut fs, "iiii\nWWWW", &attrs, Shaping::Advanced);
        let wide = label_size(&buf, 25.0);
        assert!(wide.w > narrow.w);
        assert_eq!(wide.h, 50.0);
        let mut plate = sample_plate();
        wide.fit_plate(&mut plate, 20.0);
        assert_eq!(plate.w, wide.w + 12.0);
        assert_eq!(plate.h, 56.4);
        let (x, y) = narrow.centered(&plate);
        assert!((x + narrow.w / 2.0 - (plate.x + plate.w / 2.0)).abs() < 1e-6);
        assert_eq!(y + narrow.h / 2.0, plate.y + plate.h / 2.0);
    }

    fn sample_plate() -> ResolvedHighlight {
        ResolvedHighlight {
            x: 100.0,
            y: 800.0,
            w: 100.0,
            h: 50.0,
            thickness_px: 0.0,
            filled: true,
            ellipse: false,
            corner_radius_px: 0.0,
            rim: true,
            inverted: false,
            color: Color::BLACK,
        }
    }

    #[test]
    fn chips_clear_all_four_lines_of_a_bottom_caption() {
        let mut fs = FontSystem::new_with_locale_and_db("en-US".into(), fontdb::Database::new());
        load_bundled_fonts(&mut fs);
        fs.db_mut().set_sans_serif_family("Poppins");
        let caption = ResolvedCaption {
            text: "one\ntwo\nthree\nfour".into(),
            center_x: 500.0,
            edge_y: 950.0,
            from_top: false,
            max_w: 800.0,
            font_px: 40.0,
        };
        let plate = shape_caption(&mut fs, &caption).plate;
        let chip = sample_plate();
        let shift = chip_shift(&chip, plate.y, 1000.0);
        assert_eq!(plate.h, 220.0);
        assert_eq!(chip.y + chip.h + shift, plate.y - 12.0);
    }

    #[test]
    fn glyph_failure_retries_once_and_invalidates_the_previous_key() {
        let mut attempts = Vec::new();
        assert!(!prepare_with_retry(|retry| {
            attempts.push(retry);
            false
        }));
        assert_eq!(attempts, [false, true]);
        assert!(prepare_with_retry(|retry| retry));
        let errors = RenderFailures::default();
        let mut key = Some(1);
        errors.text_failed(&mut key);
        assert_eq!(key, None);
        assert_eq!(errors.take().as_deref(), Some(TEXT_FAILURE));
    }

    #[test]
    fn fallback_keeps_other_hardware_ahead_of_software() {
        use wgpu::DeviceType::{Cpu, DiscreteGpu, IntegratedGpu};
        let mut devices = [DiscreteGpu, Cpu, IntegratedGpu];
        devices.sort_by_key(|kind| software_last(*kind));
        assert_eq!(devices, [DiscreteGpu, IntegratedGpu, Cpu]);
    }

    #[test]
    fn staging_slots_allocate_only_on_use() {
        let pool = ReadbackSlotPool::new();
        let mut slots = [None, None];
        let first = pool.acquire(0).buffer(&mut slots, || 1);
        let lease = pool.acquire(0);
        let again = lease.buffer(&mut slots, || panic!("already allocated"));
        assert!(Arc::ptr_eq(&first, &again));
        assert!(slots[1].is_none());
        let other = pool.acquire(0).buffer(&mut slots, || 2);
        assert_eq!(*other, 2);
        assert!(slots[1].is_some());
    }

    #[test]
    fn frame_and_vertex_limits_include_padding_and_overflow() {
        let limits = wgpu::Limits {
            max_texture_dimension_2d: u32::MAX,
            max_buffer_size: 512,
            ..Default::default()
        };
        assert!(frame_fits(&limits, 64, 2));
        assert!(!frame_fits(&limits, 65, 2));
        assert!(!frame_fits(&limits, 0, 1));
        assert!(!frame_fits(&limits, u32::MAX, 1));
        assert!(!frame_fits(&limits, u32::MAX / 4, 1));
        assert!(!frame_fits(&wgpu::Limits::default(), 100_000, 1));
        let stride = size_of::<ShapeVertex>() as u64;
        assert!(vertices_fit(2, 2 * stride));
        assert!(!vertices_fit(3, 2 * stride));
        assert!(!vertices_fit(usize::MAX, u64::MAX));
    }

    #[test]
    fn failed_readbacks_stick_until_taken_and_device_loss_survives() {
        let errors = RenderFailures::default();
        assert!(errors.mapped(1));
        for status in [0, 2] {
            assert!(!errors.mapped(status));
            assert_eq!(errors.take().as_deref(), Some(GPU_FAILURE));
            assert_eq!(errors.take(), None);
            assert!(errors.mapped(1));
        }
        errors.device_failed();
        assert_eq!(errors.take().as_deref(), Some(GPU_FAILURE));
        assert!(!errors.mapped(1));
    }

    #[test]
    fn a_smaller_picture_takes_more_samples() {
        // 1:1, magnified, and a hair over 1:1: a single sample.
        assert_eq!(area_taps(1.0, 1920, 1920.0, MAX_TAPS), 1.0);
        assert_eq!(area_taps(0.5, 1920, 1920.0, MAX_TAPS), 1.0);
        assert_eq!(area_taps(1.0, 1921, 1920.0, MAX_TAPS), 1.0);
        // Tiny shrink (1.03x..=1.15x): gentle 2-tap area filter.
        assert_eq!(area_taps(1.0, 1920, 1750.0, MAX_TAPS), 2.0);
        // Past that (e.g. 1440p/4K -> 1080p): the area samples and the sharpening pair.
        assert_eq!(area_taps(1.0, 1920, 960.0, MAX_TAPS), 4.0);
        assert_eq!(area_taps(1.0, 2560, 1920.0, MAX_TAPS), 4.0);
        // 4K down to 1000 px: capped.
        assert_eq!(area_taps(1.0, 3840, 1000.0, MAX_TAPS), 4.0);
        assert_eq!(area_taps(1.0, 3840, 1000.0, MAX_TAPS_BLURRED), 2.0);
    }

    #[test]
    fn shrinking_keeps_brightness_even_lines_and_never_jumps() {
        // One axis of the shader's sampler: `source` through bilinear taps about `at`.
        let sample = |span: f64, at: f64, source: &dyn Fn(i64) -> f64| {
            let n = area_taps(span, 1, 1.0, MAX_TAPS) as u32;
            let kernel = area_kernel(n, span);
            let bilinear = |x: f64| {
                let (i, f) = ((x - 0.5).floor(), (x - 0.5).fract());
                let f = if f < 0.0 { f + 1.0 } else { f };
                source(i as i64) * (1.0 - f) + source(i as i64 + 1) * f
            };
            (0..n)
                .map(|j| {
                    let pair = j.min(n - 1 - j) as usize;
                    let dir = f64::from((2 * j as i32 - (n as i32 - 1)).signum());
                    let x = at + dir * f64::from(kernel[pair]) * span;
                    f64::from(kernel[pair + 2]) * bilinear(x)
                })
                .sum::<f64>()
        };
        let white = |_: i64| 1.0;
        let edge = |i: i64| f64::from(u8::from(i >= 10));
        let mut before: Option<f64> = None;
        for i in 1000..=2200 {
            let span = f64::from(i) / 1000.0;
            // Flat areas keep their brightness.
            assert!((sample(span, 10.3, &white) - 1.0).abs() < 1e-5, "{span}");
            // An edge changes smoothly as the reduction does.
            let now = sample(span, 10.3, &edge);
            assert!(before.is_none_or(|b| (now - b).abs() < 0.02), "{span}");
            before = Some(now);
        }
        // One-pixel stripes at 1.5x: two in three output pixels can't be alike, but no line
        // may vanish or swallow its neighbor.
        let stripes = |i: i64| (i.rem_euclid(2)) as f64;
        for k in 4..16 {
            let v = sample(1.5, (f64::from(k) + 0.5) * 1.5, &stripes);
            assert!((0.25..=0.75).contains(&v), "pixel {k}: {v}");
        }
        // Exactly half size: each output pixel is the average of its two, slightly sharpened.
        assert!((sample(2.0, 11.0, &edge) - 1.0).abs() < 0.11);
        assert!(sample(2.0, 9.0, &edge).abs() < 0.11);
    }

    #[test]
    fn a_backdrop_picture_covers_the_frame() {
        let [x, y] = cover_scale((1920, 1080), (1920, 1080));
        assert!((x - 1.0).abs() < 1e-6 && (y - 1.0).abs() < 1e-6);
        // A square picture behind a wide frame: all its width, the middle of its height.
        let [x, y] = cover_scale((1600, 900), (1000, 1000));
        assert!((x - 1.0).abs() < 1e-6 && (y - 0.5625).abs() < 1e-6);
        // A wide picture behind a tall frame: the middle of its width.
        let [x, y] = cover_scale((900, 1600), (1600, 900));
        assert!((x - 0.316_406_25).abs() < 1e-6 && (y - 1.0).abs() < 1e-6);
    }

    #[test]
    fn camera_frames_are_center_cropped_and_mirrored() {
        // 16:9 into a circle: the middle square.
        let (min, size) = camera_crop(1600, 900, 1.0, false);
        assert!((size[0] - 0.5625).abs() < 1e-6);
        assert!((size[1] - 1.0).abs() < 1e-6);
        assert!((min[0] - 0.21875).abs() < 1e-6);
        assert!(min[1].abs() < 1e-6);
        // Mirrored: the same span, right to left.
        let (min, size) = camera_crop(1600, 900, 1.0, true);
        assert!((min[0] - 0.78125).abs() < 1e-6);
        assert!((size[0] + 0.5625).abs() < 1e-6);
        // 4:3 into 16:9: a band across the middle.
        let (min, size) = camera_crop(640, 480, 16.0 / 9.0, false);
        assert!((size[0] - 1.0).abs() < 1e-6);
        assert!((size[1] - 0.75).abs() < 1e-6);
        assert!((min[1] - 0.125).abs() < 1e-6);
    }
    use crate::layout::{CompositeLayout, PxRect};

    #[test]
    fn clear_renders_and_reads_back() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        let px = compositor.clear_to_rgba(2, 2, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(px.len(), 2 * 2 * 4);
        assert!(px[0] > 200 && px[1] < 50 && px[2] < 50 && px[3] > 200);
    }

    #[test]
    fn composite_produces_full_frame() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        let source = vec![255u8; 4 * 4 * 4]; // 4x4 white BGRA
        let layout = CompositeLayout {
            src_rect: NormRect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            dst_rect: PxRect {
                x: 1.0,
                y: 1.0,
                w: 6.0,
                h: 6.0,
            },
            corner_radius_px: 1.0,
            shadow: crate::layout::PxShadow::default(),
        };
        // Minimal scene (no annotations) exercises the same composite pipeline as export.
        let scene = Scene {
            layout,
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: Vec::new(),
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: None,
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let px = compositor.composite_scene(
            &source,
            None,
            4,
            4,
            8,
            8,
            &scene,
            BgFill::solid([0.0, 0.0, 0.0, 1.0]),
            None,
        );
        assert_eq!(px.len(), 8 * 8 * 4);
    }

    #[test]
    fn pictures_premultiply_and_halve_evenly() {
        let mut px = vec![200, 100, 50, 128, 9, 9, 9, 0];
        premultiply(&mut px);
        assert_eq!(px, [100, 50, 25, 128, 0, 0, 0, 0]);

        // Linear-light mip halving avoids gamma darkening: alternating black and white pixels
        // halve to ~188 sRGB (50% linear luminance) rather than darkened ~128.
        let mut checker = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4 {
            for x in 0..4 {
                let c = if (x + y) % 2 == 0 { 255u8 } else { 0u8 };
                checker.extend_from_slice(&[c, c, c, 255]);
            }
        }
        let checker_levels = mip_chain_linear(&checker, 4, 4, POINTER_MAX);
        assert_eq!(checker_levels.len(), 3); // 4x4, 2x2, 1x1
        let mip1 = &checker_levels[1].0;
        assert!(
            (184..=192).contains(&mip1[0]) && mip1[3] == 255,
            "expected ~188 linear-light mip average, got {:?}",
            &mip1[..4]
        );

        // Translucent white edge next to transparent pixels retains full straight white
        // without dark fringe bleeding.
        let edge: Vec<u8> = [
            [255u8, 255, 255, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ]
        .into_iter()
        .flatten()
        .collect();
        let edge_levels = mip_chain_linear(&edge, 2, 2, POINTER_MAX);
        assert_eq!(edge_levels[1].0, [128, 128, 128, 128]);

        // A tall picture is shrunk to fit, then mipmapped down to a single pixel.
        let levels = mip_chain_linear(&vec![255; 40 * 1200 * 4], 40, 1200, POINTER_MAX);
        let sizes: Vec<(u32, u32)> = levels.iter().map(|l| (l.1, l.2)).collect();
        assert_eq!(sizes[0], (10, 300));
        assert_eq!(*sizes.last().unwrap(), (1, 1));
        let whole = |l: &(Vec<u8>, u32, u32)| l.0.len() == (l.1 * l.2 * 4) as usize;
        assert!(levels.iter().all(whole));
    }

    fn cursor_at_center(look: PointerLook, alpha: f64) -> ResolvedCursor {
        ResolvedCursor {
            x: 32.0,
            y: 32.0,
            size: 40.0,
            press: 0.0,
            opacity: 1.0,
            shape: vuoom_project::PointerShape::Arrow,
            color: None,
            halo: false,
            look,
            hotspot: [0.5, 0.5],
            alpha,
            shadow: true,
        }
    }

    #[test]
    fn a_picture_sits_on_its_hotspot() {
        let c = cursor_at_center(PointerLook::Image, 0.5);
        let u = picture_uniforms(&c, (20, 10), (64, 64));
        // As tall as the pointer, twice as wide, centered on the point.
        assert_eq!(u.rect_size, [80.0, 40.0]);
        assert_eq!(u.rect_min, [-8.0, 12.0]);
        assert!((u.opacity - 0.5).abs() < 1e-6);
        assert!(u.shadow_alpha > 0.0);
        let flat = ResolvedCursor { shadow: false, ..c };
        let flat = picture_uniforms(&flat, (20, 10), (64, 64));
        assert!(flat.shadow_alpha.abs() < f32::EPSILON);
    }

    /// The output pixel at the center of a 64×64 frame of black with `cursor` on it.
    fn center_pixel(compositor: &Compositor, cursor: ResolvedCursor) -> [u8; 4] {
        let source = [0u8, 0, 0, 255].repeat(64 * 64);
        let layout = CompositeLayout {
            src_rect: NormRect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            dst_rect: PxRect {
                x: 0.0,
                y: 0.0,
                w: 64.0,
                h: 64.0,
            },
            corner_radius_px: 0.0,
            shadow: crate::layout::PxShadow::default(),
        };
        let scene = Scene {
            layout,
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: Vec::new(),
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: Some(cursor),
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let bg = BgFill::solid([0.0, 0.0, 0.0, 1.0]);
        let px = compositor.composite_scene(&source, None, 64, 64, 64, 64, &scene, bg, None);
        let i = (32 * 64 + 32) * 4;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    }

    #[test]
    fn a_see_through_pointer_fades_as_one() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        // An opaque white dot covers the point.
        let solid = center_pixel(&compositor, cursor_at_center(PointerLook::Dot, 1.0));
        assert!(solid[..3].iter().all(|&v| v > 245), "{solid:?}");
        // Half see-through: half white over black. Its dark outline, under the body, must
        // not show through and darken it.
        let half = center_pixel(&compositor, cursor_at_center(PointerLook::Dot, 0.5));
        let mid = |v: &u8| (118..=138).contains(v);
        assert!(half[..3].iter().all(mid), "{half:?}");
    }

    #[test]
    fn a_picture_pointer_draws_its_picture() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        // No picture loaded yet: Vuoom's own arrow stands in (its tip is at the center,
        // so the pixel there is the arrow's light body or outline, not red).
        let fallback = center_pixel(&compositor, cursor_at_center(PointerLook::Image, 1.0));
        assert!(fallback[0] < 200 || fallback[1] > 100, "{fallback:?}");
        // An opaque red picture, BGRA.
        let red = [0u8, 0, 255, 255].repeat(8 * 8);
        compositor.set_pointer_image(Some((&red, 8, 8)));
        let px = center_pixel(&compositor, cursor_at_center(PointerLook::Image, 1.0));
        assert!(px[0] > 245 && px[1] < 10 && px[2] < 10, "{px:?}");
        let half = center_pixel(&compositor, cursor_at_center(PointerLook::Image, 0.5));
        assert!((118..=138).contains(&half[0]) && half[1] < 10, "{half:?}");
        // Dropped: back to the drawn pointer.
        compositor.set_pointer_image(None);
        let again = center_pixel(&compositor, cursor_at_center(PointerLook::Image, 1.0));
        assert_eq!(again, fallback);
    }

    #[test]
    fn export_stream_matches_composite_scene_for_plain_and_styled_frames() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        let src_a = [10u8, 20, 30, 255].repeat(8 * 8);
        let src_b = [40u8, 80, 120, 255].repeat(8 * 8);
        let plain_scene = Scene {
            layout: CompositeLayout {
                src_rect: NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                dst_rect: PxRect {
                    x: 0.0,
                    y: 0.0,
                    w: 8.0,
                    h: 8.0,
                },
                corner_radius_px: 0.0,
                shadow: crate::layout::PxShadow::default(),
            },
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: Vec::new(),
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: None,
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let styled_scene = Scene {
            layout: CompositeLayout {
                corner_radius_px: 2.0,
                ..plain_scene.layout
            },
            ..plain_scene.clone()
        };
        let bg = BgFill::solid([0.2, 0.4, 0.6, 1.0]);

        let expected = vec![
            compositor.composite_scene(&src_a, None, 8, 8, 8, 8, &plain_scene, bg, None),
            compositor.composite_scene(&src_a, None, 8, 8, 8, 8, &styled_scene, bg, None),
            compositor.composite_scene(&src_b, None, 8, 8, 8, 8, &styled_scene, bg, None),
        ];

        let mut actual = Vec::new();
        let mut stream = compositor.begin_export_stream();
        stream
            .push(&src_a, None, 8, 8, 8, 8, &plain_scene, bg, None, &mut |f| {
                actual.push(f);
                Ok::<(), ()>(())
            })
            .unwrap();
        stream
            .push(
                &src_a,
                None,
                8,
                8,
                8,
                8,
                &styled_scene,
                bg,
                None,
                &mut |f| {
                    actual.push(f);
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
        stream
            .push(
                &src_b,
                None,
                8,
                8,
                8,
                8,
                &styled_scene,
                bg,
                None,
                &mut |f| {
                    actual.push(f);
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
        stream
            .finish(&mut |f| {
                actual.push(f);
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(actual, expected);

        // Zero-copy mapped readback variant (`push_mapped`) produces identical tightly-packed rows.
        let mut mapped_actual: Vec<Vec<u8>> = Vec::new();
        let mut collect_mapped = |rows: &[u8], padded_bpr: u32, w: u32, h: u32| -> Result<(), ()> {
            let unpadded = (w * 4) as usize;
            let stride = padded_bpr as usize;
            let mut tight = Vec::with_capacity(unpadded * h as usize);
            for y in 0..h as usize {
                let start = y * stride;
                tight.extend_from_slice(&rows[start..start + unpadded]);
            }
            mapped_actual.push(tight);
            Ok(())
        };
        let mut mapped_stream = compositor.begin_export_stream();
        mapped_stream
            .push_mapped(
                &src_a,
                None,
                8,
                8,
                8,
                8,
                &plain_scene,
                bg,
                None,
                &mut collect_mapped,
            )
            .unwrap();
        mapped_stream
            .push_mapped(
                &src_a,
                None,
                8,
                8,
                8,
                8,
                &styled_scene,
                bg,
                None,
                &mut collect_mapped,
            )
            .unwrap();
        mapped_stream
            .push_mapped(
                &src_b,
                None,
                8,
                8,
                8,
                8,
                &styled_scene,
                bg,
                None,
                &mut collect_mapped,
            )
            .unwrap();
        mapped_stream.finish_mapped(&mut collect_mapped).unwrap();
        assert_eq!(mapped_actual, expected);

        // Early drop while a GPU frame is still in flight leaves staging buffers unmapped.
        let mut aborted = compositor.begin_export_stream();
        aborted
            .push(
                &src_b,
                None,
                8,
                8,
                8,
                8,
                &styled_scene,
                bg,
                None,
                &mut |_| Ok::<(), ()>(()),
            )
            .unwrap();
        drop(aborted);
        let after = compositor.composite_scene(&src_a, None, 8, 8, 8, 8, &styled_scene, bg, None);
        assert_eq!(after.len(), 8 * 8 * 4);
    }

    #[test]
    fn gpu_mipmaps_downscale_checkerboard_in_linear_light_without_aliasing() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        // 64x64 1px black/white checkerboard downscaled 4x to 16x16 (`span_px = 4.0 > 2.2`).
        let mut src = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64 {
            for x in 0..64 {
                let c = if (x + y) % 2 == 0 { 255u8 } else { 0u8 };
                src.extend_from_slice(&[c, c, c, 255]);
            }
        }
        let scene = Scene {
            layout: CompositeLayout {
                src_rect: NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                dst_rect: PxRect {
                    x: 0.0,
                    y: 0.0,
                    w: 16.0,
                    h: 16.0,
                },
                corner_radius_px: 0.0,
                shadow: crate::layout::PxShadow::default(),
            },
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: Vec::new(),
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: None,
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let bg = BgFill::solid([0.0, 0.0, 0.0, 1.0]);
        for quality in [RenderQuality::Export, RenderQuality::Preview] {
            let out = compositor.composite_scene_with_quality(
                &src,
                Some(1),
                64,
                64,
                16,
                16,
                &scene,
                bg,
                None,
                quality,
            );
            assert_eq!(out.len(), 16 * 16 * 4);
            // Interior pixel should average to ~188 sRGB (50% linear luminance) with no Moire.
            let i = (8 * 16 + 8) * 4;
            let px = &out[i..i + 4];
            assert!(
                (170..=205).contains(&px[0])
                    && (170..=205).contains(&px[1])
                    && (170..=205).contains(&px[2]),
                "quality={quality:?} expected linear-light mip average ~188, got {px:?}"
            );
        }
    }

    #[test]
    fn backdrop_mipmaps_render_scaled_wallpaper_in_linear_light() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        let mut wall = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64 {
            for x in 0..64 {
                let c = if (x + y) % 2 == 0 { 255u8 } else { 0u8 };
                wall.extend_from_slice(&[c, c, c, 255]);
            }
        }
        compositor.set_backdrop_image(Some((&wall, 64, 64)));
        let src = [0u8, 0, 0, 255].repeat(4 * 4);
        // Frame occupies tiny center so corner pixels show the scaled wallpaper backdrop.
        let scene = Scene {
            layout: CompositeLayout {
                src_rect: NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                dst_rect: PxRect {
                    x: 6.0,
                    y: 6.0,
                    w: 4.0,
                    h: 4.0,
                },
                corner_radius_px: 0.0,
                shadow: crate::layout::PxShadow::default(),
            },
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: Vec::new(),
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: None,
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let bg = BgFill::Image;
        let out = compositor.composite_scene(&src, None, 4, 4, 16, 16, &scene, bg, None);
        let px = &out[(2 * 16 + 2) * 4..(2 * 16 + 2) * 4 + 4];
        assert!(
            (170..=205).contains(&px[0]),
            "expected ~188 linear-light mipmapped wallpaper, got {px:?}"
        );
        compositor.set_backdrop_image(None);

        // `BgFill::Blur` renders a blurred backdrop from `src_tex` mips with zero extra textures,
        // and switching output sizes keeps `SourceCache` (generation + source_id) warm.
        let bright = [200u8, 200, 200, 255].repeat(64 * 64);
        let blurred_out = compositor.composite_scene(
            &bright,
            Some(42),
            64,
            64,
            16,
            16,
            &scene,
            BgFill::Blur { radius: 0.5 },
            None,
        );
        let bpx = &blurred_out[(2 * 16 + 2) * 4..(2 * 16 + 2) * 4 + 4];
        assert!(bpx[0] > 80 && bpx[3] == 255, "blur backdrop got {bpx:?}");
        let gen_before = compositor
            .cache
            .lock()
            .unwrap()
            .source
            .as_ref()
            .unwrap()
            .generation;
        let mut larger_scene = scene.clone();
        larger_scene.layout.dst_rect = PxRect {
            x: 8.0,
            y: 8.0,
            w: 16.0,
            h: 16.0,
        };
        let _ = compositor.composite_scene(
            &bright,
            Some(42),
            64,
            64,
            32,
            32,
            &larger_scene,
            BgFill::Blur { radius: 0.5 },
            None,
        );
        let guard = compositor.cache.lock().unwrap();
        assert_eq!(
            guard.source.as_ref().unwrap().generation,
            gen_before,
            "switching output size must not reallocate SourceCache"
        );
        assert!(
            guard.targets[0].is_some() && guard.targets[1].is_some(),
            "2-slot TargetCache keeps both output dimensions warm"
        );
    }

    #[test]
    fn cpu_cursor_fast_path_matches_gpu_for_dot_arrow_sprite_and_ripples() {
        let Some(compositor) = Compositor::new() else {
            eprintln!("no GPU adapter (CI without a GPU), skipping");
            return;
        };
        let source = [30u8, 60, 90, 255].repeat(64 * 64);
        let bg = BgFill::solid([0.0, 0.0, 0.0, 1.0]);
        let make_scene = |cursor: Option<ResolvedCursor>, with_ripple: bool| Scene {
            layout: CompositeLayout {
                src_rect: NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                dst_rect: PxRect {
                    x: 0.0,
                    y: 0.0,
                    w: 64.0,
                    h: 64.0,
                },
                corner_radius_px: 0.0,
                shadow: crate::layout::PxShadow::default(),
            },
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: if with_ripple {
                vec![ResolvedHighlight {
                    x: 16.0,
                    y: 16.0,
                    w: 32.0,
                    h: 32.0,
                    thickness_px: 3.0,
                    filled: false,
                    ellipse: true,
                    corner_radius_px: 0.0,
                    rim: false,
                    inverted: false,
                    color: Color::rgba(1.0, 0.9, 0.2, 0.7),
                }]
            } else {
                Vec::new()
            },
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor,
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };

        // Helper: force the exact same scene through the GPU pipeline for pixel comparison.
        let run_gpu = |scene: &Scene| -> Vec<u8> {
            let pending = compositor.submit_render_and_copy(
                0,
                &source,
                None,
                64,
                64,
                64,
                64,
                scene,
                bg,
                None,
                RenderQuality::Export,
            );
            compositor.finish_single_readback(pending.unwrap())
        };

        // 1. Opaque & semi-transparent Dot cursor + click ripple: exact SDF match.
        for alpha in [1.0, 0.5] {
            let scene = make_scene(Some(cursor_at_center(PointerLook::Dot, alpha)), true);
            assert!(is_plain_1to1_with_cursor(64, 64, 64, 64, &scene, None));
            assert!(!is_plain_1to1(64, 64, 64, 64, &scene, None));
            let cpu = compositor.composite_scene(&source, None, 64, 64, 64, 64, &scene, bg, None);
            let gpu = run_gpu(&scene);
            let max_diff = cpu
                .iter()
                .zip(&gpu)
                .map(|(&a, &b)| (i16::from(a) - i16::from(b)).abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 4,
                "Dot+ripple (alpha={alpha}) CPU vs GPU max channel diff = {max_diff}"
            );
        }

        // 2. Classic arrow cursor (both CPU fast path and GPU anti-aliased skirt path).
        let arrow_scene = make_scene(Some(cursor_at_center(PointerLook::Classic, 1.0)), false);
        let cpu_arrow =
            compositor.composite_scene(&source, None, 64, 64, 64, 64, &arrow_scene, bg, None);
        let gpu_arrow = run_gpu(&arrow_scene);
        // Interior body pixel (just down-right of tip (32, 32)) must be bright white on both.
        let body_i = (42 * 64 + 36) * 4;
        assert!(cpu_arrow[body_i] > 240 && gpu_arrow[body_i] > 240);

        // 3. Picture sprite cursor with shadow + alpha.
        let red = [0u8, 0, 255, 255].repeat(16 * 16);
        compositor.set_pointer_image(Some((&red, 16, 16)));
        let pic_scene = make_scene(Some(cursor_at_center(PointerLook::Image, 0.6)), false);
        let cpu_pic =
            compositor.composite_scene(&source, None, 64, 64, 64, 64, &pic_scene, bg, None);
        let gpu_pic = run_gpu(&pic_scene);
        let pic_diff = cpu_pic
            .iter()
            .zip(&gpu_pic)
            .map(|(&a, &b)| (i16::from(a) - i16::from(b)).abs())
            .max()
            .unwrap_or(0);
        assert!(
            pic_diff <= 3,
            "Picture sprite CPU vs GPU max channel diff = {pic_diff}"
        );
        compositor.set_pointer_image(None);
    }
}
