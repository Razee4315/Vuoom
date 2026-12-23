// Blue. The whole product in one gesture: click, and the camera goes there.
// It plays by itself, and it is live: click anywhere in the window to aim it.
import { box, curve, disc, headline, lines, pointer, ripple, rr, shade, text, type View } from '../gfx';
import { clamp, inOut, inv, lerp } from '../math';
import { BLUE, CORAL, INK, MINT, RED, YELLOW } from '../palette';
import type { Input, Scene } from './types';

const UW = 960;
const UH = 600;
const PUB = { x: 874, y: 47 };
const PEAK = { x: 567, y: 352 };
const LOOP = 9.6;

interface S {
  p: number;
  v: number;
}
/** Critically damped spring, stepped exactly, so it is stable at any frame rate. */
function step(s: S, target: number, w: number, dt: number) {
  const d = s.p - target;
  const n = (s.v + w * d) * dt;
  const e = Math.exp(-w * dt);
  s.p = target + (d + n) * e;
  s.v = (s.v - w * n) * e;
}

const REVENUE = [0.2, 0.26, 0.22, 0.34, 0.42, 0.38, 0.5, 0.47, 0.62, 0.74, 0.7, 0.86];
const LAST = [0.3, 0.28, 0.33, 0.31, 0.36, 0.33, 0.4, 0.38, 0.43, 0.41, 0.46, 0.44];

export function zoomScene(): Scene {
  let t = 0;
  const z: S = { p: 1, v: 0 };
  const fx: S = { p: UW / 2, v: 0 };
  const fy: S = { p: UH / 2, v: 0 };
  const mx: S = { p: 620, v: 0 };
  const my: S = { p: 470, v: 0 };
  let clicks: { x: number; y: number; t: number }[] = [];
  let aim: { x: number; y: number; until: number } | null = null;
  let published = -1;
  let tip = -1;

  const frame = (v: View) => {
    const { W, H, u } = v;
    const head = v.tall ? 156 * u : 128 * u;
    const y = v.top + head;
    const h0 = H - v.bottom - y;
    const w = v.tall ? W - v.side * 2 : Math.min(W - v.side * 2, h0 * 1.6);
    const h = v.tall ? Math.min(h0 - 8 * u, w * 1.16) : w / 1.6;
    return { x: (W - w) / 2, y, w, h, k: Math.max(w / UW, h / UH) };
  };
  const view = (v: View) => {
    const f = frame(v);
    const k = f.k * z.p;
    const hw = f.w / 2 / k;
    const hh = f.h / 2 / k;
    return { ...f, k, cx: clamp(fx.p, hw, UW - hw), cy: clamp(fy.p, hh, UH - hh) };
  };
  const tap = (x: number, y: number) => {
    clicks.push({ x, y, t });
    if (clicks.length > 4) clicks.shift();
  };

  return {
    id: 'zoom',
    color: BLUE,
    tone: 'light',
    still: 5.2,
    enter() {
      t = 0;
      Object.assign(z, { p: 1, v: 0 });
      Object.assign(fx, { p: UW / 2, v: 0 });
      Object.assign(fy, { p: UH / 2, v: 0 });
      Object.assign(mx, { p: 560, v: 0 });
      Object.assign(my, { p: 520, v: 0 });
      clicks = [];
      aim = null;
      published = tip = -1;
    },
    update(dt: number, v: View, input: Input | null) {
      const was = t;
      t += dt;
      if (aim && t > aim.until) {
        // Hand back to the demo from the top.
        aim = null;
        t = LOOP - 1.4;
        published = tip = -1;
        clicks = [];
      }
      const hit = (at: number) => was < at && t >= at;
      if (!aim) {
        if (hit(1.85)) {
          tap(PUB.x + 24, PUB.y + 7);
          published = t;
        }
        if (hit(4.75)) {
          tap(PEAK.x, PEAK.y);
          tip = t;
        }
        if (t > LOOP) {
          t = 0.5;
          clicks = [];
          published = tip = -1;
        }
        const zoomed = t > 1.95 && t < 7.4;
        step(z, zoomed ? 2.55 : 1, 5.4, dt);
        step(fx, t < 4.75 ? PUB.x : PEAK.x, 5, dt);
        step(fy, t < 4.75 ? PUB.y : PEAK.y, 5, dt);
        const target = t < 0.9 ? [560, 520] : t < 3.6 ? [PUB.x + 24, PUB.y + 7] : t < 7.6 ? [PEAK.x + 2, PEAK.y + 2] : [560, 520];
        step(mx, target[0], 7.5, dt);
        step(my, target[1], 7.5, dt);
      } else {
        step(z, t < aim.until - 1.1 ? 2.7 : 1, 6.2, dt);
        step(fx, aim.x, 6.2, dt);
        step(fy, aim.y, 6.2, dt);
        if (input && input.idle < 2) {
          const f = view(v);
          step(mx, (input.x - f.x - f.w / 2) / f.k + f.cx, 26, dt);
          step(my, (input.y - f.y - f.h / 2) / f.k + f.cy, 26, dt);
        }
      }
    },
    click(x, y, v) {
      const f = view(v);
      if (x < f.x || x > f.x + f.w || y < f.y || y > f.y + f.h) return false;
      const ux = (x - f.x - f.w / 2) / f.k + f.cx;
      const uy = (y - f.y - f.h / 2) / f.k + f.cy;
      aim = { x: ux, y: uy, until: t + 3.6 };
      tap(ux, uy);
      if (Math.abs(ux - PUB.x) < 70 && Math.abs(uy - PUB.y) < 26) published = t;
      return true;
    },
    draw(v: View) {
      const { c, W, u } = v;
      const f = view(v);
      const size = (v.tall ? 74 : 104) * u;
      headline(v, v.tall ? ['Click.', 'It zooms.'] : ['Click. It zooms.'], {
        x: v.tall ? v.side : W / 2,
        y: v.top + size * (v.tall ? 0.74 : 0.86),
        size,
        color: '#fff',
        align: v.tall ? 'left' : 'center',
        t: t - 0.35,
      });

      shade(c, f.x, f.y + 26 * u, f.w, f.h, 70 * u, '0, 24, 84', 0.42);

      c.save();
      rr(c, f.x, f.y, f.w, f.h, 22 * u);
      c.fillStyle = '#fff';
      c.fill();
      c.clip();
      c.translate(f.x + f.w / 2, f.y + f.h / 2);
      c.scale(f.k, f.k);
      c.translate(-f.cx, -f.cy);
      app({ ...v, lod: v.lod * f.k }, t, published, tip);
      for (const k of clicks) ripple(c, k.x, k.y, t - k.t, 46, RED);
      const last = clicks[clicks.length - 1];
      const press = last ? 1 - clamp((t - last.t) / 0.16) : 0;
      pointer(c, mx.p, my.p, v.tall ? 34 : 30, { press, shadow: 0.2 });
      c.restore();
    },
  };
}

/** A small shop dashboard. Quiet on purpose: it is the thing being filmed. */
function app(v: View, t: number, published: number, tip: number) {
  const { c } = v;
  const grey = '#8b8f99';
  const line = '#eceef2';
  c.fillStyle = '#fff';
  c.fillRect(0, 0, UW, UH);
  c.fillStyle = '#f7f8fa';
  c.fillRect(0, 0, 188, UH);
  box(c, 24, 26, 22, 22, 7, BLUE);
  text(v, 'Harbour', 56, 43, { size: 17, weight: 650 });
  ['Overview', 'Orders', 'Products', 'Customers', 'Settings'].forEach((s, i) => {
    const y = 92 + i * 40;
    if (!i) box(c, 14, y - 21, 160, 34, 9, '#e9ecf2');
    box(c, 28, y - 11, 13, 13, 4, i ? '#cfd3db' : INK);
    text(v, s, 52, y + 1, { size: 14, weight: i ? 500 : 600, color: i ? '#6d717b' : INK });
  });

  text(v, 'Overview', 222, 58, { size: 27, weight: 650 });
  const done = published >= 0 && t >= published;
  const k = done ? inOut(inv(published + 0.05, published + 0.4, t)) : 0;
  const bw = lerp(108, 128, k);
  const cx = PUB.x + (108 - bw) / 2;
  box(c, cx - bw / 2, PUB.y - 20, bw, 40, 11, k > 0.5 ? '#15a566' : BLUE);
  if (k > 0.5) {
    c.strokeStyle = '#fff';
    c.lineWidth = 2.6;
    c.lineCap = c.lineJoin = 'round';
    lines(c, [[cx - 48, PUB.y], [cx - 44, PUB.y + 4.5], [cx - 36, PUB.y - 5]]);
    c.stroke();
    text(v, 'Published', cx + 10, PUB.y + 5.2, { size: 15, weight: 600, color: '#fff', align: 'center' });
  } else {
    text(v, 'Publish', cx, PUB.y + 5.2, { size: 15, weight: 600, color: '#fff', align: 'center' });
  }

  const stats: [string, string, string, string][] = [
    ['Revenue', '$48,290', '+12%', BLUE],
    ['Orders', '1,204', '+8%', '#15a566'],
    ['Returning', '63%', '+5%', CORAL],
  ];
  stats.forEach(([a, b, d, col], i) => {
    const x = 222 + i * 240;
    text(v, a, x, 116, { size: 13, weight: 500, color: grey });
    text(v, b, x, 150, { size: 30, weight: 650 });
    box(c, x + 128, 128, 48, 22, 11, '#eef7f1');
    text(v, d, x + 152, 143.5, { size: 12.5, weight: 600, color: '#15875a', align: 'center' });
    disc(c, x + 72, 111.6, 3.4, col);
  });

  c.strokeStyle = line;
  c.lineWidth = 1.5;
  rr(c, 222, 186, 440, 380, 16);
  c.stroke();
  rr(c, 682, 186, 246, 380, 16);
  c.stroke();
  text(v, 'This month', 246, 222, { size: 15, weight: 600 });
  const X = (i: number) => 246 + (i / 11) * 392;
  const Y = (n: number) => 520 - n * 232;
  c.lineWidth = 1;
  for (let i = 0; i < 4; i++) {
    lines(c, [[246, 288 + i * 77], [638, 288 + i * 77]]);
    c.stroke();
  }
  const pts = REVENUE.map((n, i) => [X(i), Y(n)] as const);
  curve(c, LAST.map((n, i) => [X(i), Y(n)] as const));
  c.strokeStyle = '#d4d8e0';
  c.lineWidth = 2.5;
  c.lineCap = c.lineJoin = 'round';
  c.stroke();
  curve(c, pts);
  c.strokeStyle = BLUE;
  c.lineWidth = 4;
  c.stroke();
  c.lineTo(638, 520);
  c.lineTo(246, 520);
  c.closePath();
  const g = c.createLinearGradient(0, 300, 0, 520);
  g.addColorStop(0, 'rgba(26,111,240,.2)');
  g.addColorStop(1, 'rgba(26,111,240,0)');
  c.fillStyle = g;
  c.fill();
  disc(c, PEAK.x, PEAK.y, 8, BLUE);
  disc(c, PEAK.x, PEAK.y, 4, '#fff');
  if (tip >= 0) {
    const p = clamp((t - tip) / 0.35);
    const e = inOut(p);
    c.save();
    c.globalAlpha = e;
    c.translate(PEAK.x, PEAK.y - 8 - 8 * e);
    box(c, -62, -52, 124, 44, 12, INK);
    text(v, '$2,140', -48, -24, { size: 17, weight: 650, color: '#fff' });
    text(v, 'today', 14, -24.4, { size: 13, weight: 500, color: '#a9adb8' });
    c.restore();
  }

  text(v, 'Top products', 706, 222, { size: 15, weight: 600 });
  const rows: [string, number, string][] = [
    ['Canvas tote', 0.94, YELLOW],
    ['Rain shell', 0.78, BLUE],
    ['Trail cap', 0.6, CORAL],
    ['Wool socks', 0.44, MINT],
    ['Day pack', 0.32, RED],
  ];
  rows.forEach(([s, n, col], i) => {
    const y = 258 + i * 60;
    box(c, 706, y, 36, 36, 10, `${col}38`);
    box(c, 717, y + 11, 14, 14, 5, col);
    text(v, s, 754, y + 14, { size: 13.5, weight: 550 });
    box(c, 754, y + 24, 150, 6, 3, line);
    box(c, 754, y + 24, 150 * n, 6, 3, col);
  });
}
