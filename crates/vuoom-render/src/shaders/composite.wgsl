// Vuoom composite shader: draws the styled linear-light backdrop (solid, gradient with
// subtle studio key light, mipmapped image, or mip-blurred recording), analytical 2-layer
// Gaussian window shadow, zoom/pan-cropped source with anti-ringed Catmull-Rom upscaling,
// precomputed-weight Lanczos-2 downscaling, centered IGN-jittered adaptive motion blur,
// linear-light rounded-corner AA, inner glass rim / outer contrast hairline, and 1.5-LSB
// TPDF IGN dithering. See docs/05-Compositing-and-Preview.md.

struct Uniforms {
    out_size: vec2<f32>,     // output pixels
    src_min: vec2<f32>,      // source crop rect min (or blur shutter-close min when blur > 0.5)
    src_size: vec2<f32>,     // source crop rect size (or blur shutter-close size)
    dst_min: vec2<f32>,      // destination rect min (pixels)
    dst_size: vec2<f32>,     // destination rect size (pixels)
    corner_px: f32,          // rounded-corner radius (pixels)
    quality: f32,            // 0 = Export (full), 1 = Preview (fast), 2 = Software (single-tap)
    bg: vec4<f32>,           // backdrop stop 0 (linear RGB, straight A)
    bg2: vec4<f32>,          // backdrop stop 1 (linear RGB, straight A); == bg for solid fill
    bg_dir: vec2<f32>,       // gradient axis (unit vector, output UV space, y down)
    use_mips: f32,           // highest valid mip index in src_tex (0 = mip 0 only)
    bg_use_mips: f32,        // 1 = bg_tex mip chain is valid
    prev_min: vec2<f32>,     // motion blur shutter-open crop min (normalized)
    prev_size: vec2<f32>,    // motion blur shutter-open crop size
    blur: f32,               // 1 = smear from prev_* to src_*, 0 = single sample
    bg_mode: f32,            // 0 = Solid/Gradient, 1 = Image (bg_tex), 2 = Blur (src_tex mips)
    bg_scale: vec2<f32>,     // backdrop picture visible UV extent (cover-mapped)
    shadow: vec4<f32>,       // recording shadow: offset x, y, blur (pixels), strength
    shadow_color: vec4<f32>, // linear RGB shadow tint in .xyz; framed flag (1 = framed) in .w
    taps: vec2<f32>,         // samples across and down per output pixel (1..4)
    src_dims: vec2<f32>,     // source texture width, height (pixels)
    lanczos_wx: vec4<f32>,   // precomputed normalized Lanczos-2 weights along X
    lanczos_wy: vec4<f32>,   // precomputed normalized Lanczos-2 weights along Y
    mosaic: array<vec4<f32>, 8>, // pixelated rects: x, y, w, h (pixels)
    mosaic_count: f32,
    mosaic_px: f32,          // mosaic block side (pixels)
    bg_blur_lod: f32,        // mip level (4..5) for BgFill::Blur backdrop
    _pad4: f32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var src_samp: sampler;
@group(0) @binding(3) var bg_tex: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vid: u32) -> VsOut {
    // Oversized fullscreen triangle.
    var corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = corners[vid];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    // uv with (0,0) at top-left of the output.
    out.uv = vec2<f32>(xy.x * 0.5 + 0.5, -xy.y * 0.5 + 0.5);
    return out;
}

// Signed distance to a rounded box (Inigo Quilez).
fn sd_rounded_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - r;
}

// Accurate Abramowitz-Stegun approximation to 0.5 * erfc(d / (sqrt(2) * sigma)):
// 0.5 right on the edge, ~1.0 deep inside, smooth Gaussian penumbra tail outside.
fn gaussian_shadow(d: f32, sigma: f32) -> f32 {
    let t = d / max(sigma, 0.5);
    let a = min(abs(t) * 0.70710678, 12.0);
    let p = 1.0 + a * (0.278393 + a * (0.230389 + a * (0.000972 + a * 0.078108)));
    let p2 = p * p;
    let erfc_a = 1.0 / (p2 * p2);
    return select(1.0 - 0.5 * erfc_a, 0.5 * erfc_a, t >= 0.0);
}

fn srgb_to_linear_c(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    return select(pow((x + 0.055) / 1.055, 2.4), x / 12.92, x <= 0.04045);
}

// Exact linear -> sRGB transfer for final output encoding. Source and backdrop textures use
// hardware Bgra8UnormSrgb so the TMU decodes sRGB -> linear before bilinear/trilinear
// filtering at zero ALU cost.
fn linear_to_srgb_c(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    return select(1.055 * pow(x, 1.0 / 2.4) - 0.055, x * 12.92, x <= 0.0031308);
}

fn linear_to_srgb(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(
        linear_to_srgb_c(c.x),
        linear_to_srgb_c(c.y),
        linear_to_srgb_c(c.z),
        clamp(c.w, 0.0, 1.0),
    );
}

// Interleaved Gradient Noise in [0, 1).
fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

// 1.5-LSB Triangular-PDF IGN dither in perceptual sRGB space to eliminate 8-bit H.264 banding.
fn tpdf_ign(px: vec2<f32>) -> f32 {
    let p = floor(px);
    let n1 = ign(p);
    let n2 = ign(p + vec2<f32>(17.0, 59.0));
    return (n1 - n2) * (1.5 / 255.0);
}

// Linear-light backdrop evaluator:
// - BgFill::Blur (`bg_mode == 2`): 5-tap tent filter on high mip levels (4..5) of `src_tex`
//   (zero extra textures; clean dark fallback when mips are unavailable).
// - BgFill::Image (`bg_mode == 1`): hardware linear-light mipmapped wallpaper.
// - BgFill::Gradient / Solid (`bg_mode == 0`): linear-light 2-stop gradient with subtle
//   radial studio key-light warmth (flat solids stay untouched and bit-exact).
fn backdrop_linear(uv: vec2<f32>) -> vec4<f32> {
    if u.bg_mode > 1.5 {
        if u.use_mips < 0.5 {
            return vec4<f32>(0.007, 0.007, 0.008, 1.0);
        }
        let max_mip = min(f32(textureNumLevels(src_tex) - 1u), u.use_mips);
        let lod = clamp(u.bg_blur_lod, 1.0, max(max_mip, 1.0));
        let mip_px = exp2(lod) / max(u.src_dims, vec2<f32>(1.0));
        let off = mip_px * 0.85;
        let st = clamp(
            vec2<f32>(0.5) + (uv - vec2<f32>(0.5)) * 0.94,
            vec2<f32>(0.01),
            vec2<f32>(0.99),
        );
        let c0 = textureSampleLevel(src_tex, src_samp, st, lod);
        let c1 = textureSampleLevel(src_tex, src_samp, clamp(st + vec2<f32>(off.x, off.y), vec2<f32>(0.0), vec2<f32>(1.0)), lod);
        let c2 = textureSampleLevel(src_tex, src_samp, clamp(st + vec2<f32>(-off.x, off.y), vec2<f32>(0.0), vec2<f32>(1.0)), lod);
        let c3 = textureSampleLevel(src_tex, src_samp, clamp(st + vec2<f32>(off.x, -off.y), vec2<f32>(0.0), vec2<f32>(1.0)), lod);
        let c4 = textureSampleLevel(src_tex, src_samp, clamp(st + vec2<f32>(-off.x, -off.y), vec2<f32>(0.0), vec2<f32>(1.0)), lod);
        let blurred = c0 * 0.40 + (c1 + c2 + c3 + c4) * 0.15;
        let centered = uv - vec2<f32>(0.5);
        let vig = 1.0 - 0.18 * dot(centered, centered);
        return vec4<f32>(blurred.rgb * (0.72 * vig), 1.0);
    }
    if u.bg_mode > 0.5 {
        // The picture, centered and scaled to cover the frame.
        let st = vec2<f32>(0.5) + (uv - vec2<f32>(0.5)) * u.bg_scale;
        var lod = 0.0;
        if u.bg_use_mips > 0.5 {
            let bg_dims = vec2<f32>(textureDimensions(bg_tex, 0));
            let bg_span = (u.bg_scale / max(u.out_size, vec2<f32>(1.0))) * bg_dims;
            let max_mip = f32(textureNumLevels(bg_tex) - 1u);
            lod = clamp(log2(max(max(bg_span.x, bg_span.y), 1.0)), 0.0, max_mip);
        }
        let img = textureSampleLevel(bg_tex, src_samp, st, lod);
        return vec4<f32>(img.rgb, 1.0);
    }
    if any(u.bg.rgb != u.bg2.rgb) {
        let d = u.bg_dir;
        let pmin = min(0.0, d.x) + min(0.0, d.y);
        let pmax = max(0.0, d.x) + max(0.0, d.y);
        let denom = max(pmax - pmin, 1e-6);
        let t = clamp((dot(uv, d) - pmin) / denom, 0.0, 1.0);
        let col = mix(u.bg, u.bg2, t);
        // Subtle radial studio key-light warmth (top-left tungsten falloff).
        let key_d = length((uv - vec2<f32>(0.22, 0.18)) * vec2<f32>(1.0, 1.15));
        let key_glow = exp(-key_d * key_d * 2.2);
        let lit = col.rgb * (0.97 + 0.07 * key_glow) + vec3<f32>(0.0022, 0.0018, 0.0012) * key_glow;
        return vec4<f32>(lit * col.a, 1.0);
    }
    return vec4<f32>(u.bg.rgb * u.bg.a, 1.0);
}

// 9-tap exact 4x4 Catmull-Rom bicubic upsampler in hardware linear light with soft local
// 2x2 neighborhood anti-ringing clamping to suppress dark ringing halos around bright text
// on dark UIs.
fn sample_catmull_rom_linear(uv: vec2<f32>) -> vec4<f32> {
    let dims = u.src_dims;
    let inv = vec2<f32>(1.0) / dims;
    let tex_pos = uv * dims - vec2<f32>(0.5);
    let f = fract(tex_pos);
    let center = floor(tex_pos) + vec2<f32>(0.5);

    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = f * (-0.5) + f2 - f3 * 0.5;
    let w1 = vec2<f32>(1.0) - f2 * 2.5 + f3 * 1.5;
    let w2 = f * 0.5 + f2 * 2.0 - f3 * 1.5;
    let w3 = f2 * (-0.5) + f3 * 0.5;

    let w12 = w1 + w2;
    let off12 = w2 / max(w12, vec2<f32>(1e-5));

    let tc0 = (center - vec2<f32>(1.0)) * inv;
    let tc12 = (center + off12) * inv;
    let tc3 = (center + vec2<f32>(2.0)) * inv;

    let r0 = w0.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc0.x, tc0.y), 0.0)
        + w12.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc12.x, tc0.y), 0.0)
        + w3.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc3.x, tc0.y), 0.0);
    let r1 = w0.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc0.x, tc12.y), 0.0)
        + w12.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc12.x, tc12.y), 0.0)
        + w3.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc3.x, tc12.y), 0.0);
    let r2 = w0.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc0.x, tc3.y), 0.0)
        + w12.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc12.x, tc3.y), 0.0)
        + w3.x * textureSampleLevel(src_tex, src_samp, vec2<f32>(tc3.x, tc3.y), 0.0);

    let cr = w0.y * r0 + w12.y * r1 + w3.y * r2;

    // Soft local 2x2 neighborhood clamp suppresses Catmull-Rom negative-lobe dark halos
    // while keeping crisp subpixel edge contrast.
    let c00 = textureSampleLevel(src_tex, src_samp, center * inv, 0.0);
    let c10 = textureSampleLevel(src_tex, src_samp, (center + vec2<f32>(1.0, 0.0)) * inv, 0.0);
    let c01 = textureSampleLevel(src_tex, src_samp, (center + vec2<f32>(0.0, 1.0)) * inv, 0.0);
    let c11 = textureSampleLevel(src_tex, src_samp, (center + vec2<f32>(1.0, 1.0)) * inv, 0.0);
    let lo = min(min(c00, c10), min(c01, c11));
    let hi = max(max(c00, c10), max(c01, c11));
    return max(mix(cr, clamp(cr, lo, hi), 0.85), vec4<f32>(0.0));
}

// Dedicated lightweight sampler for motion-blur taps (avoids the full quality/upscale
// branch cascade inside the 8..16 tap shutter loop).
fn sample_blur_tap(uv: vec2<f32>, span: vec2<f32>) -> vec4<f32> {
    let dims = max(u.src_dims, vec2<f32>(1.0));
    let span_px = span * dims;
    let max_span = max(span_px.x, span_px.y);
    var mip_lod = 0.0;
    var mip_lod_single = 0.0;
    if u.use_mips > 0.5 && max_span > 2.2 {
        let max_mip = min(f32(textureNumLevels(src_tex) - 1u), u.use_mips);
        if max_mip > 0.0 {
            mip_lod = clamp(log2(max_span * 0.5), 0.0, max_mip);
            mip_lod_single = clamp(log2(max_span), 0.0, max_mip);
        }
    }
    if u.taps.x <= 1.5 && u.taps.y <= 1.5 {
        return textureSampleLevel(src_tex, src_samp, uv, mip_lod_single);
    }
    let half_s = span * 0.25;
    return 0.25 * (
        textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, -half_s.y), mip_lod)
        + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, -half_s.y), mip_lod)
        + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, half_s.y), mip_lod)
        + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, half_s.y), mip_lod)
    );
}

// High-acuity source sampler returning hardware linear-light RGBA:
// - Software adapter (`u.quality > 1.5`): single hardware-linearized tap (trilinear mip when
//   heavily downscaled `span_px > 2.2` and mip chain is valid).
// - Preview mode (`u.quality > 0.5`): fast bilinear upscale, 4-tap linear-light area filter
//   on downscale combined with mipmaps when `span_px > 2.2`.
// - Export 1:1 unmodified pixels: exact single tap (bit-exact after linear_to_srgb round-trip).
// - Export zoomed in (upscaling): anti-ringed 9-tap linear-light Catmull-Rom bicubic, smoothly
//   blended near 1:1.
// - Export shrunk (downscaling): precomputed CPU-weighted linear-light Lanczos-2 (engaging
//   3 taps above 1.15x so 1.25x-2.25x downscales stay sharp instead of collapsing into a box
//   filter), smoothly engaging the linear-light mip chain above 2.2x for zero Moire shimmer.
fn sample_area_linear(uv: vec2<f32>, span: vec2<f32>) -> vec4<f32> {
    let nx = i32(u.taps.x);
    let ny = i32(u.taps.y);
    let dims = max(u.src_dims, vec2<f32>(1.0));
    let span_px = span * dims;
    let max_span = max(span_px.x, span_px.y);
    let min_span = min(span_px.x, span_px.y);

    var mip_lod = 0.0;
    var mip_lod_single = 0.0;
    if u.use_mips > 0.5 && max_span > 2.2 {
        let max_mip = min(f32(textureNumLevels(src_tex) - 1u), u.use_mips);
        if max_mip > 0.0 {
            mip_lod = clamp(log2(max_span * 0.5), 0.0, max_mip);
            mip_lod_single = clamp(log2(max_span), 0.0, max_mip);
        }
    }

    // Software rasterizer fast path: single hardware/trilinear tap.
    if u.quality > 1.5 || u.src_dims.x <= 0.5 || u.src_dims.y <= 0.5 {
        return textureSampleLevel(src_tex, src_samp, uv, mip_lod_single);
    }

    // Exact 1:1: zero resampling.
    if nx <= 1 && ny <= 1 && abs(span_px.x - 1.0) <= 0.025 && abs(span_px.y - 1.0) <= 0.025 {
        return textureSampleLevel(src_tex, src_samp, uv, 0.0);
    }

    // Interactive Preview quality: fast bilinear upscale, 4-tap mip-assisted area downscale.
    if u.quality > 0.5 {
        if max_span <= 1.03 && nx <= 1 && ny <= 1 {
            return textureSampleLevel(src_tex, src_samp, uv, 0.0);
        }
        let half_s = span * 0.25;
        return 0.25 * (
            textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, -half_s.y), mip_lod)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, -half_s.y), mip_lod)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, half_s.y), mip_lod)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, half_s.y), mip_lod)
        );
    }

    // Zoom upscaling: anti-ringed linear-light Catmull-Rom bicubic, smoothly blended into 1:1
    // across [0.94, 0.99] so zoom transitions never visibly pop.
    if max_span < 0.99 {
        let cr = sample_catmull_rom_linear(uv);
        if max_span > 0.94 {
            let bl = textureSampleLevel(src_tex, src_samp, uv, 0.0);
            let t = smoothstep(0.94, 0.99, max_span);
            return mix(cr, bl, t);
        }
        return cr;
    }

    // Mild or strong downscaling: CPU-precomputed linear-light Lanczos-2 weights across
    // `tx * ty` taps (mip 0 for 1x-2.2x, mip `mip_lod` above 2.2x).
    let tx = clamp(nx, 1, 4);
    let ty = clamp(ny, 1, 4);
    if tx <= 1 && ty <= 1 {
        if min_span < 0.98 {
            return sample_catmull_rom_linear(uv);
        }
        return textureSampleLevel(src_tex, src_samp, uv, mip_lod_single);
    }

    // Matches `lanczos_extent` in `compositor.rs`: 1 -> 0.0, 2 -> 1.0, 3 -> 3.24, 4 -> 2.9.
    let extent_x = select(select(select(2.9, 3.24, tx == 3), 1.0, tx == 2), 0.0, tx <= 1);
    let extent_y = select(select(select(2.9, 3.24, ty == 3), 1.0, ty == 2), 0.0, ty <= 1);
    var acc = vec4<f32>(0.0);
    for (var j = 0; j < ty; j = j + 1) {
        let uy = select(((f32(j) + 0.5) / f32(ty) - 0.5) * extent_y, 0.0, ty <= 1);
        let wy = u.lanczos_wy[j];
        for (var i = 0; i < tx; i = i + 1) {
            let ux = select(((f32(i) + 0.5) / f32(tx) - 0.5) * extent_x, 0.0, tx <= 1);
            let wx = u.lanczos_wx[i];
            let at = uv + vec2<f32>(ux, uy) * span;
            acc = acc + textureSampleLevel(src_tex, src_samp, at, mip_lod) * (wx * wy);
        }
    }
    return max(acc, vec4<f32>(0.0));
}

// The point of the recording pixel `px` shows: itself, or the middle of its block inside a
// mosaic rect, so every pixel of a block shows the same part of the picture.
fn mosaic_point(px: vec2<f32>) -> vec2<f32> {
    for (var i = 0; i < i32(u.mosaic_count); i = i + 1) {
        let r = u.mosaic[i];
        if px.x >= r.x && px.y >= r.y && px.x < r.x + r.z && px.y < r.y + r.w {
            return (floor(px / u.mosaic_px) + vec2<f32>(0.5)) * u.mosaic_px;
        }
    }
    return px;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let px = in.uv * u.out_size;

    let center = u.dst_min + u.dst_size * 0.5;
    let half = u.dst_size * 0.5;
    let r = min(u.corner_px, min(half.x, half.y));
    let d = sd_rounded_box(px - center, half, r);
    // Pixel coverage of the framed recording: 1.0 wholly inside, fading over 1px on the edge.
    let inside = clamp(0.5 - d, 0.0, 1.0);
    let framed = u.shadow_color.w > 0.5;
    let bg_non_flat = u.bg_mode > 0.5 || u.shadow.w > 0.0 || any(u.bg.rgb != u.bg2.rgb);

    var bg_lin = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    if inside < 1.0 {
        bg_lin = backdrop_linear(in.uv);
        if u.shadow.w > 0.0 {
            // 2-layer analytical linear-light window shadow:
            // Layer 1: tight contact AO shadow (`blur * 0.22`, `offset * 0.25`).
            // Layer 2: broad Gaussian/erf-style penumbra tail.
            let ds_contact = sd_rounded_box(px - center - u.shadow.xy * 0.25, half, r);
            let contact = gaussian_shadow(ds_contact, max(u.shadow.z * 0.22, 1.25));
            let ds_penumbra = sd_rounded_box(px - center - u.shadow.xy, half, r);
            let penumbra = gaussian_shadow(ds_penumbra, max(u.shadow.z * 0.65, 2.0));
            let shade = clamp(u.shadow.w * (0.42 * contact + 0.72 * penumbra), 0.0, 0.96);
            bg_lin = vec4<f32>(mix(bg_lin.rgb, u.shadow_color.rgb, shade), 1.0);
        }
        if framed {
            // Subtle 0.75px dark outer contrast hairline right outside the recording edge.
            let outer_hair = smoothstep(-0.25, 0.25, d) * (1.0 - smoothstep(0.5, 1.25, d));
            bg_lin = vec4<f32>(bg_lin.rgb * (1.0 - 0.28 * outer_hair), 1.0);
        }
        if inside <= 0.0 {
            var bg_srgb = linear_to_srgb(bg_lin);
            if bg_non_flat || (framed && d < 1.5) {
                let dither = tpdf_ign(px);
                bg_srgb = vec4<f32>(
                    clamp(bg_srgb.rgb + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0)),
                    1.0,
                );
            }
            return vec4<f32>(bg_srgb.rgb, 1.0);
        }
    }

    // Map the pixel within the destination rect into the source crop.
    let local = (mosaic_point(px) - u.dst_min) / u.dst_size;
    var col_lin: vec4<f32>;
    if u.blur > 0.5 {
        // Centered 180-degree motion blur in linear light with per-pixel stratified IGN
        // jitter and adaptive tap count `clamp(ceil(move_px * 0.5), 8, 16)`.
        let uv0 = u.prev_min + local * u.prev_size;
        let uv1 = u.src_min + local * u.src_size;
        let mid_size = max(0.5 * (u.prev_size + u.src_size), vec2<f32>(1e-6));
        let move_px = length((uv1 - uv0) / mid_size * u.dst_size);
        let tap_count = clamp(i32(ceil(move_px * 0.5)), 8, 16);
        let jitter = ign(floor(px));
        let inv_n = 1.0 / f32(tap_count);
        var acc = vec4<f32>(0.0);
        for (var i = 0; i < tap_count; i = i + 1) {
            let k = (f32(i) + jitter) * inv_n;
            let crop_min = mix(u.prev_min, u.src_min, k);
            let crop_size = mix(u.prev_size, u.src_size, k);
            acc = acc + sample_blur_tap(crop_min + local * crop_size, crop_size / u.dst_size);
        }
        col_lin = acc * inv_n;
    } else {
        col_lin = sample_area_linear(u.src_min + local * u.src_size, u.src_size / u.dst_size);
    }

    if framed {
        // Subtle 1px top-weighted translucent inner glass rim (~0.11 top fading to ~0.05 sides
        // in perceptual sRGB) so dark recordings separate crisply from dark backdrops.
        let rim_band = smoothstep(-1.5, -0.5, d) * (1.0 - smoothstep(-0.25, 0.5, d));
        if rim_band > 0.0 {
            let v_frac = clamp((px.y - u.dst_min.y) / max(u.dst_size.y, 1.0), 0.0, 1.0);
            let top_bias = pow(1.0 - v_frac, 2.5);
            let rim_lin = srgb_to_linear_c(mix(0.05, 0.11, top_bias)) * rim_band;
            col_lin = vec4<f32>(mix(col_lin.rgb, vec3<f32>(1.0), rim_lin), col_lin.a);
        }
    }

    // Blend rounded-corner AA in linear light before final sRGB encoding.
    let out_lin = select(mix(bg_lin, col_lin, inside), col_lin, inside >= 1.0);
    var out_srgb = linear_to_srgb(out_lin);
    if u.blur > 0.5 || (inside < 1.0 && (bg_non_flat || framed)) {
        let dither = tpdf_ign(px);
        out_srgb = vec4<f32>(
            clamp(out_srgb.rgb + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0)),
            1.0,
        );
    }
    return vec4<f32>(out_srgb.rgb, 1.0);
}
