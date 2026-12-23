// Mint. The hiss is wiped away, then the words arrive as captions.
import { box, disc, headline, measure, rr, text, type View } from '../gfx';
import { clamp, hash, inOut, inv, lerp, noise, spring } from '../math';
import { INK, MINT, RED } from '../palette';
import type { Scene } from './types';

const LOOP = 11.5;
const SAY = ['Nothing', 'you', 'say', 'gets', 'uploaded.'];
const LEN = SAY.map((w) => w.length + 1.6);
const SUM = LEN.reduce((a, b) => a + b, 0);
const SPAN = LEN.map((l, i) => {
  const from = LEN.slice(0, i).reduce((a, b) => a + b, 0) / SUM;
  return [0.05 + from * 0.92, 0.05 + (from + (l - 1.5) / SUM) * 0.92] as const;
});

export function voiceScene(): Scene {
  let t = 0;
  return {
    id: 'voice',
    color: MINT,
    tone: 'dark',
    still: 7,
    enter: () => {
      t = 0;
    },
    update: (dt) => {
      t += dt;
    },
    draw(v: View) {
      const { c, W, H, u } = v;
      const l = t % LOOP;
      const size = (v.tall ? 66 : 122) * u;
      headline(v, v.tall ? ['Hiss out.', 'Captions in.'] : ['Hiss out. Captions in.'], {
        x: v.side,
        y: v.top + size * 0.8,
        size,
        color: INK,
        t: t - 0.35,
      });

      const pitch = (v.tall ? 9.5 : 20) * u;
      const bw = pitch * 0.5;
      const n = Math.floor(W / pitch);
      const headH = v.tall ? size * 1.9 : size;
      const pillH = (v.tall ? 58 : 84) * u;
      const y0 = v.top + headH;
      const y1 = H - v.bottom - pillH;
      const cy = (y0 + y1) / 2;
      const amp = Math.min((y1 - y0) * 0.42, 190 * u);

      const wipe = inOut(inv(1.9, 3.5, l));
      const back = inv(LOOP - 0.8, LOOP - 0.1, l);
      const play = inv(4.3, 8.9, l);
      const wx = wipe * (W + 60 * u) - 30 * u;
      const px = play * W;
      const beat = Math.floor(t * 22);

      for (let i = 0; i < n; i++) {
        const x = (i + 0.5) * (W / n);
        const f = x / W;
        const born = spring(t - 0.25 - Math.abs(f - 0.5) * 0.7, 10, 0.7);
        let e = 0;
        for (const [a, b] of SPAN) {
          if (f > a && f < b) {
            const k = (f - a) / (b - a);
            e = Math.sin(Math.PI * k) ** 0.55 * (0.3 + 0.7 * hash(i * 3.1));
          }
        }
        const near = play > 0 && play < 1 ? Math.exp(-(((x - px) / (46 * u)) ** 2)) : 0;
        const voice = e * amp * (0.92 + near * 0.3);
        const dirty = wipe >= 1 ? back : clamp((x - wx) / (90 * u) + 0.5);
        const hiss = dirty * (0.25 + 0.75 * hash(i * 7.7 + beat)) * amp * (0.24 + 0.16 * noise(t * 1.4 + i * 0.13));
        const hb = Math.max(bw / 2, voice) * born;
        const hn = (Math.max(bw / 2, voice) + hiss) * born;
        if (hiss > 0.6 * u) box(c, x - bw / 2, cy - hn, bw, hn * 2, bw / 2, '#fff');
        box(c, x - bw / 2, cy - hb, bw, hb * 2, bw / 2, near > 0.45 && e > 0 ? RED : INK);
      }

      // The wipe, then the same line comes back as the playhead.
      const bar = (x: number, a: number) => {
        c.save();
        c.globalAlpha = a;
        const hh = amp + 34 * u;
        box(c, x - 2.5 * u, cy - hh, 5 * u, hh * 2, 3 * u, RED);
        disc(c, x, cy - hh, 13 * u, RED);
        c.restore();
      };
      if (wipe > 0 && wipe < 1) bar(wx, clamp(wipe * 12) * clamp((1 - wipe) * 12));
      if (play > 0 && play < 1) bar(px, clamp(play * 20) * clamp((1 - play) * 20));

      // Caption pill.
      const pop = spring(l - 3.75, 10, 0.68) * (1 - inOut(inv(LOOP - 1.1, LOOP - 0.6, l)));
      if (pop > 0.01) {
        const want = (v.tall ? 24 : 44) * u;
        const one = measure(v, SAY.join(' '), { size: want, weight: 600, track: -0.025 }) + pillH * 0.95;
        const fs = want * Math.min(1, (W - v.side * 1.4) / one);
        const type = { size: fs, weight: 600, track: -0.025 };
        const ws = SAY.map((w) => measure(v, w, type));
        const gap = fs * 0.27;
        const tw = ws.reduce((a, b) => a + b, 0) + gap * (SAY.length - 1);
        const pw = tw + pillH * 0.86;
        c.save();
        c.translate(W / 2, y1 + pillH / 2 - 6 * u);
        c.scale(lerp(0.7, 1, pop), lerp(0.7, 1, pop));
        c.globalAlpha = clamp(pop * 1.4);
        box(c, -pw / 2, -pillH / 2, pw, pillH, pillH * 0.32, INK);
        let x = -tw / 2;
        SAY.forEach((w, i) => {
          const said = clamp((play - SPAN[i][0]) * 26);
          c.globalAlpha = clamp(pop * 1.4) * lerp(0.3, 1, said);
          text(v, w, x, fs * 0.33 - (1 - Math.abs(said * 2 - 1)) * fs * 0.12, { ...type, color: '#fff' });
          x += ws[i] + gap;
        });
        c.restore();
      }
      rr(c, 0, 0, 0, 0, 0);
    },
  };
}
