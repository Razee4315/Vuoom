// Pure geometry + timeline math shared by the editor. No reactive state.
import type { SerVec, SpeedRegion, TimeRange, Trim, Vec2 } from "./types";

export const clamp01 = (n: number) => Math.min(1, Math.max(0, n));
export const v2 = (p: SerVec | Vec2): Vec2 => (Array.isArray(p) ? { x: p[0], y: p[1] } : p);
// Which ends of an arrow carry a head, mirroring vuoom_render's resolution of ArrowStyle.
export const arrowHeads = (style?: string) =>
  style === "Line"
    ? { from: false, to: false }
    : style === "DoubleArrow"
      ? { from: true, to: true }
      : { from: false, to: true };
export const distToSeg = (p: Vec2, a: Vec2, b: Vec2) => {
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  const len2 = dx * dx + dy * dy || 1e-9;
  let t = ((p.x - a.x) * dx + (p.y - a.y) * dy) / len2;
  t = Math.min(1, Math.max(0, t));
  return Math.hypot(p.x - (a.x + t * dx), p.y - (a.y + t * dy));
};

/** Distance from `p` to the quadratic curve `a`-`ctrl`-`b` (a bowed arrow), close enough to
 *  click on: the curve is walked in short straight steps. */
export const distToCurve = (p: Vec2, a: Vec2, ctrl: Vec2, b: Vec2) => {
  const STEPS = 16;
  let best = Number.POSITIVE_INFINITY;
  let prev = a;
  for (let i = 1; i <= STEPS; i++) {
    const t = i / STEPS;
    const u = 1 - t;
    const next = {
      x: u * u * a.x + 2 * u * t * ctrl.x + t * t * b.x,
      y: u * u * a.y + 2 * u * t * ctrl.y + t * t * b.y,
    };
    best = Math.min(best, distToSeg(p, prev, next));
    prev = next;
  }
  return best;
};

/** Annotation opacity at time `t` in 0..1, mirroring vuoom_project::timing::TimeRange::opacity_at. */
export function rangeOpacity(r: TimeRange, t: number): number {
  if (t < r.start || t >= r.end) return 0;
  let o = 1;
  if (r.fade_in > 0 && t < r.start + r.fade_in) {
    o = Math.min(o, (t - r.start) / r.fade_in);
  }
  if (r.fade_out > 0 && t > r.end - r.fade_out) {
    o = Math.min(o, (r.end - t) / r.fade_out);
  }
  return clamp01(o);
}

interface Span extends Trim {
  factor: number;
  outStart: number;
  outEnd: number;
}

// Sequential playback usually stays in the same span or advances by one. A seek
// outside those two spans takes a binary search, regardless of the jump distance.
function spanLookup(spans: Span[], start: "start" | "outStart", end: "end" | "outEnd") {
  let cursor = 0;
  return (time: number) => {
    let span = spans[cursor];
    if (span && time >= span[start] && time < span[end]) return span;
    span = spans[cursor + 1];
    if (span && time >= span[start] && time < span[end]) {
      cursor++;
      return span;
    }
    let lo = 0;
    let hi = spans.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (spans[mid][end] <= time) lo = mid + 1;
      else hi = mid;
    }
    cursor = Math.min(lo, Math.max(0, spans.length - 1));
    const found = spans[lo];
    return found && time >= found[start] ? found : undefined;
  };
}

/** Cuts take precedence, then the earliest starting active speed region. */
export function buildTimelineMap(duration: number, trim: Trim | null, regions: SpeedRegion[], cuts: Trim[]) {
  const start = Math.max(0, Math.min(duration, trim?.start ?? 0));
  const end = Math.max(start, Math.min(duration, trim?.end ?? duration));
  const bounds = new Set([start, end]);
  const speeds = regions.filter(r => r.factor > 0 && r.end > r.start && r.end > start && r.start < end)
    .sort((a, b) => a.start - b.start);
  for (const r of speeds) {
    bounds.add(Math.max(start, r.start));
    bounds.add(Math.min(end, r.end));
  }
  const mergedCuts: Trim[] = [];
  for (const c of cuts.slice().sort((a, b) => a.start - b.start)) {
    const s = Math.max(start, c.start);
    const e = Math.min(end, c.end);
    if (e <= s) continue;
    const last = mergedCuts.at(-1);
    if (last && s <= last.end) last.end = Math.max(last.end, e);
    else mergedCuts.push({ start: s, end: e });
  }
  for (const c of mergedCuts) {
    bounds.add(c.start);
    bounds.add(c.end);
  }

  const edges = [...bounds].sort((a, b) => a - b);
  const spans: Span[] = [];
  let ci = 0;
  let si = 0;
  let outDur = 0;
  for (let i = 1; i < edges.length; i++) {
    const s = edges[i - 1];
    const e = edges[i];
    while (ci < mergedCuts.length && mergedCuts[ci].end <= s) ci++;
    while (si < speeds.length && speeds[si].end <= s) si++;
    const factor = mergedCuts[ci]?.start <= s ? Infinity : speeds[si]?.start <= s ? speeds[si].factor : 1;
    const outStart = outDur;
    outDur += (e - s) / factor;
    const prev = spans.at(-1);
    if (prev && prev.factor === factor) {
      prev.end = e;
      prev.outEnd = outDur;
    } else spans.push({ start: s, end: e, factor, outStart, outEnd: outDur });
  }
  const audibleSpans = spans.filter(s => s.outEnd > s.outStart);
  const firstAudibleStart = audibleSpans[0]?.start ?? end;
  const sourceSpan = spanLookup(spans, "start", "end");
  const outputSpan = spanLookup(audibleSpans, "outStart", "outEnd");
  return {
    start, outDur, mergedCuts, end, sourceSpan,
    speedAt: (t: number) => sourceSpan(t)?.factor ?? 1,
    sourceToOut(t: number) {
      if (t <= start) return 0;
      const span = sourceSpan(t);
      return span ? span.outStart + (t - span.start) / span.factor : outDur;
    },
    outToSource(t: number) {
      if (t <= 0) return firstAudibleStart;
      const span = outputSpan(t);
      return span ? span.start + (t - span.outStart) * span.factor : end;
    },
  };
}

// The editor, inspector and export dialog share immutable clip-state inputs.
let cached: { duration: number; trim: Trim | null; regions: SpeedRegion[]; cuts: Trim[]; map: ReturnType<typeof buildTimelineMap> } | undefined;
export function timelineMap(duration: number, trim: Trim | null, regions: SpeedRegion[], cuts: Trim[]) {
  if (!cached || duration !== cached.duration || trim !== cached.trim || regions !== cached.regions || cuts !== cached.cuts) {
    cached = { duration, trim, regions, cuts, map: buildTimelineMap(duration, trim, regions, cuts) };
  }
  return cached.map;
}

export function outputDuration(duration: number, trim: Trim | null, regions: SpeedRegion[], cuts: Trim[]) {
  return timelineMap(duration, trim, regions, cuts).outDur;
}

/**
 * What the zoom tool framed, from the drag's start `a` to the pointer `b` (normalized frame
 * coordinates). A zoom's view keeps the frame's shape, so the frame is a square in normalized
 * terms, grown from the start toward the pointer; `amount` is what fits it, 1.2× to 4×. A
 * click (a tiny drag) aims at `a` with the clip's zoom strength `fallback`.
 */
export function zoomFrame(a: Vec2, b: Vec2, fallback: number): { x: number; y: number; side: number; amount: number } {
  const dx = b.x - a.x;
  const dy = b.y - a.y;
  const drawn = Math.min(1, Math.max(Math.abs(dx), Math.abs(dy)));
  if (drawn < 0.03) {
    const amount = Math.min(4, Math.max(1.2, fallback));
    return { x: a.x, y: a.y, side: 1 / amount, amount };
  }
  const amount = Math.min(4, Math.max(1.2, 1 / drawn));
  const side = 1 / amount;
  return {
    x: a.x + ((Math.sign(dx) || 1) * side) / 2,
    y: a.y + ((Math.sign(dy) || 1) * side) / 2,
    side,
    amount,
  };
}

/** An SVG path for a rectangle with corners rounded by `r` (never past half a side), drawn
 *  as one closed sub-path so it can cut a hole with fill-rule evenodd. */
export function roundedRectPath(x: number, y: number, w: number, h: number, r: number): string {
  const k = Math.max(0, Math.min(r, w / 2, h / 2));
  if (k < 0.5) return `M${x} ${y}h${w}v${h}h${-w}Z`;
  return (
    `M${x + k} ${y}h${w - 2 * k}a${k} ${k} 0 0 1 ${k} ${k}v${h - 2 * k}` +
    `a${k} ${k} 0 0 1 ${-k} ${k}h${-(w - 2 * k)}a${k} ${k} 0 0 1 ${-k} ${-k}` +
    `v${-(h - 2 * k)}a${k} ${k} 0 0 1 ${k} ${-k}Z`
  );
}

/**
 * A rectangle of a locked shape (`ratio` = width / height), sized from a point that stays put:
 * (`ax`, `ay`), growing right or down for 1, left or up for -1, and both ways for 0 (an edge
 * handle leaves that side free, so it may slide). At most `width` wide and never outside a
 * `vw` x `vh` area, which would cut it out of shape.
 */
export function lockedRect(
  ax: number,
  ay: number,
  hx: number,
  hy: number,
  width: number,
  ratio: number,
  vw: number,
  vh: number,
): { x: number; y: number; w: number; h: number } {
  const roomX = hx > 0 ? vw - ax : hx < 0 ? ax : vw;
  const roomY = hy > 0 ? vh - ay : hy < 0 ? ay : vh;
  const w = Math.max(0, Math.min(width, roomX, roomY * ratio));
  const h = w / ratio;
  const slide = (center: number, size: number, most: number) =>
    Math.max(0, Math.min(most - size, center - size / 2));
  return {
    x: hx > 0 ? ax : hx < 0 ? ax - w : slide(ax, w, vw),
    y: hy > 0 ? ay : hy < 0 ? ay - h : slide(ay, h, vh),
    w,
    h,
  };
}

/** Where a move by `d` along one axis stops, for something spanning `from`..`to` that has to
 *  stay within 0..1. */
export const keepWithin = (d: number, from: number, to: number) => Math.min(Math.max(d, -from), 1 - to);
