// The wordmark, drawn rather than typeset: one stroke weight, round caps, the logo's own V.
// It is elastic. Give it any box and the letters stretch to fill it, so a phone and an
// ultrawide both get a poster. The small windows inside the strokes are where the scenes live.
import type { SceneId } from './scenes/types';

export interface Slot {
  id: SceneId;
  /** Centre and size in world units. The red dot is a circle, the rest are screens. */
  x: number;
  y: number;
  w: number;
  h: number;
  r?: number;
}

export interface Word {
  stroke: number;
  /** The letters as one SVG path, stroked with round caps. */
  d: string;
  dot: { x: number; y: number; r: number };
  slots: Slot[];
  /** Centre of each letter, for the stretch under the pointer. */
  mid: number[];
}

type Glyph = 'v' | 'u' | 'o' | 'm';
const STEMS: Record<Glyph, number> = { v: 2, u: 2, o: 2, m: 3 };
const COUNTERS: Record<Glyph, number> = { v: 1.55, u: 1, o: 1, m: 1.9 };

interface Box {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}

/** `lift` stretches each of the five letters upward from the baseline: 1 is at rest. */
export function layoutWord(W: number, H: number, box: Box, lift: readonly number[]): Word {
  const two = H > W * 1.12;
  const rows: Glyph[][] = two ? [['v', 'u'], ['o', 'o', 'm']] : [['v', 'u', 'o', 'o', 'm']];
  const bw = box.x1 - box.x0;
  const bh = box.y1 - box.y0;

  // Stroke weight comes from the densest row, then every row justifies its own counters.
  const dense = rows[rows.length - 1];
  const stems = dense.reduce((n, g) => n + STEMS[g], 0);
  const stroke = Math.min(bw / (stems * (two ? 1.52 : 1.66)), bh / rows.length / 3.1);
  const rowGap = two ? stroke * 0.55 : 0;
  const rowH = (bh - rowGap * (rows.length - 1)) / rows.length;

  const d: string[] = [];
  const n2 = (v: number) => Math.round(v * 100) / 100;
  const M = (x: number, y: number) => d.push(`M${n2(x)} ${n2(y)}`);
  const L = (x: number, y: number) => d.push(`L${n2(x)} ${n2(y)}`);
  const A = (r: number, x: number, y: number, cw = 1) => d.push(`A${n2(r)} ${n2(r)} 0 0 ${cw} ${n2(x)} ${n2(y)}`);
  const slots: Slot[] = [];
  const mid: number[] = [];
  let dot = { x: 0, y: 0, r: 0 };
  let n = 0;
  let oSeen = 0;
  const half = stroke / 2;
  const sw = stroke * 0.76;
  const shot = (id: SceneId, cx: number, base: number, h: number, f: number) => {
    slots.push({ id, x: cx, y: base - h * f, w: sw, h: (sw * H) / W });
  };

  rows.forEach((row, ri) => {
    const s = row.reduce((k, g) => k + STEMS[g], 0) * stroke;
    // Gaps between letters are a share of the counter, wider after the V to clear the dot.
    const gapShare = row.map((g, i) => (i === row.length - 1 ? 0 : g === 'v' ? 0.66 : 0.44));
    const shares = row.reduce((k, g, i) => k + COUNTERS[g] + gapShare[i], 0);
    const c = (bw - s) / shares;
    const base = box.y0 + rowH * (ri + 1) + rowGap * ri;
    let x = box.x0;
    row.forEach((g, i) => {
      const h = rowH * lift[n];
      const top = base - h + half;
      const bot = base - half;
      const w = STEMS[g] * stroke + COUNTERS[g] * c;
      const l = x + half;
      const r = x + w - half;
      mid.push((l + r) / 2);
      if (g === 'v') {
        const vx = (l + r) / 2 - w * 0.012;
        const dr = stroke * 0.86;
        dot = { x: r, y: base - h + dr * 0.92, r: dr };
        M(l, top);
        L(vx, bot);
        L(r, dot.y);
        slots.push({ id: 'record', x: dot.x, y: dot.y, w: dr * 2, h: dr * 2, r: dr });
      } else if (g === 'u') {
        const k = Math.min((r - l) / 2, Math.max(1, bot - top));
        M(l, top);
        L(l, bot - k);
        A(k, l + k, bot, 0);
        L(r - k, bot);
        A(k, r, bot - k, 0);
        L(r, top);
        shot('zoom', l, base, h, 0.6);
      } else if (g === 'o') {
        const k = Math.min((r - l) / 2, (bot - top) / 2);
        M(l, top + k);
        A(k, l + k, top);
        L(r - k, top);
        A(k, r, top + k);
        L(r, bot - k);
        A(k, r - k, bot);
        L(l + k, bot);
        A(k, l, bot - k);
        d.push('Z');
        if (oSeen++ === 0) shot('pointer', r, base, h, 0.37);
        else shot('voice', l, base, h, 0.66);
      } else {
        const mx = (l + r) / 2;
        const k = Math.min((mx - l) / 2, Math.max(1, bot - top));
        M(l, bot);
        L(l, top + k);
        A(k, l + k, top);
        L(mx - k, top);
        A(k, mx, top + k);
        L(mx, bot);
        M(mx, top + k);
        A(k, mx + k, top);
        L(r - k, top);
        A(k, r, top + k);
        L(r, bot);
        shot('cut', mx, base, h, 0.32);
        shot('export', r, base, h, 0.62);
      }
      x += w + gapShare[i] * c;
      n++;
    });
  });
  return { stroke, d: d.join(''), dot, slots, mid };
}
