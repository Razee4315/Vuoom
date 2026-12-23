// The homepage. A poster, six scenes and the editor, in one ordinary scrolling page.
//
// Comfort first: nothing here flies. The scenes are sticky sections that the browser itself
// scrolls, so they move exactly as far and as fast as the visitor does. Only three things are
// drawn from the scroll position: the red dot growing, the last screen shrinking, and the
// rounded corners of a screen on its way in. The letters never move.
import plateUrl from '../assets/studio/editor-plate.webp?url';
import { box, disc, figures, FONT, pointer, ripple, rr, shade, text, type Ctx, type View } from './gfx';
import { clamp, inOut, inv, lerp, smooth } from './math';
import { COAL, FIELD, INK, RED, type Tone } from './palette';
import { makeScene, ORDER } from './scenes';
import type { Input, Scene, SceneId } from './scenes/types';
import { layoutWord, type Slot, type Word } from './word';

const END = ORDER.length + 1;
const REST = [1, 1, 1, 1, 1];
// The editor capture, in its own 1440 by 900 pixels.
const PLATE = { w: 1440, h: 900, view: { x: 189, y: 75, w: 906, h: 510 }, lane: { x: 279, w: 829 } };

interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}
interface Part {
  n: number;
  id: SceneId;
  wrap: HTMLElement;
  stage: HTMLElement;
  canvas: HTMLCanvasElement;
  ctx: Ctx;
  /** Page position at which this screen has fully arrived. */
  top: number;
  mouse: { x: number; y: number; at: number };
  in: number;
}
interface Block {
  stop: number;
  a: number;
  b: number;
}
interface Sample {
  t: number;
  p: number;
}

export function initTake(root: HTMLElement) {
  const calm = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const scenes = new Map<SceneId, Scene>(ORDER.map((id) => [id, makeScene(id)]));
  const parts: Part[] = [];
  root.querySelectorAll<HTMLElement>('[data-part]').forEach((wrap) => {
    const stage = wrap.querySelector<HTMLElement>('[data-screen]');
    const canvas = wrap.querySelector('canvas');
    const ctx = canvas?.getContext('2d', { alpha: false });
    if (!stage || !canvas || !ctx) return;
    const n = Number(wrap.dataset.part);
    const mouse = { x: 0, y: 0, at: -99 };
    parts.push({ n, id: ORDER[n - 1], wrap, stage, canvas, ctx, top: 0, mouse, in: 0 });
  });
  if (parts.length !== ORDER.length) return;
  const first = parts[0];
  const last = parts[parts.length - 1];

  // ---------- Layout ----------
  let W = 0;
  let H = 0;
  let q = 1;
  let quality = 1;
  let tall = false;
  let base!: Omit<View, 'c' | 'lod'>;
  let word!: Word;
  let rest!: Word;
  let wordPath!: Path2D;
  let restPath!: Path2D;
  let field = FIELD;
  let letter = INK;
  let grow = 1; // Pixels of scroll the dot takes to fill the page.
  let tuck = 1; // Pixels of scroll the last screen takes to tuck into the editor.
  let hold = 0; // How long a screen rests before the next one arrives.
  const lift = calm ? [...REST] : [1, 0.16, 0.16, 0.16, 0.16];
  const liftV = [0, 0, 0, 0, 0];

  const area = () => ({
    x0: base.side,
    y0: base.top + (tall ? 10 : 14),
    x1: W - base.side,
    y1: H - (tall ? Math.min(290, H * 0.36) : Math.max(150, H * 0.205)),
  });
  function stretch() {
    word = layoutWord(W, H, area(), lift);
    wordPath = new Path2D(word.d);
  }
  function theme() {
    const dark = document.documentElement.dataset.theme === 'dark';
    field = dark ? INK : FIELD;
    letter = dark ? FIELD : INK;
  }
  function measure() {
    W = first.stage.clientWidth;
    H = first.stage.clientHeight;
    tall = H > W * 1.12;
    q = Math.max(0.75, Math.min(window.devicePixelRatio || 1, 2, Math.sqrt(4_200_000 / (W * H))) * quality);
    base = {
      W,
      H,
      tall,
      u: tall ? Math.min(W / 390, H / 800) : Math.min(W / 1440, H / 880),
      top: tall ? 78 : clamp(H * 0.1, 68, 96),
      bottom: tall ? 158 : clamp(H * 0.135, 84, 124),
      side: tall ? 20 : clamp(W * 0.03, 24, 56),
    };
    rest = layoutWord(W, H, area(), REST);
    restPath = new Path2D(rest.d);
    stretch();
    const css = getComputedStyle(root);
    const unit = H / 100;
    grow = parseFloat(css.getPropertyValue('--grow')) * unit;
    tuck = parseFloat(css.getPropertyValue('--tuck')) * unit;
    hold = parseFloat(css.getPropertyValue('--hold')) * unit;
    const page = root.getBoundingClientRect().top + window.scrollY;
    for (const p of parts) {
      p.top = page + p.wrap.offsetTop;
      p.canvas.width = Math.round(W * q);
      p.canvas.height = Math.round(H * q);
    }
    probes.forEach((p) => {
      const r = p.el.getBoundingClientRect();
      p.x = r.left + Math.min(r.width / 2, 40);
      p.y = r.top + r.height / 2;
    });
  }

  // ---------- Where the visitor is ----------
  // 0 is the poster, 1 to 6 the scenes, 7 the editor. In between is in between.
  let k = 0; // Dot growing, 0 to 1.
  let e = 0; // Last screen tucking in, 0 to 1.
  let pos = 0;
  function read(dt: number) {
    const y = window.scrollY - first.top;
    const kt = clamp(y / grow);
    const et = clamp((window.scrollY - last.top - hold) / tuck);
    // A light touch of smoothing takes the steps out of a mouse wheel.
    const f = calm || dt === 0 ? 1 : 1 - Math.exp(-dt * 16);
    k += (kt - k) * f;
    e += (et - e) * f;
    if (Math.abs(kt - k) < 0.0008) k = kt;
    if (Math.abs(et - e) < 0.0008) e = et;
    if (calm) {
      k = Math.round(k);
      e = Math.round(e);
    }
    first.in = 1;
    let arrived = 0;
    for (const p of parts.slice(1)) {
      p.in = clamp((window.scrollY - (p.top - H)) / H);
      arrived += p.in;
    }
    pos = y < grow ? k : e > 0 ? ORDER.length + e : 1 + arrived;
  }
  const landing = (n: number) => {
    if (n <= 0) return first.top;
    if (n === 1) return first.top + grow + hold * 0.4;
    if (n >= END) return last.top + hold + tuck + 4;
    return parts[n - 1].top + hold * 0.4;
  };
  /** Jump without travelling: a short cross-fade, never a race through everything between. */
  function visit(n: number) {
    const jump = () => {
      window.scrollTo({ top: Math.round(landing(n)), behavior: 'instant' });
      read(0);
      paint();
    };
    const doc = document as Document & { startViewTransition?: (cb: () => void) => unknown };
    if (!calm && doc.startViewTransition) doc.startViewTransition(jump);
    else jump();
  }

  // ---------- Scenes ----------
  let now = 0;
  const live = new Set<SceneId>();
  const started = new Set<SceneId>();
  function start(id: SceneId, on: boolean) {
    if (on && !started.has(id)) {
      started.add(id);
      scenes.get(id)!.enter();
      if (calm) settle(scenes.get(id)!);
    } else if (!on) started.delete(id);
  }
  const settle = (s: Scene) => {
    const v = { ...base, c: first.ctx, lod: 1 };
    for (let t = 0; t < s.still; t += 0.05) s.update(0.05, v, null);
  };
  /** A scene at some size, centred, its colour running to the edges of `R`. */
  function screen(c: Ctx, id: SceneId, R: Rect, scale: number, radius = 0) {
    const s = scenes.get(id)!;
    live.add(id);
    c.save();
    rr(c, R.x, R.y, R.w, R.h, radius);
    c.fillStyle = s.color;
    c.fill();
    c.clip();
    c.translate(R.x + R.w / 2, R.y + R.h / 2);
    c.scale(scale, scale);
    c.translate(-W / 2, -H / 2);
    s.draw({ ...base, c, lod: scale });
    c.restore();
  }

  // ---------- The poster ----------
  const zs = (s: Slot) => (s.r ? Math.hypot(W, H) / 2 / s.r / 0.94 : W / s.w);
  const slot = (w: Word, id: SceneId) => w.slots.find((s) => s.id === id)!;
  const peek = ORDER.map(() => ({ p: 0, v: 0 }));
  const ghost = { x: 0, y: 0, on: 0, i: -1, at: 0, click: -9 };
  const lean = { z: 1, v: 0, x: 0, y: 0, until: 0 }; // The gentle zoom of a click on the poster.
  let hot = -1;
  let ring: { x: number; y: number; t: number } | null = null;
  let opening: { i: number; t0: number; from: Rect } | null = null;
  let flood = { to: 0, k: 0 }; // The dot filling the page by itself, for the film.
  let flooded: (() => void) | null = null;

  /** A slot as it is drawn: grown by its peek, nudged so it stays on the page. */
  function grown(s: Slot): Slot {
    const g0 = peek[ORDER.indexOf(s.id)].p;
    if (Math.abs(g0) < 0.001) return s;
    const full = s.r ? (tall ? 1.5 : 1.62) : Math.min((W * (tall ? 0.52 : 0.3)) / s.w, (H * 0.42) / s.h);
    const m = 1 + (full - 1) * g0;
    const w = s.w * m;
    const h = s.h * m;
    const pad = base.side * 0.5;
    const cx = clamp(s.x, w / 2 + pad, W - w / 2 - pad);
    const cy = s.r ? s.y : clamp(s.y, base.top + h / 2, area().y1 - h / 2);
    const g = clamp(g0);
    return { ...s, x: lerp(s.x, cx, g), y: lerp(s.y, cy, g), w, h, r: s.r ? s.r * m : undefined };
  }
  const under = (x: number, y: number) =>
    word.slots.findIndex((s0) => {
      const s = grown(s0);
      return s.r
        ? Math.hypot(x - s.x, y - s.y) < s.r * 1.06
        : Math.abs(x - s.x) < Math.max(s.w * 0.56, 24) && Math.abs(y - s.y) < Math.max(s.h * 0.62, 24);
    });

  const born = [0, 0, 0, 0, 0];
  let opened = -1; // When the page opened inside the record light, or -1.
  const atRest = () => k < 0.01 && !opening && flood.k < 0.01 && now - opened > 1.5;
  function posterStep(dt: number) {
    const m = first.mouse;
    const user = now - m.at < 5;
    const idle = atRest() && lean.until === 0;
    hot = -1;
    if (idle && user) {
      const i = under(m.x, m.y);
      hot = i < 0 ? -1 : ORDER.indexOf(word.slots[i].id);
      ghost.i = -1;
      ghost.at = now;
    }
    // Nobody driving? A pointer shows how it goes, one screen at a time.
    const lead = idle && !user;
    if (lead) {
      if (ghost.i < 0 && now - ghost.at > 1.1) {
        Object.assign(ghost, { i: 1, at: now, click: -9 });
        if (ghost.on < 0.01) Object.assign(ghost, { x: W * 0.56, y: H * 0.93 });
      }
      if (ghost.i >= 0) {
        const t = now - ghost.at;
        const s = slot(word, ORDER[ghost.i]);
        const g = t > 1.25 ? grown(s) : s;
        const off = t > 1.25 ? 0.5 : 0.08;
        const f = 1 - Math.exp(-dt * 5.2);
        ghost.x = lerp(ghost.x, Math.min(g.x + g.w * off, W - 24), f);
        ghost.y = lerp(ghost.y, g.y + g.h * off, f);
        if (t > 0.95 && ghost.click < ghost.at) {
          ghost.click = now;
          scenes.get(ORDER[ghost.i])!.enter();
        }
        if (t > 0.98) hot = ghost.i;
        if (t > 4.3) Object.assign(ghost, { i: (ghost.i + 1) % ORDER.length, at: now });
      }
    }
    ghost.on += ((lead && ghost.i >= 0 ? 1 : 0) - ghost.on) * (1 - Math.exp(-dt * 9));
    peek.forEach((s, i) => {
      const to = i === hot ? 1 : 0;
      const f = 12;
      s.v += (f * f * (to - s.p) - 2 * (to ? 0.68 : 1) * f * s.v) * dt;
      s.p += s.v * dt;
    });

    // Letters stretch up a little under the pointer.
    let moving = false;
    for (let i = 0; i < 5; i++) {
      let to = now < born[i] ? (i ? 0.16 : 1) : 1;
      if (idle && user && now - m.at < 3) {
        const near = Math.exp(-(((m.x - rest.mid[i]) / (W * (tall ? 0.2 : 0.1))) ** 2));
        if (!tall || (m.y < H * 0.36 ? i < 2 : i > 1)) to += near * 0.04;
      }
      liftV[i] += (81 * (to - lift[i]) - 2 * 0.72 * 9 * liftV[i]) * dt;
      lift[i] += liftV[i] * dt;
      if (Math.abs(lift[i] - to) > 0.0004 || Math.abs(liftV[i]) > 0.002) moving = true;
    }
    if (moving) stretch();

    // Click anywhere: a slow, shallow lean in, and back.
    if (lean.until && (now > lean.until || k > 0.02)) lean.until = 0;
    const lt = lean.until ? 1.55 : 1;
    const n = (lean.v + 4.2 * (lean.z - lt)) * dt;
    const f = Math.exp(-4.2 * dt);
    lean.v = (lean.v - 4.2 * n) * f;
    lean.z = lt + (lean.z - lt + n) * f;

    flood.k += (flood.to - flood.k) * (1 - Math.exp(-dt * 5.5));
    if (flood.to && flood.k > 0.985 && flooded) {
      const done = flooded;
      flooded = null;
      done();
    }
  }

  function posterDraw(c: Ctx) {
    c.fillStyle = field;
    c.fillRect(0, 0, W, H);
    c.save();
    c.translate(lean.x * (1 - lean.z), lean.y * (1 - lean.z));
    c.scale(lean.z, lean.z);
    c.strokeStyle = letter;
    c.lineWidth = word.stroke;
    c.lineCap = c.lineJoin = 'round';
    c.stroke(wordPath);
    const age = opened < 0 ? 9 : now - opened;
    const order = [...word.slots].sort((a, b) => peek[ORDER.indexOf(a.id)].p - peek[ORDER.indexOf(b.id)].p);
    for (const s0 of order) {
      const s = grown(s0);
      const out = clamp(peek[ORDER.indexOf(s.id)].p);
      const lod = (s.w / s0.w / zs(s0)) * lean.z;
      const color = scenes.get(s.id)!.color;
      if (out > 0.02 && !s.r) shade(c, s.x - s.w / 2, s.y - s.h / 2 + 22 * out, s.w, s.h, 46, '0, 0, 0', 0.42 * out);
      c.save();
      c.beginPath();
      if (s.r) c.arc(s.x, s.y, s.r, 0, 7);
      else c.roundRect(s.x - s.w / 2, s.y - s.h / 2, s.w, s.h, (s.h / 2) * lerp(0.3, 0.12, out));
      c.fillStyle = color;
      c.fill();
      const plain = s.r && (k > 0.005 || flood.k > 0.005 || age < 1.4);
      if (W * lod > 26 && !plain) {
        live.add(s.id);
        c.clip();
        const g = s.w / s0.w / zs(s0);
        c.translate(s.x, s.y);
        c.scale(g, g);
        c.translate(-W / 2, -H / 2);
        scenes.get(s.id)!.draw({ ...base, c, lod });
      }
      c.restore();
    }
    c.restore();
    if (ghost.on > 0.02) {
      ripple(c, ghost.x, ghost.y, now - ghost.click, 74, RED);
      c.globalAlpha = ghost.on;
      const press = now >= ghost.click ? 1 - clamp((now - ghost.click) / 0.2) : 0;
      pointer(c, ghost.x, ghost.y, tall ? 34 : 46, { press, shadow: 0.25 });
      c.globalAlpha = 1;
    }
    if (ring) {
      ripple(c, ring.x, ring.y, now - ring.t, 74, RED);
      if (now - ring.t > 0.8) ring = null;
    }
  }

  /** The record light, from a dot to the whole page. The letters behind it stay put. */
  function light(c: Ctx, f: number, R: Rect, s: number, record: boolean) {
    if (f <= 0) return;
    const d = rest.dot;
    const x = R.x + R.w / 2 + (d.x - W / 2) * s;
    const y = R.y + R.h / 2 + (d.y - H / 2) * s;
    const far = Math.max(
      Math.hypot(x - R.x, y - R.y),
      Math.hypot(R.x + R.w - x, y - R.y),
      Math.hypot(x - R.x, R.y + R.h - y),
      Math.hypot(R.x + R.w - x, R.y + R.h - y),
    );
    disc(c, x, y, lerp(d.r * s, far * 1.01, f ** 1.7), RED);
    const show = smooth(inv(0.74, 1, f));
    if (record && show > 0) {
      c.save();
      c.beginPath();
      c.arc(x, y, far * 1.01 * show, 0, 7);
      c.clip();
      screen(c, 'record', R, s);
      c.restore();
    }
  }

  function hero(c: Ctx) {
    const age = opened < 0 ? 9 : now - opened;
    if (k < 0.999) posterDraw(c);
    const full = { x: 0, y: 0, w: W, h: H };
    if (k >= 0.999) screen(c, 'record', full, 1);
    else if (k > 0) light(c, k, full, 1, true);
    if (flood.k > 0.002) light(c, flood.k, full, 1, false);
    // The page opens inside the light, which draws back into the dot.
    if (age < 1.5) light(c, 1 - inOut(inv(0.15, 1.35, age)), full, 1, false);
    if (opening) {
      const o = inOut((now - opening.t0) / 0.6);
      const a = opening.from;
      const R = { x: lerp(a.x, 0, o), y: lerp(a.y, 0, o), w: lerp(a.w, W, o), h: lerp(a.h, H, o) };
      screen(c, ORDER[opening.i], R, R.w / W, lerp(14, 0, o));
    }
  }

  // ---------- The visitor's own recording. Kept in memory, never sent anywhere ----------
  const rec = { t: 0, samples: [] as Sample[], blocks: [] as Block[], next: 0 };
  let open: Block | null = null;
  let tape: { dur: number; total: number; blocks: Block[]; keys: { o: number; s: Sample }[] } | null = null;
  let playT0 = 0;
  function record(dt: number) {
    if (tape) return;
    rec.t += dt;
    const near = Math.round(pos);
    const stop = near > 0 && near < END && Math.abs(pos - near) < 0.05 ? near : 0;
    if (open && open.stop !== stop) {
      if (rec.t - open.a > 0.5) rec.blocks.push({ ...open, b: rec.t });
      open = null;
    }
    if (stop && !open) open = { stop, a: rec.t, b: rec.t };
    const prev = rec.samples[rec.samples.length - 1];
    if (rec.t >= rec.next && rec.samples.length < 12000) {
      rec.samples.push({ t: rec.t, p: Math.min(pos, ORDER.length) });
      rec.next = rec.t + (prev && Math.abs(prev.p - pos) > 0.0005 ? 0.03 : 0.2);
    }
  }
  /** For anyone who jumps straight to the end: a take of the six stops in order. */
  function guided() {
    const samples: Sample[] = [];
    const blocks: Block[] = [];
    let t = 0;
    for (let n = 1; n < END; n++) {
      for (let i = 0; i <= 40; i++) samples.push({ t: t + (i / 40) * 1.4, p: n - 1 + inOut(i / 40) });
      t += 1.4;
      blocks.push({ stop: n, a: t - 0.3, b: t + 2 });
      for (let i = 1; i <= 10; i++) samples.push({ t: t + i * 0.2, p: n });
      t += 2;
    }
    return { samples, blocks, total: t };
  }
  function roll() {
    if (open && rec.t - open.a > 0.5) rec.blocks.push({ ...open, b: rec.t });
    open = null;
    let { samples, blocks } = rec;
    let total = rec.t;
    const yours = !calm && blocks.length > 1 && samples.length > 20;
    if (!yours) ({ samples, blocks, total } = guided());
    const say = (sel: string, own: string, other: string) => {
      const el = root.querySelector(sel);
      if (el) el.textContent = yours ? own : other;
    };
    say('[data-end-title]', 'That was a recording.', 'This page is a recording.');
    say('[data-end-line]', 'Yours, just now. Every stop you made is on the timeline.', 'Six scenes on one timeline, in the real editor.');
    say('[data-end-note]', 'This one never left your browser.', '');
    // Skim idle: waiting runs fast, exactly like the app's own feature. Fast moves are eased
    // down too, so a hurried scroll plays back at a pace that is easy to watch.
    const keys: { o: number; s: Sample }[] = [];
    let o = 0;
    samples.forEach((s, i) => {
      if (i) {
        const step = Math.abs(s.p - samples[i - 1].p);
        const dt = s.t - samples[i - 1].t;
        o += step > 0.0005 ? Math.max(Math.min(dt, step * 1.6), step * 0.9) : Math.min(dt / 5, 0.05);
      }
      keys.push({ o, s });
    });
    tape = { dur: Math.max(o, 0.1), total, blocks: [...blocks], keys };
    playT0 = now + (calm ? 1e9 : 1.6);
  }
  function tapeAt(): { p: number; t: number } {
    if (!tape) return { p: ORDER.length, t: rec.t };
    const t = now - playT0;
    if (t < 0) return { p: ORDER.length, t: tape.total };
    const o = Math.min(t % (tape.dur + 2.4), tape.dur);
    const { keys } = tape;
    let lo = 0;
    let hi = keys.length - 1;
    while (hi - lo > 1) {
      const m = (lo + hi) >> 1;
      if (keys[m].o <= o) lo = m;
      else hi = m;
    }
    const a = keys[lo];
    const b = keys[hi];
    const f = b.o > a.o ? clamp((o - a.o) / (b.o - a.o)) : 0;
    return { p: lerp(a.s.p, b.s.p, f), t: lerp(a.s.t, b.s.t, f) };
  }

  // ---------- The end: the last screen tucks into the real editor ----------
  let plate: ImageBitmap | null = null;
  const plateRect = (): Rect => {
    const w = tall
      ? ((W - 20) / 948) * PLATE.w
      : Math.min(W - base.side * 2 - Math.min(W * 0.27, 430) - W * 0.035, (H * 0.8 * PLATE.w) / PLATE.h);
    const h = (w * PLATE.h) / PLATE.w;
    return { x: tall ? 10 - 168 * (w / PLATE.w) : W - base.side - w, y: tall ? base.top + 4 : (H - h) / 2 + 14, w, h };
  };
  /** The journey at a point, small: what the recording shows. */
  function replay(c: Ctx, p: number, R: Rect, s: number) {
    c.save();
    c.beginPath();
    c.rect(R.x, R.y, R.w, R.h);
    c.clip();
    if (p < 1) {
      c.fillStyle = field;
      c.fillRect(R.x, R.y, R.w, R.h);
      c.save();
      c.translate(R.x + R.w / 2, R.y + R.h / 2);
      c.scale(s, s);
      c.translate(-W / 2, -H / 2);
      small(c, 1);
      c.restore();
      light(c, p, R, s, true);
    } else {
      const n = Math.min(ORDER.length, Math.floor(p + 1e-6));
      const f = p - n;
      screen(c, ORDER[n - 1], R, s);
      if (f > 0.001 && n < ORDER.length) {
        screen(c, ORDER[n], { ...R, y: R.y + (1 - f) * R.h }, s, 10 * s * inv(1, 0.7, f));
      }
    }
    c.restore();
  }
  /** The poster without its live parts, for the timeline and the replay. */
  function small(c: Ctx, chips: number) {
    c.strokeStyle = letter;
    c.lineWidth = rest.stroke;
    c.lineCap = c.lineJoin = 'round';
    c.stroke(restPath);
    disc(c, rest.dot.x, rest.dot.y, rest.dot.r, RED);
    if (chips) for (const s of rest.slots) if (!s.r) box(c, s.x - s.w / 2, s.y - s.h / 2, s.w, s.h, s.h * 0.15, scenes.get(s.id)!.color);
  }

  function finale(c: Ctx) {
    const full = { x: 0, y: 0, w: W, h: H };
    if (e <= 0.001) {
      screen(c, last.id, full, 1);
      return;
    }
    const E = smooth(e);
    const P = plateRect();
    const z = P.w / PLATE.w;
    const V = PLATE.view;
    const to = { x: P.x + V.x * z, y: P.y + V.y * z, w: V.w * z, h: V.h * z };
    const R = { x: lerp(0, to.x, E), y: lerp(0, to.y, E), w: lerp(W, to.w, E), h: lerp(H, to.h, E) };
    const s = lerp(1, Math.min(to.w / W, to.h / H), E);
    c.fillStyle = field;
    c.fillRect(0, 0, W, H);
    // The editor does not travel. It is already there when the screen steps back into it.
    const a = smooth(inv(0.2, 0.75, e));
    if (a > 0) {
      c.save();
      c.globalAlpha = a;
      shade(c, P.x, P.y + 34, P.w, P.h, 90, '17, 17, 20', 0.4);
      rr(c, P.x, P.y, P.w, P.h, 14 * z);
      c.fillStyle = '#100f0d';
      c.fill();
      c.clip();
      if (plate) c.drawImage(plate, P.x, P.y, P.w, P.h);
      c.restore();
    }
    const play = tapeAt();
    if (e > 0.97 && tape) {
      c.save();
      c.translate(P.x, P.y);
      c.scale(z, z);
      timeline(c, play.t, z);
      c.restore();
      replay(c, play.p, R, s);
    } else screen(c, last.id, R, s, 26 * Math.sin(Math.PI * Math.min(1, E * 1.02)) + 3 * E);
  }

  const clock = (s: number) => `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, '0')}`;
  const NAMES = ['Record', 'Zoom', 'Pointer', 'Voice', 'Cut', 'Export'];

  /** The visit, laid out on the real timeline: frames, stops, playhead. */
  function timeline(c: Ctx, at: number, z: number) {
    if (!tape) return;
    const v: View = { ...base, c, lod: z };
    const { x, w } = PLATE.lane;
    const T = tape.total;
    const X = (t: number) => x + (t / T) * w;
    figures(v, `${clock(at)}.${Math.floor((at * 10) % 10)}`, 328, 650.5, { size: 13.5, weight: 650, color: '#f6efe5' });
    figures(v, `/ ${clock(T)}`, 379, 650.5, { size: 13.5, weight: 450, color: '#9d9186' });

    const step = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600].find((n) => T / n <= 9) ?? 1200;
    for (let t = 0; t < T; t += step / 5) {
      const major = Math.abs(t / step - Math.round(t / step)) < 1e-6;
      c.fillStyle = major ? '#a79b8f' : '#4b453f';
      c.fillRect(X(t), major ? 679 : 685, 1, major ? 11 : 5);
      if (major && X(t) < x + w - 34) text(v, clock(t), X(t) + 5, 681, { size: 12, weight: 480, color: '#a79b8f', track: 0 });
    }
    c.fillStyle = 'rgba(246,223,191,.12)';
    c.fillRect(x - 2, 725, w + 5, 1);
    c.fillRect(x - 2, 761, w + 5, 1);

    const tile = 59.2;
    for (let i = 0; i < Math.floor(w / tile); i++) {
      const mid = ((i + 0.5) * tile * T) / w;
      const b = tape.blocks.find((n) => mid >= n.a && mid <= n.b);
      const tx = x + i * tile;
      box(c, tx + 1, 693, tile - 2, 30, 3, b ? scenes.get(ORDER[b.stop - 1])!.color : field);
      if (!b) {
        c.save();
        const f = Math.min(44 / W, 26 / H);
        c.translate(tx + tile / 2 - (W / 2) * f, 708 - ((area().y0 + area().y1) / 2) * f);
        c.scale(f, f);
        small(c, 0);
        c.restore();
      }
    }
    for (const b of tape.blocks) {
      const bx = X(b.a);
      const bw = Math.max(10, X(b.b) - bx - 2);
      const s = scenes.get(ORDER[b.stop - 1])!;
      const on = at >= b.a && at <= b.b;
      const edge = s.color === COAL ? '#8b8b99' : s.color;
      c.save();
      rr(c, bx, 730, bw, 26, 6);
      c.globalAlpha = on ? 1 : 0.34;
      c.fillStyle = edge;
      c.fill();
      c.globalAlpha = 1;
      c.strokeStyle = edge;
      c.lineWidth = 1.2;
      c.stroke();
      if (bw > 40) {
        c.clip();
        text(v, NAMES[b.stop - 1], bx + 9, 747.4, { size: 12.5, weight: 650, color: on && s.tone === 'dark' ? INK : '#fff', track: 0 });
      }
      c.restore();
    }
    const px = X(at);
    c.fillStyle = '#f6efe5';
    c.fillRect(px - 1, 668, 2, 195);
    box(c, px - 6, 666, 12, 14, 4, '#f6efe5');
  }

  // ---------- Painting ----------
  const shows = (p: Part) => {
    const next = parts[p.n];
    if (p.in <= 0 || (next && next.in >= 1)) return false;
    return p !== last || p.stage.getBoundingClientRect().bottom > 0;
  };
  function paint() {
    live.clear();
    for (const p of parts) {
      if (!shows(p)) continue;
      const c = p.ctx;
      c.setTransform(q, 0, 0, q, 0, 0);
      c.globalAlpha = 1;
      if (p === first) hero(c);
      else if (p === last) finale(c);
      else screen(c, p.id, { x: 0, y: 0, w: W, h: H }, 1);
    }
    chrome();
  }

  // ---------- Chrome that reads the picture behind it ----------
  const probes = [...document.querySelectorAll<HTMLElement>('[data-probe]')].map((el) => ({ el, x: 0, y: 0, tone: '' }));
  let past = false;
  let leaning = false;
  const ground = (): Tone => (field === FIELD ? 'dark' : 'light');
  function toneAt(x: number, y: number): Tone {
    if (past) return ground();
    for (let i = parts.length - 1; i > 0; i--) {
      const p = parts[i];
      if (p.in <= 0 || y < H * (1 - p.in)) continue;
      if (p === last && e > 0) {
        const E = smooth(e);
        const P = plateRect();
        const z = P.w / PLATE.w;
        const V = PLATE.view;
        const inside = x > lerp(0, P.x + V.x * z, E) && x < lerp(W, P.x + (V.x + V.w) * z, E) && y > lerp(0, P.y + V.y * z, E);
        return inside ? scenes.get(p.id)!.tone : ground();
      }
      return scenes.get(p.id)!.tone;
    }
    const age = opened < 0 ? 9 : now - opened;
    const f = Math.max(k, flood.k, age < 1.5 ? 1 - inOut(inv(0.15, 1.35, age)) : 0);
    const d = rest.dot;
    const far = Math.max(Math.hypot(d.x, H - d.y), Math.hypot(W - d.x, H - d.y));
    if (Math.hypot(x - d.x, y - d.y) < lerp(d.r, far, f ** 1.7)) return 'light';
    return ground();
  }
  const rail = root.querySelector<HTMLElement>('[data-rail]');
  const buttons = [...root.querySelectorAll<HTMLButtonElement>('[data-go]')];
  const timer = root.querySelector<HTMLElement>('[data-take-time]');
  const capHome = root.querySelector<HTMLElement>('[data-cap="home"]');
  const capRecord = root.querySelector<HTMLElement>('[data-cap="record"]');
  const capExport = root.querySelector<HTMLElement>('[data-cap="export"]');
  const capEnd = root.querySelector<HTMLElement>('[data-cap="end"]');
  let stop = -1;
  let secs = -1;
  const fade = (el: HTMLElement | null, a: number) => {
    if (!el) return;
    const v = a > 0.995 ? '1' : a < 0.005 ? '0' : a.toFixed(3);
    if (el.style.opacity !== v) {
      el.style.opacity = v;
      el.classList.toggle('is-off', a < 0.4);
    }
  };
  function chrome() {
    // Past the editor the page is ordinary again, so the bar gets a ground to sit on.
    const over = last.stage.getBoundingClientRect().bottom < H - 1;
    if (over !== past) {
      past = over;
      document.documentElement.toggleAttribute('data-past', past);
    }
    const close = lean.z > 1.03;
    if (close !== leaning) {
      leaning = close;
      document.documentElement.toggleAttribute('data-lean', leaning);
    }
    for (const p of probes) {
      const t = toneAt(p.x, p.y);
      if (t !== p.tone) {
        p.tone = t;
        p.el.dataset.tone = t;
      }
    }
    const age = opened < 0 ? 9 : now - opened;
    const quiet = Math.max(flood.k * 4, opening ? 1 : 0, (lean.z - 1) * 6);
    fade(capHome, (1 - inv(0.01, 0.16, k)) * inv(0.95, 1.35, age) * (1 - clamp(quiet)));
    fade(capRecord, inv(0.88, 1, k));
    fade(capExport, 1 - inv(0.01, 0.16, e));
    fade(capEnd, inv(0.72, 0.98, e));
    for (const p of parts) {
      if (p === first) continue;
      const r = `${Math.round(lerp(tall ? 28 : 44, 0, smooth(inv(0.72, 0.995, p.in))))}px`;
      if (p.stage.style.borderTopLeftRadius !== r) p.stage.style.borderTopLeftRadius = p.stage.style.borderTopRightRadius = r;
    }
    const n = Math.round(pos);
    if (n !== stop) {
      stop = n;
      document.documentElement.dataset.stop = String(n);
      for (const b of buttons) {
        if (Number(b.dataset.go) === n) b.setAttribute('aria-current', 'step');
        else b.removeAttribute('aria-current');
      }
      rail?.classList.toggle('is-on', n > 0 && n < END);
    }
    const s = Math.floor(rec.t);
    if (timer && s !== secs) {
      secs = s;
      timer.textContent = clock(s);
    }
  }

  // ---------- Input ----------
  for (const p of parts) {
    p.stage.addEventListener('pointermove', (ev) => {
      const r = p.stage.getBoundingClientRect();
      Object.assign(p.mouse, { x: ev.clientX - r.left, y: ev.clientY - r.top, at: now });
    });
    p.stage.addEventListener('pointerleave', () => {
      p.mouse.at = -99;
    });
    p.canvas.addEventListener('click', (ev) => {
      const r = p.stage.getBoundingClientRect();
      const x = ev.clientX - r.left;
      const y = ev.clientY - r.top;
      if (p !== first || k > 0.9) {
        if (e < 0.05) scenes.get(p.id)!.click?.(x, y, { ...base, c: p.ctx, lod: 1 });
        return;
      }
      if (!atRest()) return;
      const i = under(x, y);
      if (i >= 0) {
        const s = grown(word.slots[i]);
        const n = ORDER.indexOf(s.id);
        if (calm || s.r) return visit(n + 1);
        opening = { i: n, t0: now, from: { x: s.x - s.w / 2, y: s.y - s.h / 2, w: s.w, h: s.h } };
        return;
      }
      if (calm) return;
      ring = { x, y, t: now };
      if (lean.until) lean.until = 0;
      else {
        if (lean.z < 1.01) Object.assign(lean, { x, y });
        lean.until = now + 2.2;
      }
    });
  }
  buttons.forEach((b) => b.addEventListener('click', () => visit(Number(b.dataset.go))));
  // Tabbing to a link that is out of sight brings its scene into view.
  root.querySelectorAll<HTMLElement>('[data-stop-link]').forEach((el) =>
    el.addEventListener('focusin', () => {
      const n = Number(el.dataset.stopLink);
      if (el.matches(':focus-within') && Math.round(pos) !== n) visit(n);
    }),
  );
  // The film starts out of the record light, and goes back into it.
  window.addEventListener('vuoom:film', (ev) => {
    const { open: on, ready } = (ev as CustomEvent<{ open: boolean; ready?: () => void }>).detail;
    if (on && !calm && k < 0.01) {
      flood.to = 1;
      flooded = ready ?? null;
    } else {
      flood.to = 0;
      if (on) ready?.();
    }
  });

  // ---------- Loop ----------
  let raf = 0;
  let before = 0;
  let slow = 0;
  function frame(ts: number) {
    raf = 0;
    const real = before ? (ts - before) / 1000 : 0.016;
    before = ts;
    const dt = Math.min(real, 0.05);
    now += dt;
    read(dt);
    for (const p of parts) if (p !== first) start(p.id, p.in > 0.3 && shows(p) ? true : p.in > 0 && started.has(p.id));
    start('record', k > 0.72 ? true : k > 0.3 && started.has('record'));
    if (shows(first)) posterStep(dt);
    if (opening && now - opening.t0 > 0.6) {
      const n = opening.i + 1;
      opening = null;
      started.add(ORDER[n - 1]);
      window.scrollTo({ top: Math.round(landing(n)), behavior: 'instant' });
      read(0);
    }
    record(dt);
    if (e > 0.97 && !tape) roll();
    else if (tape && e < 0.5) {
      tape = null;
      rec.t += 0.01;
    }
    paint();
    for (const id of live) {
      const p = parts.find((n) => n.id === id)!;
      const here = shows(p) && p.in > 0.98 && (p !== first || k > 0.95) && e < 0.02;
      const input: Input | null = here ? { x: p.mouse.x, y: p.mouse.y, idle: now - p.mouse.at } : null;
      scenes.get(id)!.update(dt, { ...base, c: p.ctx, lod: 1 }, input);
    }
    // Step the resolution down on machines that cannot hold the frame rate.
    slow = real > 0.03 && real < 0.2 ? slow + 1 : Math.max(0, slow - 0.5);
    if (slow > 40 && quality > 0.6) {
      quality -= 0.2;
      slow = 0;
      measure();
    }
    wake();
  }
  const onScreen = () => last.stage.getBoundingClientRect().bottom > -80;
  function wake() {
    if (!raf && !calm && !document.hidden && onScreen()) raf = requestAnimationFrame(frame);
  }

  // ---------- Start ----------
  theme();
  measure();
  read(0);
  if (calm) {
    scenes.forEach((s) => (s.enter(), settle(s)));
  } else if (pos < 0.01) {
    opened = 0;
    for (let i = 1; i < 5; i++) born[i] = 0.42 + i * 0.09;
  } else {
    lift.fill(1);
    stretch();
  }
  root.classList.add('is-live');
  const still = () => {
    read(0);
    if (e > 0.97 && !tape) roll();
    else if (e < 0.5) tape = null;
    paint();
  };
  if (calm) {
    still();
    window.addEventListener('scroll', still, { passive: true });
  } else wake();
  window.addEventListener('scroll', () => {
    if (!raf) before = 0;
    wake();
  }, { passive: true });
  document.addEventListener('visibilitychange', () => {
    before = 0;
    wake();
  });
  (async () => {
    // Decoded and sized to the screen up front, so it is ready before anyone gets to it.
    const blob = await (await fetch(plateUrl)).blob();
    const width = Math.min(PLATE.w * 2, Math.round(plateRect().w * q * 1.25));
    plate = await createImageBitmap(blob, { resizeWidth: width, resizeQuality: 'high' });
    if (calm) still();
  })().catch(() => {});
  document.fonts?.load(`600 40px ${FONT}`).then(() => calm && still());
  new ResizeObserver(() => {
    if (first.stage.clientWidth === W && first.stage.clientHeight === H) return;
    measure();
    read(0);
    paint();
  }).observe(first.stage);
  new MutationObserver(() => {
    theme();
    if (calm) still();
  }).observe(document.documentElement, { attributeFilter: ['data-theme'] });

  // Development only: jump to a scene from the console with __take.visit(3).
  if (import.meta.env.DEV) Object.assign(window, { __take: { visit, landing, state: () => ({ k, e, pos, q, quality, rec }) } });
}
