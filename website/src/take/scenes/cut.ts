// Yellow. The dull parts leave: one is cut and falls away, one is squeezed to 8x.
import { box, figures, headline, rr, text, type View } from '../gfx';
import { clamp, inOut, inv, lerp, spring } from '../math';
import { INK, RED, YELLOW } from '../palette';
import type { Scene } from './types';

const LOOP = 10.5;

export function cutScene(): Scene {
  let t = 0;
  return {
    id: 'cut',
    color: YELLOW,
    tone: 'dark',
    still: 6,
    enter: () => {
      t = 0;
    },
    update: (dt) => {
      t += dt;
    },
    draw(v: View) {
      const { c, W, H, u } = v;
      const l = t % LOOP;
      const size = (v.tall ? 72 : 122) * u;
      headline(v, v.tall ? ['Cut the', 'boring bits.'] : ['Cut the boring bits.'], {
        x: v.side,
        y: v.top + size * 0.8,
        size,
        color: INK,
        t: t - 0.35,
      });

      const s = (v.tall ? 0.6 : 1) * u;
      const headH = v.tall ? size * 1.86 : size;
      const area0 = v.top + headH;
      const cy = (area0 + H - v.bottom) / 2 + (v.tall ? 0 : 6 * u);
      const h = Math.min((v.tall ? 420 : 390) * s, (H - v.bottom - area0) * 0.7);
      const gap = 12 * s;
      const rad = 40 * s;

      const snip = l > 1.9;
      const close = spring(l - 2.25, 11, 0.74);
      const squeeze = spring(l - 4.1, 9, 0.7);
      const w = [400, 330 * (1 - close), 350, lerp(430, 128, squeeze), 360].map((n) => n * s);
      const g1 = gap * (1 - clamp(close));
      const total = w.reduce((a, b) => a + b, 0) + gap * 3 + g1;
      const arrive = 1 - spring(l - 0.15, 6.5, 0.9);
      const leave = inOut(inv(LOOP - 0.75, LOOP, l));
      let x = (W - total) / 2 + arrive * W * 1.3 - leave * W * 1.35;
      const xs = w.map((ww, i) => {
        const at = x;
        x += ww + (i === 0 ? gap : i === 1 ? g1 : gap);
        return at;
      });

      const type = { size: 66 * s, weight: 600, track: -0.045, align: 'center' as const };
      const clip = (i: number, label: string) => {
        box(c, xs[i], cy - h / 2, w[i], h, rad, INK);
        text(v, label, xs[i] + w[i] / 2, cy + 23 * s, { ...type, color: '#fff' });
      };
      clip(0, 'Open it');
      clip(2, 'Click');
      clip(4, 'Done');

      // Dead air, squeezed. Chevrons stream through it while it shrinks.
      {
        const bx = xs[3];
        const bw = w[3];
        box(c, bx, cy - h / 2, bw, h, rad, '#fff');
        c.save();
        rr(c, bx, cy - h / 2, bw, h, rad);
        c.clip();
        const wait = 1 - clamp((l - 3.95) * 6);
        c.globalAlpha = wait;
        text(v, 'Loading…', bx + bw / 2, cy + 23 * s, { ...type, color: INK });
        const fast = clamp((l - 3.95) * 5);
        c.globalAlpha = fast * (1 - clamp((l - 4.75) * 5));
        c.strokeStyle = YELLOW;
        c.lineWidth = 16 * s;
        c.lineCap = c.lineJoin = 'round';
        const run = ((l - 3.95) * 900 * s) % (70 * s);
        for (let k = -2; k < 9; k++) {
          const px = bx + k * 70 * s + run;
          c.beginPath();
          c.moveTo(px, cy - 44 * s);
          c.lineTo(px + 36 * s, cy);
          c.lineTo(px, cy + 44 * s);
          c.stroke();
        }
        c.globalAlpha = clamp((l - 4.7) * 5);
        text(v, '8×', bx + bw / 2, cy + 23 * s, { ...type, color: INK });
        c.restore();
      }

      // The cut piece: scored, loosened, dropped.
      const fall = Math.max(0, l - 2.05);
      if (fall < 1.5) {
        const bw = 330 * s;
        const bx = snip ? xs[0] + w[0] + gap : xs[1];
        c.save();
        c.translate(bx + bw / 2, cy + (fall * fall * 2100 - fall * 240) * s);
        c.rotate(fall * 0.42);
        box(c, -bw / 2, -h / 2, bw, h, rad, '#fff');
        text(v, 'Um, so…', 0, 20 * s, { ...type, color: INK });
        c.restore();
      }
      const blade = inOut(inv(1.45, 1.75, l)) * (1 - inOut(inv(2.05, 2.3, l)));
      if (blade > 0.03) {
        const bh = (h + 70 * s) * blade;
        for (const bx of [xs[0] + w[0] + gap / 2, xs[0] + w[0] + gap * 1.5 + 330 * s]) {
          box(c, bx - 4 * s, cy - (h + 70 * s) / 2, 8 * s, bh, 4 * s, RED);
        }
      }

      // A clean run through what is left.
      const run = inv(5.7, 8.7, l);
      if (run > 0 && run < 1) {
        const px = lerp(xs[0], xs[4] + w[4], run);
        const hh = h / 2 + 34 * s;
        c.globalAlpha = clamp(run * 24) * clamp((1 - run) * 24);
        box(c, px - 4 * s, cy - hh, 8 * s, hh * 2, 4 * s, RED);
        c.beginPath();
        c.arc(px, cy - hh, 16 * s, 0, 7);
        c.fillStyle = RED;
        c.fill();
        c.globalAlpha = 1;
      }

      // Running time, and it only goes down.
      const left = 102 - 38 * clamp(close) - 40 * clamp(squeeze);
      const sec = Math.round(leave > 0.5 ? 102 : left);
      const label = `${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, '0')}`;
      const shown = clamp((t - 0.7) * 3);
      c.globalAlpha = shown;
      figures(v, label, v.tall ? v.side : W - v.side, v.tall ? H - v.bottom - 8 * u : v.top + size * 0.8, {
        size: v.tall ? 64 * u : size,
        weight: 600,
        align: v.tall ? 'left' : 'right',
        color: INK,
      });
      c.globalAlpha = 1;
    },
  };
}
