// Red. Frame the shot, press record. The marquee is the app's own region picker.
import { box, disc, figures, headline, measure, pointer, ripple, rr, text, type View } from '../gfx';
import { clamp, inOut, inv, lerp, spring } from '../math';
import { INK, RED } from '../palette';
import type { Scene } from './types';

const LOOP = 11;

export function recordScene(): Scene {
  let t = 0;
  return {
    id: 'record',
    color: RED,
    tone: 'light',
    still: 5,
    enter: () => {
      t = 0;
    },
    update: (dt) => {
      t += dt;
    },
    draw(v: View) {
      const { c, W, H, u } = v;
      const l = t % LOOP;
      const lines = v.tall ? ['Press', 'record.'] : ['Press record.'];
      const size = (v.tall ? 100 : 186) * u;
      const tw = Math.max(...lines.map((s) => measure(v, s, { size, track: -0.052 })));
      const lead = size * 0.94;
      const vis = (lines.length - 1) * lead + size * 0.74;
      const cy = v.top + (H - v.top - v.bottom) / 2 - 24 * u;
      const by = cy - vis / 2 + size * 0.73;
      const px = (v.tall ? 26 : 64) * u;
      const py = (v.tall ? 34 : 52) * u;

      const drag = inOut(inv(1.05, 2.05, l));
      const gone = inOut(inv(LOOP - 0.9, LOOP - 0.25, l));
      const on = l > 1.05 && gone < 1;
      const x0 = W / 2 - tw / 2 - px;
      const y0 = cy - vis / 2 - py;
      const rw = (tw + px * 2) * drag;
      const rh = (vis + py * 2) * drag;
      const live = inv(3.1, 3.6, l);

      if (on) {
        c.save();
        c.globalAlpha = drag * (1 - gone);
        c.beginPath();
        c.rect(-W * 4, -W * 2 - H, W * 9, W * 4 + H * 3);
        c.roundRect(x0, y0, rw, rh, 10 * u);
        c.fillStyle = 'rgba(92, 0, 18, .42)';
        c.fill('evenodd');
        c.restore();
      }

      headline(v, lines, { x: W / 2, y: by, size, color: '#fff', align: 'center', t: t - 0.3, lead: 0.94 });

      if (on) {
        c.save();
        c.globalAlpha = 1 - gone;
        // A full border while framing, viewfinder corners once it is rolling.
        const full = Math.max(rw, rh) / 2;
        const arm = lerp(full, 46 * u, inOut(live));
        const ax = Math.min(arm, rw / 2);
        const ay = Math.min(arm, rh / 2);
        c.strokeStyle = '#fff';
        c.lineWidth = lerp(3, 7, inOut(live)) * u;
        c.lineCap = 'round';
        c.lineJoin = 'round';
        const k = Math.min(10 * u, ax, ay);
        for (const [sx, sy] of [[0, 0], [1, 0], [1, 1], [0, 1]]) {
          const ox = x0 + rw * sx;
          const oy = y0 + rh * sy;
          const dx = sx ? -1 : 1;
          const dy = sy ? -1 : 1;
          c.beginPath();
          c.moveTo(ox + dx * ax, oy);
          c.arcTo(ox, oy, ox, oy + dy * ay, k);
          c.lineTo(ox, oy + dy * ay);
          c.stroke();
        }
        const grip = (1 - live) * 7 * u;
        if (grip > 0.2) {
          for (const [gx, gy] of [[0, 0], [0.5, 0], [1, 0], [1, 0.5], [1, 1], [0.5, 1], [0, 1], [0, 0.5]]) {
            box(c, x0 + rw * gx - grip, y0 + rh * gy - grip, grip * 2, grip * 2, 4 * u, '#fff');
          }
        }
        // Size readout, counted from the frame itself.
        const sizeK = clamp(drag * 3) * (1 - live);
        if (sizeK > 0) {
          c.globalAlpha = sizeK * (1 - gone);
          const label = `${Math.round(1920 * drag)} × ${Math.round(1080 * drag)}`;
          const fs = (v.tall ? 15 : 21) * u;
          const lw = fs * 7.4;
          box(c, x0, y0 - fs * 2.5, lw, fs * 1.85, fs * 0.6, '#fff');
          figures(v, label, x0 + lw / 2, y0 - fs * 1.24, { size: fs, weight: 600, color: INK, align: 'center' });
        }
        c.restore();
      }

      // The recording bar.
      const pop = spring(l - 2.15, 11, 0.62) * (1 - gone);
      const s = (v.tall ? 1.02 : 1.24) * u;
      const hw = 198 * s;
      const hh = 58 * s;
      const hx = W / 2;
      const hy = y0 + vis + py * 2 + (v.tall ? 52 : 64) * u;
      if (pop > 0.01) {
        const hit = spring(l - 3.05, 24, 0.5);
        const press = l > 2.95 && l < 3.12 ? 0.06 : 0;
        c.save();
        c.translate(hx, hy);
        c.scale(pop * (1 - press), pop * (1 - press));
        box(c, -hw / 2, -hh / 2, hw, hh, hh / 2, INK);
        const rolling = l > 3.05;
        const beat = rolling ? 0.72 + 0.28 * Math.cos((l - 3.05) * Math.PI * 2) : 1;
        disc(c, -hw / 2 + 34 * s, 0, lerp(9, 10.5, hit) * s * (rolling ? beat : 1), RED);
        if (!rolling) {
          text(v, 'Record', -hw / 2 + 58 * s, 8 * s, { size: 23 * s, weight: 600, color: '#fff' });
        } else {
          const sec = Math.floor(l - 3.05);
          figures(v, `0:0${Math.min(9, sec)}`, -hw / 2 + 58 * s, 8.4 * s, { size: 24 * s, weight: 600, color: '#fff' });
          box(c, hw / 2 - 45 * s, -8.5 * s, 17 * s, 17 * s, 4 * s, '#fff');
        }
        c.restore();
      }

      // Pointer: draws the frame, then goes for the button.
      const a = inOut(inv(0.55, 1.0, l));
      const go = inOut(inv(2.3, 2.95, l));
      const off = inOut(inv(3.9, 4.8, l));
      let mx = lerp(x0 - 120 * u, x0, a);
      let my = lerp(y0 + 190 * u, y0, a);
      mx = lerp(mx + rw, hx - hw * 0.12, go);
      my = lerp(my + rh, hy + 6 * s, go);
      mx = lerp(mx, W * 0.9, off);
      my = lerp(my, H * 1.12, off);
      if (l > 0.5 && off < 1) {
        const down = (l > 1.02 && l < 2.1) || (l > 2.95 && l < 3.12) ? 1 : 0;
        ripple(c, hx - hw * 0.12, hy, l - 3.05, 130 * u, '#fff');
        pointer(c, mx, my, (v.tall ? 34 : 50) * u, { press: down, shadow: 0.22 });
      }
      rr(c, 0, 0, 0, 0, 0);
    },
  };
}
