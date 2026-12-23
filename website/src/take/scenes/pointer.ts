// Charcoal. The raw hand is a trail of nervous dots; what Vuoom draws is the ribbon.
// Move your own pointer and it draws yours.
import { curve, disc, FONT, headline, pointer, type View } from '../gfx';
import { hash, noise, outExpo, clamp } from '../math';
import { COAL, RED } from '../palette';
import type { Input, Scene } from './types';

interface P {
  x: number;
  y: number;
  t: number;
}
const TAIL = 2.3;

export function pointerScene(): Scene {
  let t = 0;
  let sx = NaN;
  let sy = 0;
  let vx = 0;
  let vy = 0;
  let trail: P[] = [];
  let raw: P[] = [];
  let auto = 1;

  const path = (v: View, k: number): [number, number] => {
    const { W, H } = v;
    const mid = v.top + (H - v.top - v.bottom) * 0.5;
    return [
      W * 0.5 + W * (v.tall ? 0.34 : 0.4) * Math.sin(k * 0.74 - 1.5),
      mid + (H - v.top - v.bottom) * 0.42 * Math.sin(k * 1.83 + 0.4),
    ];
  };
  const advance = (dt: number, v: View, input: Input | null) => {
    t += dt;
    const { u } = v;
    const user = input && input.idle < 1.6;
    auto += ((user ? 0 : 1) - auto) * (1 - Math.exp(-dt * 5));
    const [ax, ay] = path(v, t);
    const tx = input ? ax * auto + input.x * (1 - auto) : ax;
    const ty = input ? ay * auto + input.y * (1 - auto) : ay;
    if (Number.isNaN(sx)) {
      sx = tx;
      sy = ty;
    }
    const j = (v.tall ? 17 : 32) * u;
    const rx = tx + (noise(t * 11, 1) - 0.5) * 2 * j;
    const ry = ty + (noise(t * 11, 2) - 0.5) * 2 * j;
    const w = 8.5;
    const f = Math.exp(-w * dt);
    const nx = (vx + w * (sx - tx)) * dt;
    const ny = (vy + w * (sy - ty)) * dt;
    const ox = sx;
    const oy = sy;
    sx = tx + (sx - tx + nx) * f;
    sy = ty + (sy - ty + ny) * f;
    vx = (vx - w * nx) * f;
    vy = (vy - w * ny) * f;
    if (!trail.length || Math.hypot(sx - ox, sy - oy) > 0.05 * u) trail.push({ x: sx, y: sy, t });
    const e = raw[raw.length - 1];
    if (!e || Math.hypot(e.x - rx, e.y - ry) > (v.tall ? 9 : 15) * u) raw.push({ x: rx, y: ry, t });
    while (trail.length && t - trail[0].t > TAIL) trail.shift();
    while (raw.length && t - raw[0].t > TAIL * 0.92) raw.shift();
  };

  return {
    id: 'pointer',
    color: COAL,
    tone: 'light',
    still: 4,
    enter() {
      t = 0;
      sx = NaN;
      vx = vy = 0;
      trail = [];
      raw = [];
      auto = 1;
    },
    update(dt, v, input) {
      // Short steps keep the ribbon round when a frame runs long.
      const n = Math.max(1, Math.ceil(dt / 0.012));
      for (let i = 0; i < n; i++) advance(dt / n, v, input);
    },
    draw(v: View) {
      const { c, H, u } = v;
      if (Number.isNaN(sx)) return;
      const size = (v.tall ? 92 : 178) * u;
      const lead = v.tall ? 0.92 : 0.94;
      const shaky = v.tall ? ['Shaky', 'hand.'] : ['Shaky hand.'];
      const calm = v.tall ? ['Smooth', 'pointer.'] : ['Smooth pointer.'];
      const n = shaky.length + calm.length;
      const mid = v.top + (H - v.top - v.bottom) / 2;
      const y0 = mid - ((n - 1) * size * lead + size * 0.72) / 2 + size * 0.72;

      for (const p of raw) {
        const age = (t - p.t) / TAIL;
        c.globalAlpha = clamp((1 - age) * 1.6);
        disc(c, p.x, p.y, (v.tall ? 2 : 3.6) * u, '#a6a6b8');
      }
      c.globalAlpha = 1;

      const ribbon = (from: number) => {
        const pts = trail.filter((p) => t - p.t < TAIL * from).map((p) => [p.x, p.y] as const);
        if (pts.length < 3) return;
        curve(c, pts);
        c.strokeStyle = RED;
        c.lineWidth = (v.tall ? 15 : 28) * u;
        c.lineCap = c.lineJoin = 'round';
        c.stroke();
      };
      ribbon(1);

      // The first line cannot keep still.
      if (size * v.lod > 1.6) {
        c.font = `600 ${size}px ${FONT}`;
        if ('letterSpacing' in c) c.letterSpacing = '0px';
        c.textAlign = 'left';
        c.textBaseline = 'alphabetic';
        c.fillStyle = '#808090';
        const beat = Math.floor(t * 15);
        shaky.forEach((line, li) => {
          let x = v.side;
          [...line].forEach((ch, i) => {
            const s = i + li * 20;
            const k = outExpo(clamp((t - 0.35 - s * 0.025) / 0.8));
            const a = 5.5 * u * (size / (178 * u));
            c.save();
            c.globalAlpha = k;
            c.translate(x + (hash(s + beat * 7) - 0.5) * a, y0 + li * size * lead + (hash(s + beat * 13) - 0.5) * a);
            c.rotate((hash(s + beat * 3) - 0.5) * 0.045);
            c.fillText(ch, 0, 0);
            c.restore();
            x += c.measureText(ch).width - size * 0.05;
          });
        });
      }
      headline(v, calm, {
        x: v.side,
        y: y0 + shaky.length * size * lead,
        size,
        color: '#fff',
        t: t - 0.55,
        lead,
      });

      ribbon(0.42);
      const still = Math.hypot(vx, vy) / (900 * u);
      pointer(c, sx, sy, (v.tall ? 58 : 104) * u, {
        fill: '#fff',
        edge: COAL,
        shadow: 0.3,
        rot: clamp(vx / (6000 * u), -0.16, 0.16) * clamp(still),
      });
    },
  };
}
