// Vuoom composite shader: draws the styled background, then the zoom/pan-cropped source
// inside a rounded-corner frame (SDF, anti-aliased). Text/shapes/shadow layer on top in
// later passes. See docs/05-Compositing-and-Preview.md.

struct Uniforms {
    out_size: vec2<f32>,   // output pixels
    src_min: vec2<f32>,    // source crop rect min (normalized 0..1)
    src_size: vec2<f32>,   // source crop rect size (normalized)
    dst_min: vec2<f32>,    // destination rect min (pixels)
    dst_size: vec2<f32>,   // destination rect size (pixels)
    corner_px: f32,        // rounded-corner radius (pixels)
    _pad: f32,
    bg: vec4<f32>,         // backdrop stop 0 (straight RGBA)
    bg2: vec4<f32>,        // backdrop stop 1 (straight RGBA); == bg for a solid fill
    bg_dir: vec2<f32>,     // gradient axis (unit vector, output UV space, y down)
    _pad2: vec2<f32>,
    prev_min: vec2<f32>,   // motion blur: source crop one exposure ago (min, normalized)
    prev_size: vec2<f32>,  // ...and its size
    blur: f32,             // 1 = smear from prev_* to src_*, 0 = a single sample
    bg_image: f32,         // 1 = the backdrop is the picture in bg_tex, 0 = the stops above
    bg_scale: vec2<f32>,   // the picture's visible UV extent, so it covers the frame
    shadow: vec4<f32>,     // the recording's shadow: offset x, y, blur (pixels), strength
    taps: vec2<f32>,       // samples across and down per output pixel (1 = a single sample)
    src_dims: vec2<f32>,   // source texture width, height (0 on software adapter -> fast bilinear)
    mosaic: array<vec4<f32>, 8>, // rects where the picture shows as blocks: x, y, w, h (pixels)
    mosaic_count: f32,
    mosaic_px: f32,        // a block's side (pixels)
    _pad4: vec2<f32>,
};

// Samples along the camera's path for motion blur.
const BLUR_TAPS: i32 = 12;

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

// Linear 2-stop backdrop at this pixel. Projects the output UV onto the gradient axis and
// normalizes by the axis's extent across the unit frame, so the stops land on opposite
// corners for a diagonal direction. Solid fills pass bg2 == bg, so the mix is a no-op.
fn backdrop(uv: vec2<f32>) -> vec4<f32> {
    if u.bg_image > 0.5 {
        // The picture, centered and scaled to cover the frame.
        let st = vec2<f32>(0.5) + (uv - vec2<f32>(0.5)) * u.bg_scale;
        return textureSampleLevel(bg_tex, src_samp, st, 0.0);
    }
    let d = u.bg_dir;
    // Projected span of the [0,1]^2 frame onto d: [pmin, pmax], length |dx| + |dy|.
    let pmin = min(0.0, d.x) + min(0.0, d.y);
    let pmax = max(0.0, d.x) + max(0.0, d.y);
    let denom = max(pmax - pmin, 1e-6);
    let t = clamp((dot(uv, d) - pmin) / denom, 0.0, 1.0);
    return mix(u.bg, u.bg2, t);
}

// Exact linear -> sRGB transfer for final output encoding. Source textures use hardware
// Bgra8UnormSrgb so the TMU decodes sRGB -> linear before bilinear filtering at zero ALU cost.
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

// Lanczos-2 kernel weight (normalized distance x in [0, 2)).
fn lanczos2(x: f32) -> f32 {
    let ax = abs(x);
    if ax < 1e-4 {
        return 1.0;
    }
    if ax >= 2.0 {
        return 0.0;
    }
    let pix = 3.14159265 * ax;
    return (sin(pix) / pix) * (sin(pix * 0.5) / (pix * 0.5));
}

// 9-tap exact 4x4 Catmull-Rom bicubic upsampler in hardware linear light (replaces soft
// bilinear when zoomed in so UI text and lines stay razor-sharp without dark halos).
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

    return max(w0.y * r0 + w12.y * r1 + w3.y * r2, vec4<f32>(0.0));
}

// High-acuity source sampler returning hardware linear-light RGBA:
// - Software adapter or motion-blur smear: fast single hardware-linearized bilinear tap
//   (prevents 12x9=108 fetches during zoom/pan motion blur).
// - 1:1 unmodified pixels: exact single tap (bit-exact after linear_to_srgb round-trip).
// - Zoomed in (upscaling): 9-tap linear-light Catmull-Rom bicubic, smoothly blended near 1:1.
// - Shrunk (downscaling): true linear-light Lanczos-2 (reaching negative sharpening lobes
//   when tx/ty >= 3) so thin UI strokes stay crisp inside framed/scaled exports.
fn sample_area_linear(uv: vec2<f32>, span: vec2<f32>) -> vec4<f32> {
    let nx = i32(u.taps.x);
    let ny = i32(u.taps.y);
    // Software rasterizer fallback passes src_dims == (0, 0) for fast single-tap path.
    if u.src_dims.x <= 0.5 || u.src_dims.y <= 0.5 {
        return textureSampleLevel(src_tex, src_samp, uv, 0.0);
    }
    // During motion-blur smears, the 12-tap shutter loop already averages along the motion
    // vector — never invoke 9-tap Catmull-Rom inside it.
    if u.blur > 0.5 {
        if nx <= 1 && ny <= 1 {
            return textureSampleLevel(src_tex, src_samp, uv, 0.0);
        }
        let half_s = span * 0.25;
        return 0.25 * (
            textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, -half_s.y), 0.0)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, -half_s.y), 0.0)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(-half_s.x, half_s.y), 0.0)
            + textureSampleLevel(src_tex, src_samp, uv + vec2<f32>(half_s.x, half_s.y), 0.0)
        );
    }

    let span_px = span * u.src_dims;
    let max_span = max(span_px.x, span_px.y);
    let min_span = min(span_px.x, span_px.y);

    // Exact 1:1: zero resampling.
    if nx <= 1 && ny <= 1 && abs(span_px.x - 1.0) <= 0.025 && abs(span_px.y - 1.0) <= 0.025 {
        return textureSampleLevel(src_tex, src_samp, uv, 0.0);
    }

    // Zoom upscaling: crisp linear-light Catmull-Rom bicubic, smoothly blended into 1:1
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

    // Mild or strong downscaling: linear-light Lanczos-2 weighted sampling across the footprint.
    let tx = select(clamp(nx, 2, 4), 1, span_px.x <= 1.03 && nx <= 1);
    let ty = select(clamp(ny, 2, 4), 1, span_px.y <= 1.03 && ny <= 1);
    if tx <= 1 && ty <= 1 {
        if min_span < 0.98 {
            return sample_catmull_rom_linear(uv);
        }
        return textureSampleLevel(src_tex, src_samp, uv, 0.0);
    }

    var acc = vec4<f32>(0.0);
    var total_w = 0.0;
    // Span [-1.45, +1.45] output-pixel radii when tx/ty >= 3 so outer taps evaluate Lanczos-2's
    // negative sharpening lobe (1.0 < |x| < 2.0) for crisp downscaled UI text without ringing.
    let extent_x = select(select(1.0, 2.9, tx >= 3), 0.0, tx <= 1);
    let extent_y = select(select(1.0, 2.9, ty >= 3), 0.0, ty <= 1);
    for (var j = 0; j < ty; j = j + 1) {
        let uy = select(((f32(j) + 0.5) / f32(ty) - 0.5) * extent_y, 0.0, ty <= 1);
        let wy = select(lanczos2(uy), 1.0, ty <= 1);
        for (var i = 0; i < tx; i = i + 1) {
            let ux = select(((f32(i) + 0.5) / f32(tx) - 0.5) * extent_x, 0.0, tx <= 1);
            let wx = select(lanczos2(ux), 1.0, tx <= 1);
            let w = wx * wy;
            let at = uv + vec2<f32>(ux, uy) * span;
            acc = acc + textureSampleLevel(src_tex, src_samp, at, 0.0) * w;
            total_w = total_w + w;
        }
    }
    return max(acc / max(total_w, 1e-5), vec4<f32>(0.0));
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
    let d = sd_rounded_box(px - center, half, u.corner_px);
    // How much of this pixel the box covers: all of it for a pixel wholly inside (so a
    // recording drawn on whole pixels keeps its edge pixels exactly as recorded, with no
    // backdrop mixed into its outermost row), fading over the one pixel on the edge. `d`
    // is already in output pixels, so the edge is one unit wide.
    let inside = clamp(0.5 - d, 0.0, 1.0);

    var bg = vec4<f32>(0.0);
    if inside < 1.0 {
        bg = backdrop(in.uv);
        if u.shadow.w > 0.0 {
            // The recording's shadow on the backdrop: its own outline, moved by the offset
            // and faded across the blur.
            let ds = sd_rounded_box(px - center - u.shadow.xy, half, u.corner_px);
            let shade = u.shadow.w * (1.0 - smoothstep(-u.shadow.z, u.shadow.z, ds));
            bg = vec4<f32>(bg.rgb * (1.0 - shade), bg.a);
        }
        // Subtle 1-LSB IGN dither on gradients/shadows eliminates 8-bit contour banding on
        // dark Studio backdrops while keeping flat solid backdrops bit-exact.
        if u.bg_image < 0.5 && (u.shadow.w > 0.0 || any(u.bg.rgb != u.bg2.rgb)) {
            let n = fract(52.9829189 * fract(dot(floor(px), vec2<f32>(0.06711056, 0.00583715))));
            let dither = (n - 0.5) / 255.0;
            bg = vec4<f32>(clamp(bg.rgb + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0)), bg.a);
        }
        if inside <= 0.0 {
            return bg;
        }
    }

    // Map the pixel within the destination rect into the source crop.
    let local = (mosaic_point(px) - u.dst_min) / u.dst_size;
    var col_lin: vec4<f32>;
    if u.blur > 0.5 {
        // Motion blur in linear light: average what this pixel saw along the shutter path.
        var acc = vec4<f32>(0.0);
        for (var i = 0; i < BLUR_TAPS; i = i + 1) {
            let k = f32(i) / f32(BLUR_TAPS - 1);
            let crop_min = mix(u.prev_min, u.src_min, k);
            let crop_size = mix(u.prev_size, u.src_size, k);
            acc = acc + sample_area_linear(crop_min + local * crop_size, crop_size / u.dst_size);
        }
        col_lin = acc / f32(BLUR_TAPS);
    } else {
        col_lin = sample_area_linear(u.src_min + local * u.src_size, u.src_size / u.dst_size);
    }
    let col = linear_to_srgb(col_lin);
    if inside >= 1.0 {
        return col;
    }
    return mix(bg, col, inside);
}
