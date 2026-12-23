// Drawing helpers shared by the scenes. Everything is drawn in the scene's own pixels, as if
// it filled the window; the camera scales it, so it is as sharp inside a letter as up close.
import { clamp, outExpo } from './math';
import { INK } from './palette';

export type Ctx = CanvasRenderingContext2D;

export interface View {
  c: Ctx;
  W: number;
  H: number;
  /** Design unit: 1 on a 1440 by 900 window, scaled to fit others. */
  u: number;
  tall: boolean;
  /** Screen pixels per scene pixel. Near 0 inside the letters, 1 when the scene is full screen. */
  lod: number;
  /** Space kept clear for the navigation, the caption and the margins. */
  top: number;
  bottom: number;
  side: number;
}

export const FONT = "'Geist Variable', ui-sans-serif, 'Segoe UI', system-ui, sans-serif";

export function rr(c: Ctx, x: number, y: number, w: number, h: number, r: number) {
  const k = Math.max(0, Math.min(r, w / 2, h / 2));
  c.beginPath();
  c.roundRect(x, y, Math.max(0, w), Math.max(0, h), k);
}
export function box(c: Ctx, x: number, y: number, w: number, h: number, r: number, fill: string) {
  rr(c, x, y, w, h, r);
  c.fillStyle = fill;
  c.fill();
}
export function disc(c: Ctx, x: number, y: number, r: number, fill: string) {
  c.beginPath();
  c.arc(x, y, Math.max(0, r), 0, 7);
  c.fillStyle = fill;
  c.fill();
}

interface Type {
  size: number;
  weight?: number;
  color?: string;
  align?: CanvasTextAlign;
  track?: number;
  base?: CanvasTextBaseline;
  mono?: boolean;
}
function setType(c: Ctx, t: Type) {
  c.font = `${t.weight ?? 600} ${t.size}px ${FONT}`;
  if ('letterSpacing' in c) c.letterSpacing = `${(t.track ?? -0.02) * t.size}px`;
  if ('fontVariantCaps' in c) c.textRendering = 'geometricPrecision';
  c.textAlign = t.align ?? 'left';
  c.textBaseline = t.base ?? 'alphabetic';
}
export function text(v: View, s: string, x: number, y: number, t: Type) {
  if (t.size * v.lod < 1.6) return;
  setType(v.c, t);
  v.c.fillStyle = t.color ?? INK;
  v.c.fillText(s, x, y);
}
export function measure(v: View, s: string, t: Type): number {
  setType(v.c, { ...t, align: 'left' });
  return v.c.measureText(s).width;
}

/** Figures that tick without shuffling sideways: every digit gets the width of a zero. */
export function figures(v: View, s: string, x: number, y: number, t: Type) {
  if (t.size * v.lod < 1.6) return;
  const c = v.c;
  setType(c, { ...t, align: 'left', track: 0 });
  c.fillStyle = t.color ?? INK;
  const zero = c.measureText('0').width * 0.93;
  const adv = [...s].map((ch) => (/\d/.test(ch) ? zero : c.measureText(ch).width * (ch === ':' ? 0.72 : 0.92)));
  const total = adv.reduce((a, b) => a + b, 0);
  let px = t.align === 'right' ? x - total : t.align === 'center' ? x - total / 2 : x;
  [...s].forEach((ch, i) => {
    const cw = c.measureText(ch).width;
    c.fillText(ch, px + (adv[i] - cw) / 2, y);
    px += adv[i];
  });
}

/** The one line each scene says. Words rise out of a mask, one after the other. */
export function headline(
  v: View,
  lines: string[],
  o: { x: number; y: number; size: number; color: string; align?: CanvasTextAlign; t: number; lead?: number },
) {
  if (o.size * v.lod < 1.6) return;
  const c = v.c;
  const type: Type = { size: o.size, weight: 600, track: -0.052 };
  setType(c, type);
  const space = c.measureText('n n').width - 2 * c.measureText('n').width;
  let i = 0;
  lines.forEach((line, li) => {
    const words = line.split(' ');
    const widths = words.map((w) => c.measureText(w).width);
    const total = widths.reduce((a, b) => a + b, 0) + space * (words.length - 1);
    let x = o.align === 'center' ? o.x - total / 2 : o.x;
    const y = o.y + li * o.size * (o.lead ?? 0.98);
    c.save();
    c.beginPath();
    c.rect(x - o.size, y - o.size * 0.86, total + o.size * 2, o.size * 1.12);
    c.clip();
    c.fillStyle = o.color;
    c.textAlign = 'left';
    c.textBaseline = 'alphabetic';
    words.forEach((w, wi) => {
      const k = outExpo(clamp((o.t - i * 0.07) / 0.95));
      if (k > 0) c.fillText(w, x, y + (1 - k) * o.size * 1.15);
      x += widths[wi] + space;
      i++;
    });
    c.restore();
  });
}

const ARROW = typeof Path2D === 'undefined' ? null : new Path2D('M0 0 L0 17.2 L4.3 13.3 L7.1 19.7 L10.4 18.3 L7.6 12 L13.3 12 Z');

/** Vuoom's redrawn pointer. `press` shrinks it a touch, as it does on a click. */
export function pointer(
  c: Ctx,
  x: number,
  y: number,
  size: number,
  o: { press?: number; fill?: string; edge?: string; shadow?: number; rot?: number } = {},
) {
  if (!ARROW) return;
  const k = (size / 20) * (1 - 0.14 * (o.press ?? 0));
  c.save();
  c.translate(x, y);
  if (o.rot) c.rotate(o.rot);
  c.scale(k, k);
  c.lineJoin = 'round';
  if (o.shadow) {
    c.save();
    c.translate(1.6, 2.6);
    c.globalAlpha = o.shadow;
    c.fillStyle = '#000';
    c.strokeStyle = '#000';
    c.lineWidth = 2.4;
    c.fill(ARROW);
    c.stroke(ARROW);
    c.restore();
  }
  c.strokeStyle = o.edge ?? '#fff';
  c.lineWidth = 2.6;
  c.stroke(ARROW);
  c.fillStyle = o.fill ?? INK;
  c.fill(ARROW);
  c.restore();
}

/** The ring that leaves a click. */
export function ripple(c: Ctx, x: number, y: number, t: number, r: number, color: string) {
  if (t <= 0 || t > 0.7) return;
  const k = outExpo(t / 0.7);
  c.save();
  c.globalAlpha = (1 - k) * 0.9;
  c.strokeStyle = color;
  c.lineWidth = r * 0.16 * (1 - k * 0.6);
  c.beginPath();
  c.arc(x, y, r * (0.2 + k * 0.8), 0, 7);
  c.stroke();
  c.restore();
}

export function lines(c: Ctx, pts: readonly (readonly [number, number])[]) {
  c.beginPath();
  pts.forEach(([x, y], i) => (i ? c.lineTo(x, y) : c.moveTo(x, y)));
}
/** A soft curve through points, for ribbons and charts. */
export function curve(c: Ctx, pts: readonly (readonly [number, number])[]) {
  c.beginPath();
  if (!pts.length) return;
  c.moveTo(pts[0][0], pts[0][1]);
  for (let i = 1; i < pts.length - 1; i++) {
    const mx = (pts[i][0] + pts[i + 1][0]) / 2;
    const my = (pts[i][1] + pts[i + 1][1]) / 2;
    c.quadraticCurveTo(pts[i][0], pts[i][1], mx, my);
  }
  const e = pts[pts.length - 1];
  c.lineTo(e[0], e[1]);
}

const shades = new Map<string, HTMLCanvasElement>();
/**
 * A soft shadow under a rounded box. Live canvas shadows are re-blurred every frame, which is
 * what drops frames mid-flight, so each shape is blurred once, small, and stretched from there.
 */
export function shade(c: Ctx, x: number, y: number, w: number, h: number, blur: number, rgb: string, alpha: number) {
  const ratio = Math.round((h / w) * 50) / 50;
  const soft = Math.round((blur / w) * 200) / 200;
  const key = `${ratio}|${soft}|${rgb}`;
  const bw = 260;
  const pad = Math.ceil(bw * soft * 1.6);
  let s = shades.get(key);
  if (!s) {
    s = document.createElement('canvas');
    s.width = bw + pad * 2;
    s.height = Math.round(bw * ratio) + pad * 2;
    const g = s.getContext('2d');
    if (!g) return;
    g.shadowColor = `rgb(${rgb})`;
    g.shadowBlur = bw * soft;
    g.shadowOffsetX = 2000;
    g.fillStyle = '#000';
    g.beginPath();
    g.roundRect(pad - 2000, pad, bw, bw * ratio, 6);
    g.fill();
    if (shades.size > 24) shades.clear();
    shades.set(key, s);
  }
  const k = w / bw;
  c.save();
  c.globalAlpha *= alpha;
  c.drawImage(s, x - pad * k, y - pad * k * (h / w / ratio), s.width * k, s.height * k * (h / w / ratio));
  c.restore();
}
