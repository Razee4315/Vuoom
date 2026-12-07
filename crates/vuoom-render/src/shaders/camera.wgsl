// Vuoom webcam bubble: the camera frame (`Bgra8UnormSrgb`, mipmapped when supported),
// center-cropped to the bubble (and mirrored by a right-to-left crop), sampled in linear
// light with 4-tap RGSS + mip LOD, clipped to a rounded box with exact 0.5px SDF AA, a
// clamped 1.5-2.5px crisp rim, a dark outer contrast hairline, a 2-layer Gaussian shadow,
// and TPDF IGN shadow dithering. Output is premultiplied sRGB. See docs/17-Camera.md.

struct Cam {
    out_size: vec2<f32>,   // output pixels
    rect_min: vec2<f32>,   // bubble rect (pixels)
    rect_size: vec2<f32>,
    uv_min: vec2<f32>,     // camera crop (texture space; negative width = mirrored)
    uv_size: vec2<f32>,
    radius: f32,           // corner radius (pixels)
    shadow: f32,           // shadow softness (pixels)
    cam_dims: vec2<f32>,   // camera texture width, height (pixels)
    use_mips: f32,         // highest valid mip index in cam_tex (0 = mip 0 only)
    _pad: f32,
};

@group(0) @binding(0) var<uniform> u: Cam;
@group(0) @binding(1) var cam_tex: texture_2d<f32>;
@group(0) @binding(2) var cam_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) px: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vid: u32) -> VsOut {
    // The bubble's rect, grown to hold the smooth 2-layer Gaussian shadow, as two triangles.
    let grow = u.shadow * 2.5;
    let lo = u.rect_min - vec2<f32>(grow, grow);
    let hi = u.rect_min + u.rect_size + vec2<f32>(grow, u.shadow * 2.8);
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let px = mix(lo, hi, corners[vid]);
    var out: VsOut;
    out.pos = vec4<f32>(px.x / u.out_size.x * 2.0 - 1.0, 1.0 - px.y / u.out_size.y * 2.0, 0.0, 1.0);
    out.px = px;
    return out;
}

// Signed distance to a rounded box (Inigo Quilez).
fn sd_rounded_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - r;
}

// Accurate 1D Gaussian shadow coverage: 0.5 * erfc(d / (sqrt(2) * sigma)).
fn gaussian_shadow(d: f32, sigma: f32) -> f32 {
    let t = d / max(sigma, 0.5);
    let a = min(abs(t) * 0.70710678, 12.0);
    let p = 1.0 + a * (0.278393 + a * (0.230389 + a * (0.000972 + a * 0.078108)));
    let p2 = p * p;
    let erfc_a = 1.0 / (p2 * p2);
    return select(1.0 - 0.5 * erfc_a, 0.5 * erfc_a, t >= 0.0);
}

fn linear_to_srgb_c(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    return select(1.055 * pow(x, 1.0 / 2.4) - 0.055, x * 12.92, x <= 0.0031308);
}

fn linear_to_srgb_rgb(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(linear_to_srgb_c(c.x), linear_to_srgb_c(c.y), linear_to_srgb_c(c.z));
}

fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let half = u.rect_size * 0.5;
    let center = u.rect_min + half;
    let r = min(u.radius, min(half.x, half.y));
    let d = sd_rounded_box(in.px - center, half, r);
    // Exact 0.5px pixel SDF anti-aliasing (no 2x2 quad-derivative fwidth blockiness).
    let inside = clamp(0.5 - d, 0.0, 1.0);

    // 2-layer soft Gaussian shadow: tight contact AO + diffused drop penumbra.
    let ds_contact = sd_rounded_box(in.px - center - vec2<f32>(0.0, u.shadow * 0.15), half, r);
    let contact = gaussian_shadow(ds_contact, max(u.shadow * 0.25, 1.25));
    let ds_penumbra = sd_rounded_box(in.px - center - vec2<f32>(0.0, u.shadow * 0.45), half, r);
    let penumbra = gaussian_shadow(ds_penumbra, max(u.shadow * 0.72, 2.0));
    let shade = clamp(0.24 * contact + 0.34 * penumbra, 0.0, 0.55);

    // Subtle 0.75px dark outer contrast hairline separates the bright rim from light UIs.
    let outer_hair = smoothstep(-0.25, 0.25, d) * (1.0 - smoothstep(0.5, 1.25, d));
    let outside_dark = max(shade, 0.32 * outer_hair);

    let local = clamp((in.px - u.rect_min) / max(u.rect_size, vec2<f32>(1.0)), vec2<f32>(0.0), vec2<f32>(1.0));
    let uv = u.uv_min + local * u.uv_size;
    let du = abs(u.uv_size.x) / max(u.rect_size.x, 1.0);
    let dv = abs(u.uv_size.y) / max(u.rect_size.y, 1.0);

    // 4-tap rotated-grid supersample in hardware linear light, assisted by GPU mipmaps so
    // shrinking 720p/1080p webcam feeds into a compact PiP bubble stays completely shimmer-free.
    var col_lin = vec3<f32>(0.0);
    if inside > 0.0 {
        var lod = 0.0;
        if u.use_mips > 0.5 {
            let tex_span = max(du * u.cam_dims.x, dv * u.cam_dims.y);
            let max_mip = min(f32(textureNumLevels(cam_tex) - 1u), u.use_mips);
            lod = clamp(log2(max(tex_span * 0.5, 1.0)), 0.0, max_mip);
        }
        let s0 = textureSampleLevel(cam_tex, cam_samp, uv + vec2<f32>(0.125 * du, 0.375 * dv), lod).rgb;
        let s1 = textureSampleLevel(cam_tex, cam_samp, uv + vec2<f32>(-0.125 * du, -0.375 * dv), lod).rgb;
        let s2 = textureSampleLevel(cam_tex, cam_samp, uv + vec2<f32>(0.375 * du, -0.125 * dv), lod).rgb;
        let s3 = textureSampleLevel(cam_tex, cam_samp, uv + vec2<f32>(-0.375 * du, 0.125 * dv), lod).rgb;
        col_lin = 0.25 * (s0 + s1 + s2 + s3);
    }

    // Clamped 1.5-2.5px crisp rim blended in linear light, then encoded to sRGB.
    let rim_w = clamp(u.rect_size.y * 0.01, 1.5, 2.5);
    let rim = smoothstep(-rim_w - 0.5, -rim_w + 0.5, d);
    let rgb = linear_to_srgb_rgb(mix(col_lin, vec3<f32>(1.0), rim * 0.68));

    // Premultiplied bubble over its shadow + dark outer hairline, with subtle TPDF IGN dither
    // on translucent shadow pixels to prevent 8-bit contour rings.
    var alpha = inside + outside_dark * (1.0 - inside);
    if alpha > 0.0 && alpha < 1.0 {
        let p = floor(in.px);
        let dither = (ign(p) - ign(p + vec2<f32>(17.0, 59.0))) * (1.0 / 255.0);
        alpha = clamp(alpha + dither, 0.0, 1.0);
    }
    let premul_rgb = clamp(rgb * inside, vec3<f32>(0.0), vec3<f32>(alpha));
    return vec4<f32>(premul_rgb, alpha);
}
