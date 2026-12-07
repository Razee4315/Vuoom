// Anti-aliased 2D shapes (click ripples, vector cursors, highlights, rounded pills,
// feathered inverted-SDF spotlights, strokes, arrows), drawn over the composited frame.
// Vertices are in output pixels; the vertex shader maps them to clip space while the
// fragment shader evaluates analytic SDFs or smooth edge-skirt coverage.

struct ShapeUniforms {
    out_size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> u: ShapeUniforms;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) aa: vec2<f32>,
    @location(3) params: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) aa: vec2<f32>,
    @location(2) @interpolate(flat) params: vec4<f32>,
};

@vertex
fn vs(in: VsIn) -> VsOut {
    var out: VsOut;
    let ndc = in.pos / u.out_size * 2.0 - vec2<f32>(1.0, 1.0);
    out.clip = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    out.color = in.color;
    out.aa = in.aa;
    out.params = in.params;
    return out;
}

// Gradient-corrected Euclidean signed distance to an ellipse of semi-axes `r` in pixels.
// Exact for circles (r.x == r.y) and accurate to <0.5% near the boundary for ellipses.
fn sd_ellipse(p: vec2<f32>, r: vec2<f32>) -> f32 {
    let k0 = length(p / r);
    if k0 < 1e-5 {
        return -min(r.x, r.y);
    }
    let k1 = length(p / (r * r));
    return k0 * (k0 - 1.0) / max(k1, 1e-6);
}

// Signed distance to a rounded box of half-extents `b` and corner radius `r` (pixels).
fn sd_rounded_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - r;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let mode = in.params.z;
    var rgb = in.color.rgb;
    var cov: f32;

    if mode < -4.5 {
        // Inverted rounded-box SDF (seamless feathered spotlight): dimmed outside cutout.
        let half = max(in.params.xy, vec2<f32>(0.0));
        let r = clamp(in.params.w, 0.0, min(half.x, half.y));
        let feather = max(-mode - 5.0, 0.5);
        let d = sd_rounded_box(in.aa, half, r);
        cov = select(smoothstep(-feather, feather, d), clamp(0.5 + d, 0.0, 1.0), feather <= 0.501);
    } else if mode < -2.5 {
        // Rounded-box SDF pill (`mode < -3.5` adds a subtle top-weighted inner glass rim).
        let half = max(in.params.xy, vec2<f32>(1e-4));
        let r = clamp(in.params.w, 0.0, min(half.x, half.y));
        let d = sd_rounded_box(in.aa, half, r);
        cov = clamp(0.5 - d, 0.0, 1.0);
        if mode < -3.5 && cov > 0.0 {
            let rim_band = smoothstep(-1.5, -0.5, d) * (1.0 - smoothstep(-0.25, 0.5, d));
            let top_w = clamp(0.5 - in.aa.y / max(half.y * 2.0, 1.0), 0.0, 1.0);
            rgb = mix(rgb, vec3<f32>(1.0), mix(0.08, 0.18, top_w) * rim_band);
        }
    } else if mode < -1.5 {
        // Flat or AA-skirted polygon/stroke/arrow: `aa.x` is linear edge coverage in [0, 1].
        let feather = max(in.params.w, 0.5);
        let c = clamp(in.aa.x, 0.0, 1.0);
        cov = select(smoothstep(0.0, 1.0, c), c, feather <= 0.501);
    } else if mode < -0.5 {
        // Concave spotlight rounded corner: covered outside circle of radius `params.x`.
        let d = in.params.x - length(in.aa);
        cov = clamp(0.5 - d, 0.0, 1.0);
    } else {
        // Analytic SDF circle / ellipse / ring (`mode == 0` -> filled, `mode > 0` -> ring thickness).
        let feather = max(in.params.w, 0.5);
        let r = max(in.params.xy, vec2<f32>(1e-4));
        var d = sd_ellipse(in.aa, r);
        if mode > 0.0 {
            let r_in = r - vec2<f32>(mode);
            if r_in.x > 0.0 && r_in.y > 0.0 {
                d = max(d, -sd_ellipse(in.aa, r_in));
            }
        }
        cov = select(smoothstep(feather, -feather, d), clamp(0.5 - d, 0.0, 1.0), feather <= 0.501);
    }

    return vec4<f32>(rgb, in.color.a * cov);
}
