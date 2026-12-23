// Coral. Every file has to duck under the bar.
import { box, figures, headline, text, type View } from '../gfx';
import { clamp, inOut, inv, knock, lerp, spring } from '../math';
import { CORAL, INK, PAPER } from '../palette';
import type { Scene } from './types';

const P = 3.7;
const FILES = [
  { name: 'GIF', fill: PAPER, ink: INK, from: 38.2, to: 8.4 },
  { name: 'WebP', fill: INK, ink: '#fff', from: 26.7, to: 6.1 },
];

export function exportScene(): Scene {
  let t = 0;
  return {
    id: 'export',
    color: CORAL,
    tone: 'dark',
    still: 1.9,
    enter: () => {
      t = 0;
    },
    update: (dt) => {
      t += dt;
    },
    draw(v: View) {
      const { c, W, H, u } = v;
      const size = (v.tall ? 72 : 122) * u;
      headline(v, ['Ducks under', '10 MB.'], {
        x: v.side,
        y: v.top + size * 0.8,
        size: v.tall ? 62 * u : size,
        color: INK,
        t: t - 0.35,
      });

      const s = (v.tall ? 0.74 : 1) * u;
      const floor = H - v.bottom - (v.tall ? 34 : 26) * u;
      const clear = (v.tall ? 170 : 212) * s;
      const barH = 92 * s;
      const barX = W * (v.tall ? 0.56 : 0.47);
      const barY = floor - clear - barH;
      const tt = t - 0.55;
      const i0 = Math.floor(tt / P);

      // Ground line.
      box(c, -W * 4, floor, W * 9, 5 * s, 0, INK);

      // Two files can share the stage: one leaving, one arriving.
      for (let i = i0 - 1; i <= i0; i++) {
        if (i < 0) continue;
        const l = tt - i * P;
        const f = FILES[i % FILES.length];
        const big = (v.tall ? 268 : 372) * s;
        const stop = barX - big / 2 + 14 * s;
        const enter = spring(l, 5.6, 0.86);
        const squash = spring(l - 1.12, 13, 0.62);
        const dash = inOut(inv(1.55, 2.35, l));
        const pop = spring(l - 2.3, 12, 0.5);
        const exit = inOut(inv(3.35, 4.3, l)) ** 1.3;
        const out = v.tall ? W - 84 * u : W * 0.8;
        const x = lerp(lerp(-big, stop, enter), out, dash) + exit * (W - out + big);
        const small = (v.tall ? 150 : 192) * s;
        const hh = lerp(lerp(big, (v.tall ? 122 : 150) * s, squash), small, clamp(pop, 0, 1.4));
        const ww = lerp(lerp(big, (v.tall ? 300 : 428) * s, squash), small, clamp(pop, 0, 1.4));
        const lean = (1 - clamp(enter)) * 0.0 + knock(l - 0.78, 15, 0.3) * 0.05;
        c.save();
        c.translate(x, floor);
        c.transform(1, 0, lean, 1, 0, 0);
        const r = Math.min(hh, ww) * 0.2;
        box(c, -ww / 2, -hh, ww, hh, r, f.fill);
        const fs = Math.min(hh * 0.46, ww * 0.29);
        const tall = Math.max(clamp((hh - 150 * s) / (100 * s)) * (1 - clamp(dash * 4)), clamp((l - 2.4) * 6));
        text(v, f.name, 0, -hh / 2 + fs * lerp(0.35, 0.2, tall), {
          size: fs,
          weight: 650,
          align: 'center',
          color: f.ink,
          track: -0.05,
        });
        const mb = lerp(f.from, f.to, clamp(squash));
        if (tall > 0.02) {
          c.globalAlpha = tall;
          figures(v, `${mb.toFixed(1)} MB`, 0, -hh / 2 + fs * 0.86, {
            size: Math.max(26 * s, 34 * s * (hh / big)),
            weight: 550,
            align: 'center',
            color: f.ink,
          });
          c.globalAlpha = 1;
        }
        c.restore();
      }

      // The barrier reaches in from the right edge and rocks when it is bumped.
      const l = tt - i0 * P;
      const rock = (tt > 0 ? knock(l - 0.78, 10, 0.15) : 0) * 0.03;
      const drop = 1 - spring(t - 0.25, 7, 0.6);
      const pivot = W + 90 * s;
      c.save();
      c.translate(pivot, barY + barH / 2);
      c.rotate(rock + drop * 1.1);
      box(c, barX - pivot, -barH / 2, pivot - barX + W * 4, barH, barH / 2, INK);
      text(v, 'Max 10 MB', barX - pivot + barH * 0.52, barH * 0.17, {
        size: Math.min(48 * s, (W - barX - barH * 0.7) / 4.7),
        weight: 600,
        color: '#fff',
        track: -0.04,
      });
      c.restore();
    },
  };
}
