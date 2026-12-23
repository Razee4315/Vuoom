//! Anti-aliased 2D geometry for annotations (click ripples, highlight boxes, pen strokes,
//! arrows) and the re-drawn pointer. Generated manually (no tessellation dependency) and
//! drawn with `shaders/shapes.wgsl` using analytic SDF quads (circles, rings, ellipses,
//! rounded spotlight corners) and smooth 1px AA edge skirts (polygons, arrows, strokes).

use crate::cursor::{offset_polygon, pointer_parts, ARROW, ARROW_TRIS};
use crate::scene::{
    ResolvedArrow, ResolvedCorner, ResolvedCursor, ResolvedHighlight, ResolvedStroke, Scene,
};
use vuoom_project::{Color, PointerLook};

/// A 2D shape vertex in output-pixel space with analytic SDF / edge-AA attributes.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ShapeVertex {
    pub pos: [f32; 2],
    pub color: [f32; 4],
    /// Local pixel offset from SDF center (for ellipses/rounded boxes/corners) or edge
    /// coverage in `[0, 1]` in `aa[0]` (for flat/AA-skirted polygons and strokes).
    pub aa: [f32; 2],
    /// Shape parameters:
    /// - `[half_w, half_h, -(5.0 + feather), radius]`: inverted rounded-box SDF (spotlight).
    /// - `[half_w, half_h, -4.0, radius]`: rounded-box SDF pill with subtle inner rim.
    /// - `[half_w, half_h, -3.0, radius]`: rounded-box SDF without rim.
    /// - `[0, 0, -2, feather]`: flat / AA-skirted coverage mode (`aa[0]` in `[0, 1]`).
    /// - `[radius, 0, -1, 0.5]`: concave spotlight rounded corner SDF mode.
    /// - `[rx, ry, thickness_or_0, feather]`: analytic SDF ellipse / circle / ring mode.
    pub params: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<ShapeVertex>() == 48);

/// Flat or crisp 1px AA-skirted polygon/stroke mode.
const PARAMS_FLAT: [f32; 4] = [0.0, 0.0, -2.0, 0.5];
/// Soft-feathered skirt mode (used for vector cursor drop shadows).
const PARAMS_SOFT_SKIRT: [f32; 4] = [0.0, 0.0, -2.0, 1.5];

/// Shared cursor appearance constants (also consumed by the CPU 1:1 cursor fast path).
pub(crate) const CURSOR_HALO: [f32; 4] = [1.0, 0.84, 0.2, 0.32];
pub(crate) const CURSOR_HALO_RADIUS: f64 = 0.8;
pub(crate) const DOT_RADIUS: f64 = 0.24;
pub(crate) const CURSOR_SHADOW: [f32; 4] = [0.0, 0.0, 0.0, 0.22];
pub(crate) const CURSOR_OUTLINE: [f32; 4] = [0.04, 0.04, 0.05, 0.95];
pub(crate) const CURSOR_LIGHT_OUTLINE: [f32; 4] = [1.0, 1.0, 1.0, 0.95];
pub(crate) const CURSOR_BODY: [f32; 4] = [1.0, 1.0, 1.0, 1.0];
pub(crate) const CURSOR_SHADOW_GROW: f64 = 0.09;
pub(crate) const CURSOR_OUTLINE_GROW: f64 = 0.06;
pub(crate) const CURSOR_SHADOW_SHIFT: [f64; 2] = [0.03, 0.06];

#[inline]
fn col(c: Color) -> [f32; 4] {
    [c.r, c.g, c.b, c.a]
}

#[inline]
fn flat_v(pos: [f32; 2], color: [f32; 4], cov: f32, params: [f32; 4]) -> ShapeVertex {
    ShapeVertex {
        pos,
        color,
        aa: [cov, 0.0],
        params,
    }
}

/// Push a flat solid quad (corners in order) as two triangles.
fn push_quad(out: &mut Vec<ShapeVertex>, corners: [[f32; 2]; 4], color: [f32; 4]) {
    let [a, b, c, d] = corners;
    for pos in [a, b, c, a, c, d] {
        out.push(flat_v(pos, color, 1.0, PARAMS_FLAT));
    }
}

/// Push a quad whose first two corners (`a`, `b`) have coverage `1.0` and last two (`c`, `d`)
/// have coverage `0.0` (an anti-aliasing skirt strip along one edge).
fn push_skirt_quad(
    out: &mut Vec<ShapeVertex>,
    inner_a: [f32; 2],
    inner_b: [f32; 2],
    outer_b: [f32; 2],
    outer_a: [f32; 2],
    color: [f32; 4],
    params: [f32; 4],
) {
    let va = flat_v(inner_a, color, 1.0, params);
    let vb = flat_v(inner_b, color, 1.0, params);
    let vc = flat_v(outer_b, color, 0.0, params);
    let vd = flat_v(outer_a, color, 0.0, params);
    out.extend_from_slice(&[va, vb, vc, va, vc, vd]);
}

/// Push a single 6-vertex analytic SDF quad for an ellipse, filled disc, or stroked ring.
fn push_ellipse_sdf(
    out: &mut Vec<ShapeVertex>,
    center: [f32; 2],
    rx: f32,
    ry: f32,
    thickness: f32,
    feather: f32,
    color: [f32; 4],
) {
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let pad = feather.max(0.5) + 1.0;
    let ex = rx + pad;
    let ey = ry + pad;
    let params = [rx, ry, thickness.max(0.0), feather.max(0.5)];
    let mk = |dx: f32, dy: f32| ShapeVertex {
        pos: [center[0] + dx, center[1] + dy],
        color,
        aa: [dx, dy],
        params,
    };
    let tl = mk(-ex, -ey);
    let tr = mk(ex, -ey);
    let br = mk(ex, ey);
    let bl = mk(-ex, ey);
    out.extend_from_slice(&[tl, tr, br, tl, br, bl]);
}

/// Push a single 6-vertex analytic SDF quad for a rounded box (with optional subtle inner rim).
fn push_rounded_box_sdf(
    out: &mut Vec<ShapeVertex>,
    rect: [f32; 4],
    radius: f32,
    rim: bool,
    color: [f32; 4],
) {
    let [x, y, w, h] = rect;
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let hw = w * 0.5;
    let hh = h * 0.5;
    let cx = x + hw;
    let cy = y + hh;
    let r = radius.clamp(0.0, hw.min(hh));
    let pad = 1.5;
    let ex = hw + pad;
    let ey = hh + pad;
    let mode = if rim { -4.0 } else { -3.0 };
    let params = [hw, hh, mode, r];
    let mk = |dx: f32, dy: f32| ShapeVertex {
        pos: [cx + dx, cy + dy],
        color,
        aa: [dx, dy],
        params,
    };
    let tl = mk(-ex, -ey);
    let tr = mk(ex, -ey);
    let br = mk(ex, ey);
    let bl = mk(-ex, ey);
    out.extend_from_slice(&[tl, tr, br, tl, br, bl]);
}

/// Push a single seamless fullscreen 6-vertex inverted rounded-box SDF quad (for feathered spotlights).
fn push_inverted_rounded_box_sdf(
    out: &mut Vec<ShapeVertex>,
    out_size: (u32, u32),
    cutout: [f32; 4],
    radius: f32,
    feather: f32,
    color: [f32; 4],
) {
    let [x, y, w, h] = cutout;
    let ow = out_size.0 as f32;
    let oh = out_size.1 as f32;
    if ow <= 0.0 || oh <= 0.0 {
        return;
    }
    let hw = (w * 0.5).max(0.0);
    let hh = (h * 0.5).max(0.0);
    let cx = x + hw;
    let cy = y + hh;
    let r = radius.clamp(0.0, hw.min(hh));
    let f = feather.max(0.5);
    let params = [hw, hh, -(5.0 + f), r];
    let mk = |px: f32, py: f32| ShapeVertex {
        pos: [px, py],
        color,
        aa: [px - cx, py - cy],
        params,
    };
    let tl = mk(0.0, 0.0);
    let tr = mk(ow, 0.0);
    let br = mk(ow, oh);
    let bl = mk(0.0, oh);
    out.extend_from_slice(&[tl, tr, br, tl, br, bl]);
}

fn highlight(out: &mut Vec<ShapeVertex>, h: &ResolvedHighlight, out_size: (u32, u32)) {
    let color = col(h.color);
    let (x, y, w, hh) = (h.x as f32, h.y as f32, h.w as f32, h.h as f32);
    if h.inverted {
        push_inverted_rounded_box_sdf(
            out,
            out_size,
            [x, y, w, hh],
            h.corner_radius_px as f32,
            h.thickness_px as f32,
            color,
        );
        return;
    }
    let t = (h.thickness_px as f32).max(1.0);
    if h.filled {
        if h.corner_radius_px > 0.0 || h.rim {
            push_rounded_box_sdf(out, [x, y, w, hh], h.corner_radius_px as f32, h.rim, color);
        } else {
            push_quad(
                out,
                [[x, y], [x + w, y], [x + w, y + hh], [x, y + hh]],
                color,
            );
        }
    } else {
        // Center the stroke on the path. Only the horizontal bars own the corners.
        let half = t.min(w).min(hh).max(0.0) * 0.5;
        let (x0, x1, x2, x3) = (x - half, x + half, x + w - half, x + w + half);
        let (y0, y1, y2, y3) = (y - half, y + half, y + hh - half, y + hh + half);
        for [l, top, r, bottom] in [
            [x0, y0, x3, y1],
            [x0, y2, x3, y3],
            [x0, y1, x1, y2],
            [x2, y1, x3, y2],
        ] {
            if r > l && bottom > top {
                push_quad(out, [[l, top], [r, top], [r, bottom], [l, bottom]], color);
            }
        }
    }
}

fn ellipse(out: &mut Vec<ShapeVertex>, h: &ResolvedHighlight) {
    let color = col(h.color);
    let cx = (h.x + h.w / 2.0) as f32;
    let cy = (h.y + h.h / 2.0) as f32;
    let rx = (h.w / 2.0) as f32;
    let ry = (h.h / 2.0) as f32;
    let thickness = if h.filled {
        0.0
    } else {
        (h.thickness_px as f32).max(1.0)
    };
    push_ellipse_sdf(out, [cx, cy], rx, ry, thickness, 0.5, color);
}

/// The dark sliver outside a spotlight's rounded corner: a single SDF quad covering the
/// `[corner .. circle_center]` square with exact 1px analytic anti-aliasing along the arc.
fn corner_fill(out: &mut Vec<ShapeVertex>, c: &ResolvedCorner) {
    let color = col(c.color);
    let corner = [c.x as f32, c.y as f32];
    let (rx, ry) = ((c.dx * c.r) as f32, (c.dy * c.r) as f32);
    let center = [corner[0] + rx, corner[1] + ry];
    let params = [c.r as f32, 0.0, -1.0, 0.5];
    let mk = |pos: [f32; 2]| ShapeVertex {
        pos,
        color,
        aa: [pos[0] - center[0], pos[1] - center[1]],
        params,
    };
    let a = mk(corner);
    let b = mk([center[0], corner[1]]);
    let d = mk([corner[0], center[1]]);
    let e = mk(center);
    out.extend_from_slice(&[a, b, e, a, e, d]);
}

/// An analytic SDF half-circle cap extending behind `p` along unit vector `back`, with
/// perpendicular unit vector `n`, radius `r`, and zero overlap with the abutting strip.
fn push_half_cap_sdf(
    out: &mut Vec<ShapeVertex>,
    p: [f32; 2],
    n: [f32; 2],
    back: [f32; 2],
    r: f32,
    color: [f32; 4],
) {
    let pad = r + 1.5;
    let params = [r, r, 0.0, 0.5];
    let mk = |dx: f32, dy: f32| ShapeVertex {
        pos: [p[0] + dx, p[1] + dy],
        color,
        aa: [dx, dy],
        params,
    };
    let a = mk(n[0] * pad, n[1] * pad);
    let b = mk(-n[0] * pad, -n[1] * pad);
    let c = mk(-n[0] * pad + back[0] * pad, -n[1] * pad + back[1] * pad);
    let d = mk(n[0] * pad + back[0] * pad, n[1] * pad + back[1] * pad);
    out.extend_from_slice(&[a, b, c, a, c, d]);
}

/// The unit normal of the segment from `a` to `b` (a quarter turn from its direction).
fn unit_normal(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len = dx.hypot(dy).max(1e-3);
    [-dy / len, dx / len]
}

/// The offset at a joint between segments with normals `a` and `b`: their average, scaled
/// so the stroke's sides stay parallel to both (a miter), at most twice as long on sharp
/// turns.
fn miter(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    let m = [a[0] + b[0], a[1] + b[1]];
    let len = m[0].hypot(m[1]);
    if len < 1e-3 {
        return b;
    }
    let cos = (m[0] * b[0] + m[1] * b[1]) / len;
    let k = 1.0 / (cos.max(0.5) * len);
    [m[0] * k, m[1] * k]
}

/// Emit a pen stroke along `raw_points` with smooth 1px AA skirts along both sides and
/// analytic SDF semicircle caps at both ends, computing miters in one streaming pass.
fn stroke_points(
    out: &mut Vec<ShapeVertex>,
    raw_points: &[[f64; 2]],
    thickness_px: f64,
    color_in: Color,
) {
    let color = col(color_in);
    let h = (thickness_px as f32).max(1.0) / 2.0;
    // Points closer than a pixel to the last kept one only add slivers.
    let mut pts: Vec<[f32; 2]> = Vec::with_capacity(raw_points.len());
    for p in raw_points {
        let q = [p[0] as f32, p[1] as f32];
        match pts.last() {
            Some(l) if (q[0] - l[0]).hypot(q[1] - l[1]) < 1.0 => {}
            _ => pts.push(q),
        }
    }
    let Some(&first) = pts.first() else {
        return;
    };
    if pts.len() == 1 {
        push_ellipse_sdf(out, first, h, h, 0.0, 0.5, color);
        return;
    }

    let h_in = (h - 0.5).max(0.0);
    let h_out = h + 0.5;
    let first_n = unit_normal(pts[0], pts[1]);
    let mut prev_n = first_n;
    let mut prev_li = [first[0] + first_n[0] * h_in, first[1] + first_n[1] * h_in];
    let mut prev_ri = [first[0] - first_n[0] * h_in, first[1] - first_n[1] * h_in];
    let mut prev_lo = [first[0] + first_n[0] * h_out, first[1] + first_n[1] * h_out];
    let mut prev_ro = [first[0] - first_n[0] * h_out, first[1] - first_n[1] * h_out];

    for i in 1..pts.len() {
        let p = pts[i];
        let (joint_n, next_n) = if i + 1 < pts.len() {
            let nn = unit_normal(p, pts[i + 1]);
            (miter(prev_n, nn), nn)
        } else {
            (prev_n, prev_n)
        };
        let li = [p[0] + joint_n[0] * h_in, p[1] + joint_n[1] * h_in];
        let ri = [p[0] - joint_n[0] * h_in, p[1] - joint_n[1] * h_in];
        let lo = [p[0] + joint_n[0] * h_out, p[1] + joint_n[1] * h_out];
        let ro = [p[0] - joint_n[0] * h_out, p[1] - joint_n[1] * h_out];

        if h_in > 0.0 {
            push_quad(out, [prev_li, li, ri, prev_ri], color);
        }
        push_skirt_quad(out, prev_li, li, lo, prev_lo, color, PARAMS_FLAT);
        push_skirt_quad(out, prev_ri, ri, ro, prev_ro, color, PARAMS_FLAT);

        prev_n = next_n;
        prev_li = li;
        prev_ri = ri;
        prev_lo = lo;
        prev_ro = ro;
    }

    // Analytic SDF half-circle caps facing outward from each end.
    let start_back = [-first_n[1], first_n[0]];
    push_half_cap_sdf(out, first, first_n, start_back, h, color);
    let end_back = [prev_n[1], -prev_n[0]];
    push_half_cap_sdf(out, pts[pts.len() - 1], prev_n, end_back, h, color);
}

fn stroke(out: &mut Vec<ShapeVertex>, s: &ResolvedStroke) {
    stroke_points(out, &s.points, s.thickness_px, s.color);
}

/// Points along a quadratic Bézier, ends included.
const CURVE_STEPS: usize = 40;

/// Offset a closed `f32` polygon outward by `d` pixels (positive grows outward regardless of
/// winding) into a caller-provided stack slice.
fn offset_poly_f32<const N: usize>(poly: &[[f32; 2]; N], d: f32) -> [[f32; 2]; N] {
    let mut area = 0.0f32;
    for i in 0..N {
        let a = poly[i];
        let b = poly[(i + 1) % N];
        area += a[0] * b[1] - b[0] * a[1];
    }
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };
    let normal = |a: [f32; 2], b: [f32; 2]| -> [f32; 2] {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy).max(1e-6);
        [(dy / len) * sign, (-dx / len) * sign]
    };
    let mut out = [[0.0f32; 2]; N];
    for i in 0..N {
        let prev = poly[(i + N - 1) % N];
        let cur = poly[i];
        let next = poly[(i + 1) % N];
        let n1 = normal(prev, cur);
        let n2 = normal(cur, next);
        let bx = n1[0] + n2[0];
        let by = n1[1] + n2[1];
        let blen = bx.hypot(by);
        if blen < 1e-6 {
            out[i] = [cur[0] + n1[0] * d, cur[1] + n1[1] * d];
        } else {
            let ux = bx / blen;
            let uy = by / blen;
            let cos = (ux * n1[0] + uy * n1[1]).max(0.35);
            let k = d / cos;
            out[i] = [cur[0] + ux * k, cur[1] + uy * k];
        }
    }
    out
}

/// Stack-allocated polygon offset for `f64` cursor polygons (zero per-frame heap allocation).
fn offset_poly_f64<const N: usize>(poly: &[[f64; 2]; N], d: f64) -> [[f64; 2]; N] {
    let mut area = 0.0f64;
    for i in 0..N {
        let a = poly[i];
        let b = poly[(i + 1) % N];
        area += a[0] * b[1] - b[0] * a[1];
    }
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };
    let normal = |a: [f64; 2], b: [f64; 2]| -> [f64; 2] {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy).max(1e-12);
        [(dy / len) * sign, (-dx / len) * sign]
    };
    let mut out = [[0.0f64; 2]; N];
    for i in 0..N {
        let prev = poly[(i + N - 1) % N];
        let cur = poly[i];
        let next = poly[(i + 1) % N];
        let n1 = normal(prev, cur);
        let n2 = normal(cur, next);
        let bx = n1[0] + n2[0];
        let by = n1[1] + n2[1];
        let blen = bx.hypot(by);
        if blen < 1e-12 {
            out[i] = [cur[0] + n1[0] * d, cur[1] + n1[1] * d];
        } else {
            let ux = bx / blen;
            let uy = by / blen;
            let cos = (ux * n1[0] + uy * n1[1]).max(0.35);
            let k = d / cos;
            out[i] = [cur[0] + ux * k, cur[1] + uy * k];
        }
    }
    out
}

/// An anti-aliased arrowhead triangle whose tip is at `tip`, pointing along unit vector `dir`.
fn arrow_head(
    out: &mut Vec<ShapeVertex>,
    tip: [f32; 2],
    dir: [f32; 2],
    (head, half_width): (f32, f32),
    color: [f32; 4],
) {
    let base = [tip[0] - dir[0] * head, tip[1] - dir[1] * head];
    let perp = [-dir[1], dir[0]];
    let tri = [
        [
            base[0] + perp[0] * half_width,
            base[1] + perp[1] * half_width,
        ],
        tip,
        [
            base[0] - perp[0] * half_width,
            base[1] - perp[1] * half_width,
        ],
    ];
    let inset = 0.5_f32.min(head * 0.15).min(half_width * 0.25);
    let inner = offset_poly_f32(&tri, -inset);
    let outer = offset_poly_f32(&tri, 0.5);
    for pos in inner {
        out.push(flat_v(pos, color, 1.0, PARAMS_FLAT));
    }
    for i in 0..3 {
        let j = (i + 1) % 3;
        push_skirt_quad(
            out,
            inner[i],
            inner[j],
            outer[j],
            outer[i],
            color,
            PARAMS_FLAT,
        );
    }
}

/// Stop inside the head even when one curve step is longer than the whole head.
fn inset_shaft(points: &mut [[f64; 2]], mut inset: f64) -> &mut [[f64; 2]] {
    for i in 1..points.len() {
        let [x, y] = points[i - 1];
        let dx = points[i][0] - x;
        let dy = points[i][1] - y;
        let step = dx.hypot(dy);
        if step > inset {
            let f = inset / step;
            points[i - 1] = [x + f * dx, y + f * dy];
            return &mut points[i - 1..];
        }
        inset -= step;
    }
    &mut []
}

/// A curved arrow: the line through the Bézier from `a` to `b` around `c`, stopping short of
/// each end that carries a head, so the head isn't doubled over. Stack-allocated curve points.
fn curved_arrow(out: &mut Vec<ShapeVertex>, a: &ResolvedArrow, ctrl: [f64; 2]) {
    let (p0, p2) = ([a.from_x, a.from_y], [a.to_x, a.to_y]);
    let mut pts = [[0.0f64; 2]; CURVE_STEPS + 1];
    for (k, slot) in pts.iter_mut().enumerate() {
        let t = k as f64 / CURVE_STEPS as f64;
        let u = 1.0 - t;
        *slot = [
            u * u * p0[0] + 2.0 * u * t * ctrl[0] + t * t * p2[0],
            u * u * p0[1] + 2.0 * u * t * ctrl[1] + t * t * p2[1],
        ];
    }
    let len: f64 = pts
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]))
        .sum();
    let th = a.thickness_px.max(1.0);
    let head = (th * 4.0).max(10.0).min(len * 0.5);
    let mut shaft = &mut pts[..];
    if a.head_from {
        shaft = inset_shaft(shaft, head * 0.9);
    }
    if a.head_to {
        shaft.reverse();
        shaft = inset_shaft(shaft, head * 0.9);
        shaft.reverse();
    }
    stroke_points(out, shaft, th, a.color);
    let color = col(a.color);
    let size = (head as f32, head as f32 * 0.55);
    let unit = |from: [f64; 2], to: [f64; 2]| {
        let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
        let l = dx.hypot(dy).max(1e-6);
        [(dx / l) as f32, (dy / l) as f32]
    };
    let tip = |p: [f64; 2]| [p[0] as f32, p[1] as f32];
    if a.head_to {
        arrow_head(out, tip(p2), unit(ctrl, p2), size, color);
    }
    if a.head_from {
        arrow_head(out, tip(p0), unit(ctrl, p0), size, color);
    }
}

fn arrow(out: &mut Vec<ShapeVertex>, a: &ResolvedArrow) {
    if let Some(ctrl) = a.ctrl {
        curved_arrow(out, a, ctrl);
        return;
    }
    let color = col(a.color);
    let from = [a.from_x as f32, a.from_y as f32];
    let to = [a.to_x as f32, a.to_y as f32];
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    let dir = [dx / len, dy / len];
    let perp = [-dir[1], dir[0]];
    let th = (a.thickness_px as f32).max(1.0);
    // A slightly larger head with a guaranteed minimum so thin arrows still read, capped
    // so it never overruns a short arrow.
    let head = (th * 4.0).max(10.0).min(len * 0.5);
    let head_hw = head * 0.55;
    let h = th / 2.0;

    // Pull the shaft in on whichever end carries a head, so the head isn't doubled over.
    let s_from = if a.head_from {
        [from[0] + dir[0] * head, from[1] + dir[1] * head]
    } else {
        from
    };
    let s_to = if a.head_to {
        [to[0] - dir[0] * head, to[1] - dir[1] * head]
    } else {
        to
    };

    let h_in = (h - 0.5).max(0.0);
    let h_out = h + 0.5;
    let lf = [s_from[0] + perp[0] * h_in, s_from[1] + perp[1] * h_in];
    let lt = [s_to[0] + perp[0] * h_in, s_to[1] + perp[1] * h_in];
    let rf = [s_from[0] - perp[0] * h_in, s_from[1] - perp[1] * h_in];
    let rt = [s_to[0] - perp[0] * h_in, s_to[1] - perp[1] * h_in];
    let lfo = [s_from[0] + perp[0] * h_out, s_from[1] + perp[1] * h_out];
    let lto = [s_to[0] + perp[0] * h_out, s_to[1] + perp[1] * h_out];
    let rfo = [s_from[0] - perp[0] * h_out, s_from[1] - perp[1] * h_out];
    let rto = [s_to[0] - perp[0] * h_out, s_to[1] - perp[1] * h_out];
    if h_in > 0.0 {
        push_quad(out, [lf, lt, rt, rf], color);
    }
    push_skirt_quad(out, lf, lt, lto, lfo, color, PARAMS_FLAT);
    push_skirt_quad(out, rf, rt, rto, rfo, color, PARAMS_FLAT);

    if a.head_to {
        arrow_head(out, to, dir, (head, head_hw), color);
    }
    if a.head_from {
        arrow_head(out, from, [-dir[0], -dir[1]], (head, head_hw), color);
    }
}

/// The pointer's drawn height in pixels: a click presses it slightly smaller toward its
/// tip, and fading out while idle it also shrinks a little.
#[must_use]
pub fn cursor_scale(c: &ResolvedCursor) -> f64 {
    let fade = c.opacity.clamp(0.0, 1.0);
    c.size * (1.0 - 0.14 * c.press.clamp(0.0, 1.0)) * (0.8 + 0.2 * fade)
}

/// The highlight disc under the pointer, when it has one, faded with the pointer.
fn cursor_halo(out: &mut Vec<ShapeVertex>, c: &ResolvedCursor) {
    if !c.halo {
        return;
    }
    let tip = [c.x as f32, c.y as f32];
    let radius = (cursor_scale(c) * CURSOR_HALO_RADIUS) as f32;
    let [r, g, b, a] = CURSOR_HALO;
    let color = [r, g, b, a * c.group_opacity() as f32];
    push_ellipse_sdf(out, tip, radius, radius, 0.0, 0.5, color);
}

/// Append the pointer's anti-aliased vertices into `out` (reusing the caller's allocation).
pub fn fill_pointer_vertices(out: &mut Vec<ShapeVertex>, c: &ResolvedCursor) {
    fill_pointer_vertices_ex(out, c, true);
}

/// Append the pointer's anti-aliased vertices into `out`, optionally omitting per-part vector
/// shadow geometry when the compositor casts a unified 9-tap sprite shadow from the local
/// `PointerLayer` silhouette instead (eliminating multi-part shadow overlap blotches).
pub fn fill_pointer_vertices_ex(
    out: &mut Vec<ShapeVertex>,
    c: &ResolvedCursor,
    include_shadow: bool,
) {
    let draw_shadow = include_shadow && c.shadow;
    let scale = cursor_scale(c);
    let body = c.color.map_or(CURSOR_BODY, |[r, g, b]| [r, g, b, 1.0]);
    let luma = 0.2126 * body[0] + 0.7152 * body[1] + 0.0722 * body[2];
    let outline_color = if luma < 0.4 {
        CURSOR_LIGHT_OUTLINE
    } else {
        CURSOR_OUTLINE
    };
    let shadow_feather = (0.045 * scale).max(1.5) as f32;
    match c.look {
        PointerLook::Image => return,
        PointerLook::Dot => {
            let disc = |out: &mut Vec<ShapeVertex>,
                        grow: f64,
                        shift: [f64; 2],
                        feather: f32,
                        color: [f32; 4]| {
                let at = [
                    (c.x + shift[0] * scale) as f32,
                    (c.y + shift[1] * scale) as f32,
                ];
                let r = ((DOT_RADIUS + grow) * scale) as f32;
                push_ellipse_sdf(out, at, r, r, 0.0, feather, color);
            };
            if draw_shadow {
                disc(
                    out,
                    CURSOR_SHADOW_GROW,
                    CURSOR_SHADOW_SHIFT,
                    shadow_feather,
                    CURSOR_SHADOW,
                );
            }
            disc(out, CURSOR_OUTLINE_GROW, [0.0, 0.0], 0.5, outline_color);
            disc(out, 0.0, [0.0, 0.0], 0.5, body);
            return;
        }
        PointerLook::Classic => {}
    }
    let scale_safe = scale.max(1.0);
    let aa_inset = (0.5 / scale_safe).min(0.035);
    let aa_outset = 0.5 / scale_safe;
    let shadow_outset = f64::from(shadow_feather) / scale_safe;

    let Some(parts) = pointer_parts(c.shape) else {
        if draw_shadow {
            let shadow = offset_poly_f64(&ARROW, CURSOR_SHADOW_GROW);
            fill_arrow_aa(
                out,
                c,
                scale,
                &shadow,
                CURSOR_SHADOW_SHIFT,
                0.0,
                shadow_outset,
                CURSOR_SHADOW,
                PARAMS_SOFT_SKIRT,
            );
        }
        let outline = offset_poly_f64(&ARROW, CURSOR_OUTLINE_GROW);
        fill_arrow_aa(
            out,
            c,
            scale,
            &outline,
            [0.0, 0.0],
            aa_inset,
            aa_outset,
            outline_color,
            PARAMS_FLAT,
        );
        fill_arrow_aa(
            out,
            c,
            scale,
            &ARROW,
            [0.0, 0.0],
            aa_inset,
            aa_outset,
            body,
            PARAMS_FLAT,
        );
        return;
    };
    // Layer by layer across all the parts, so no part's outline lies over another's body.
    // Multi-part cursors (e.g. Hand fingers + palm) abut along shared edges, so keep the
    // interior at full polygon size (`inset = 0`) and feather outward for seamless AA.
    let part_outset = 0.75 / scale_safe;
    if draw_shadow {
        for part in &parts {
            let shadow = offset_polygon(part, CURSOR_SHADOW_GROW);
            let outer = offset_polygon(&shadow, shadow_outset);
            fill_convex_aa(
                out,
                c,
                scale,
                &shadow,
                &outer,
                CURSOR_SHADOW_SHIFT,
                CURSOR_SHADOW,
                PARAMS_SOFT_SKIRT,
            );
        }
    }
    for part in &parts {
        let outline = offset_polygon(part, CURSOR_OUTLINE_GROW);
        let outer = offset_polygon(&outline, part_outset);
        fill_convex_aa(
            out,
            c,
            scale,
            &outline,
            &outer,
            [0.0, 0.0],
            outline_color,
            PARAMS_FLAT,
        );
    }
    for part in &parts {
        let outer = offset_polygon(part, part_outset);
        fill_convex_aa(out, c, scale, part, &outer, [0.0, 0.0], body, PARAMS_FLAT);
    }
}

/// The pointer itself, fully opaque: a soft shadow (unless turned off), an outline, then
/// the body (white unless the style names a color; a dark body gets a light outline).
/// Its opacity is applied to all of it as one layer by the compositor, so the outline
/// never shows through a see-through body. Nothing for a picture pointer, which the
/// compositor draws from its texture.
#[cfg(test)]
#[must_use]
pub fn pointer_vertices(c: &ResolvedCursor) -> Vec<ShapeVertex> {
    let mut out = Vec::new();
    fill_pointer_vertices(&mut out, c);
    out
}

/// Fill a convex polygon with an anti-aliasing outer skirt between `inner` and `outer`.
#[allow(clippy::too_many_arguments)]
fn fill_convex_aa(
    out: &mut Vec<ShapeVertex>,
    c: &ResolvedCursor,
    scale: f64,
    inner: &[[f64; 2]],
    outer: &[[f64; 2]],
    shift: [f64; 2],
    color: [f32; 4],
    params: [f32; 4],
) {
    let px = |p: [f64; 2]| {
        [
            (c.x + (p[0] + shift[0]) * scale) as f32,
            (c.y + (p[1] + shift[1]) * scale) as f32,
        ]
    };
    let n = inner.len();
    for k in 1..n.saturating_sub(1) {
        for pos in [px(inner[0]), px(inner[k]), px(inner[k + 1])] {
            out.push(flat_v(pos, color, 1.0, params));
        }
    }
    for i in 0..n {
        let j = (i + 1) % n;
        push_skirt_quad(
            out,
            px(inner[i]),
            px(inner[j]),
            px(outer[j]),
            px(outer[i]),
            color,
            params,
        );
    }
}

/// Fill the 7-vertex arrow polygon with stack-allocated inset/outset anti-aliasing skirts.
#[allow(clippy::too_many_arguments)]
fn fill_arrow_aa(
    out: &mut Vec<ShapeVertex>,
    c: &ResolvedCursor,
    scale: f64,
    poly: &[[f64; 2]; 7],
    shift: [f64; 2],
    inset: f64,
    outset: f64,
    color: [f32; 4],
    params: [f32; 4],
) {
    let inner = if inset > 0.0 {
        offset_poly_f64(poly, -inset)
    } else {
        *poly
    };
    let outer = offset_poly_f64(poly, outset);
    let px = |p: [f64; 2]| {
        [
            (c.x + (p[0] + shift[0]) * scale) as f32,
            (c.y + (p[1] + shift[1]) * scale) as f32,
        ]
    };
    for [a, b, t] in ARROW_TRIS {
        for pos in [px(inner[a]), px(inner[b]), px(inner[t])] {
            out.push(flat_v(pos, color, 1.0, params));
        }
    }
    for i in 0..7 {
        let j = (i + 1) % 7;
        push_skirt_quad(
            out,
            px(inner[i]),
            px(inner[j]),
            px(outer[j]),
            px(outer[i]),
            color,
            params,
        );
    }
}

/// Append the triangle list for all of a scene's highlights, ripples, strokes, arrows,
/// caption plate, and cursor halo into `out` (reusing the caller's allocation).
pub fn fill_shape_vertices(
    out: &mut Vec<ShapeVertex>,
    scene: &Scene,
    highlights: &[ResolvedHighlight],
    key_shift: f64,
    plate: Option<&ResolvedHighlight>,
    out_size: (u32, u32),
) {
    // Spotlight corners go with the dark bands they round off: under everything else.
    for c in &scene.spot_corners {
        corner_fill(out, c);
    }
    for h in highlights.iter().chain(&scene.ripples) {
        if h.ellipse {
            ellipse(out, h);
        } else {
            highlight(out, h, out_size);
        }
    }
    for chip in &scene.key_chips {
        let mut shifted = *chip;
        shifted.y += key_shift;
        highlight(out, &shifted, out_size);
    }
    for s in &scene.strokes {
        stroke(out, s);
    }
    for a in &scene.arrows {
        arrow(out, a);
    }
    for m in &scene.masks {
        highlight(out, m, out_size);
    }
    if let Some(p) = plate {
        highlight(out, p, out_size);
    }
    // Last, under only the pointer, which sits above everything it points at (the
    // compositor draws it next: see [`fill_pointer_vertices`]).
    if let Some(c) = &scene.cursor {
        cursor_halo(out, c);
    }
}

/// Build the triangle list for all of a scene's highlights, strokes and arrows, and the
/// caption's `plate` (sized by the compositor, which measures the caption's text).
#[cfg(test)]
#[must_use]
pub fn build_shape_vertices(
    scene: &Scene,
    plate: Option<&ResolvedHighlight>,
    out_size: (u32, u32),
) -> Vec<ShapeVertex> {
    let mut out = Vec::new();
    fill_shape_vertices(&mut out, scene, &scene.highlights, 0.0, plate, out_size);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pen(points: Vec<[f64; 2]>) -> ResolvedStroke {
        ResolvedStroke {
            points,
            thickness_px: 4.0,
            color: Color::WHITE,
        }
    }

    #[test]
    fn a_thin_curved_shaft_meets_both_heads_between_samples() {
        let mut points = [[0.0, 0.0], [50.0, 0.0], [100.0, 0.0]];
        let shaft = inset_shaft(&mut points, 10.8);
        assert!((shaft[0][0] - 10.8).abs() < 1e-9);
        shaft.reverse();
        let shaft = inset_shaft(shaft, 10.8);
        assert!((shaft[0][0] - 89.2).abs() < 1e-9);
        assert_eq!(shaft.len(), 3);
    }

    #[test]
    fn a_stroke_is_an_aa_strip_with_sdf_round_ends() {
        let mut out = Vec::new();
        let s = pen(vec![[10.0, 10.0], [50.0, 10.0], [50.0, 40.0]]);
        stroke(&mut out, &s);
        // Two segments (each: 1 core quad + 2 AA skirt quads = 18 verts) + two 6-vert SDF caps.
        assert_eq!(out.len(), 2 * 18 + 2 * 6);
        // Geometry stays tightly bounded around the path (half-thickness 2px + 1.5px SDF pad).
        for v in &out {
            let [x, y] = v.pos;
            assert!((6.4..=53.6).contains(&x), "x {x}");
            assert!((6.4..=43.6).contains(&y), "y {y}");
        }
    }

    const PLAIN: ResolvedCursor = ResolvedCursor {
        x: 100.0,
        y: 100.0,
        size: 20.0,
        press: 0.0,
        opacity: 1.0,
        shape: vuoom_project::PointerShape::Arrow,
        color: None,
        halo: false,
        look: PointerLook::Classic,
        hotspot: [0.0, 0.0],
        alpha: 1.0,
        shadow: true,
    };

    /// Vertices in a single SDF disc/ellipse/ring quad.
    const SDF_QUAD: usize = 6;

    #[test]
    fn a_pointer_takes_its_color() {
        let white = pointer_vertices(&PLAIN);
        // The body is drawn last: white by default.
        assert_eq!(white.last().unwrap().color, [1.0, 1.0, 1.0, 1.0]);
        let dark = pointer_vertices(&ResolvedCursor {
            color: Some([0.0, 0.0, 0.0]),
            ..PLAIN
        });
        assert_eq!(dark.last().unwrap().color, [0.0, 0.0, 0.0, 1.0]);
        // A dark body gets a light outline.
        assert!(dark.iter().any(|v| v.color == [1.0, 1.0, 1.0, 0.95]));
        // Drawn opaque even when see-through: the compositor fades it as one layer.
        let faint = pointer_vertices(&ResolvedCursor {
            alpha: 0.3,
            ..PLAIN
        });
        assert_eq!(faint.last().unwrap().color[3], 1.0);
        // AA skirt vertices carry 0.0 edge coverage alongside 1.0 core coverage.
        assert!(white.iter().any(|v| v.aa[0] == 0.0));
        assert!(white.iter().any(|v| v.aa[0] == 1.0));
    }

    #[test]
    fn the_shadow_can_be_turned_off() {
        let with = pointer_vertices(&PLAIN);
        let without = pointer_vertices(&ResolvedCursor {
            shadow: false,
            ..PLAIN
        });
        // The arrow's shadow is one more copy of its AA-skirted triangles.
        assert_eq!(with.len(), without.len() * 3 / 2);
        assert!(with.iter().any(|v| v.color == [0.0, 0.0, 0.0, 0.22]));
        assert!(!without.iter().any(|v| v.color == [0.0, 0.0, 0.0, 0.22]));
    }

    #[test]
    fn a_dot_is_three_sdf_discs_around_the_point() {
        let dot = pointer_vertices(&ResolvedCursor {
            look: PointerLook::Dot,
            ..PLAIN
        });
        assert_eq!(dot.len(), 3 * SDF_QUAD);
        // Body SDF quad sits centered on the point with exact DOT_RADIUS * scale.
        let body = &dot[2 * SDF_QUAD..];
        let r = (DOT_RADIUS * cursor_scale(&PLAIN)) as f32;
        assert!((body[0].params[0] - r).abs() < 1e-4);
        assert!((body[0].params[1] - r).abs() < 1e-4);
        assert_eq!(body[0].params[2], 0.0);
        let no_shadow = pointer_vertices(&ResolvedCursor {
            look: PointerLook::Dot,
            shadow: false,
            ..PLAIN
        });
        assert_eq!(no_shadow.len(), 2 * SDF_QUAD);
    }

    #[test]
    fn a_picture_pointer_has_no_vector_body() {
        let pic = ResolvedCursor {
            look: PointerLook::Image,
            ..PLAIN
        };
        assert!(pointer_vertices(&pic).is_empty());
    }

    #[test]
    fn the_halo_fades_with_the_pointer() {
        let mut out = Vec::new();
        cursor_halo(&mut out, &PLAIN);
        assert!(out.is_empty());
        let lit = ResolvedCursor {
            halo: true,
            alpha: 0.5,
            ..PLAIN
        };
        cursor_halo(&mut out, &lit);
        assert_eq!(out.len(), SDF_QUAD);
        assert_eq!(out[0].color, [1.0, 0.84, 0.2, 0.16]);
    }

    #[test]
    fn a_rounded_corner_stays_inside_its_square() {
        let mut out = Vec::new();
        let c = ResolvedCorner {
            x: 100.0,
            y: 50.0,
            dx: -1.0,
            dy: 1.0,
            r: 20.0,
            color: Color::WHITE,
        };
        corner_fill(&mut out, &c);
        assert_eq!(out.len(), SDF_QUAD);
        assert_eq!(out[0].params[2], -1.0);
        // Top-right corner of a clear rect: the sliver lies left of x and below y.
        for v in &out {
            let [x, y] = v.pos;
            assert!((79.99..=100.01).contains(&x), "x {x}");
            assert!((49.99..=70.01).contains(&y), "y {y}");
        }
    }

    #[test]
    fn a_single_point_is_a_dot_and_repeats_are_dropped() {
        let mut out = Vec::new();
        stroke(&mut out, &pen(vec![[5.0, 5.0], [5.2, 5.1]]));
        assert_eq!(out.len(), SDF_QUAD);
        let mut none = Vec::new();
        stroke(&mut none, &pen(Vec::new()));
        assert!(none.is_empty());
    }

    #[test]
    fn build_shape_vertices_emits_sdf_quads_for_ripples_and_halo() {
        let scene = Scene {
            layout: crate::layout::CompositeLayout {
                src_rect: crate::layout::NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                dst_rect: crate::layout::PxRect {
                    x: 0.0,
                    y: 0.0,
                    w: 200.0,
                    h: 200.0,
                },
                corner_radius_px: 0.0,
                shadow: crate::layout::PxShadow::default(),
            },
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            spot_corners: Vec::new(),
            strokes: Vec::new(),
            ripples: vec![ResolvedHighlight {
                x: 80.0,
                y: 80.0,
                w: 40.0,
                h: 40.0,
                thickness_px: 3.0,
                filled: false,
                ellipse: true,
                corner_radius_px: 0.0,
                rim: false,
                inverted: false,
                color: Color::WHITE,
            }],
            key_chips: Vec::new(),
            key_texts: Vec::new(),
            masks: Vec::new(),
            mosaics: Vec::new(),
            cursor: Some(ResolvedCursor {
                halo: true,
                ..PLAIN
            }),
            camera: None,
            caption: None,
            blur_from: None,
            blur_to: None,
        };
        let verts = build_shape_vertices(&scene, None, (200, 200));
        // 1 ripple SDF quad + 1 cursor halo SDF quad = 12 vertices.
        assert_eq!(verts.len(), 2 * SDF_QUAD);
        assert_eq!(verts[0].params[2], 3.0); // ring thickness
        assert_eq!(verts[SDF_QUAD].params[2], 0.0); // filled halo disc
    }

    #[test]
    fn centered_rectangle_strokes_cover_the_corners_once() {
        for thickness in [4.0, 80.0] {
            let rect = ResolvedHighlight {
                x: 20.0,
                y: 30.0,
                w: 100.0,
                h: 40.0,
                thickness_px: thickness,
                filled: false,
                ellipse: false,
                corner_radius_px: 0.0,
                rim: false,
                inverted: false,
                color: Color::rgba(1.0, 1.0, 1.0, 0.5),
            };
            let mut verts = Vec::new();
            highlight(&mut verts, &rect, (200, 200));
            let t = thickness.min(40.0) as f32;
            assert_eq!(verts[0].pos, [20.0 - t / 2.0, 30.0 - t / 2.0]);
            let area: f32 = verts
                .as_chunks::<6>()
                .0
                .iter()
                .map(|q| (q[2].pos[0] - q[0].pos[0]) * (q[2].pos[1] - q[0].pos[1]))
                .sum();
            assert_eq!(area, 2.0 * (100.0 + 40.0) * t);
        }
    }

    #[test]
    fn rounded_pills_and_inverted_spotlights_emit_single_sdf_quads() {
        let mut pill_verts = Vec::new();
        let pill = ResolvedHighlight {
            x: 20.0,
            y: 30.0,
            w: 100.0,
            h: 40.0,
            thickness_px: 0.0,
            filled: true,
            ellipse: false,
            corner_radius_px: 10.0,
            rim: true,
            inverted: false,
            color: Color::BLACK,
        };
        highlight(&mut pill_verts, &pill, (200, 200));
        assert_eq!(pill_verts.len(), SDF_QUAD);
        assert_eq!(pill_verts[0].params, [50.0, 20.0, -4.0, 10.0]);

        let mut spot_verts = Vec::new();
        let spot = ResolvedHighlight {
            x: 40.0,
            y: 50.0,
            w: 80.0,
            h: 60.0,
            thickness_px: 2.5,
            filled: true,
            ellipse: false,
            corner_radius_px: 12.0,
            rim: false,
            inverted: true,
            color: Color::rgba(0.0, 0.0, 0.0, 0.6),
        };
        highlight(&mut spot_verts, &spot, (200, 200));
        assert_eq!(spot_verts.len(), SDF_QUAD);
        assert_eq!(spot_verts[0].params, [40.0, 30.0, -7.5, 12.0]);
    }
}
