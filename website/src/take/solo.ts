// One scene on its own canvas, for the feature pages. Runs only while it is on screen.
import { FONT, type View } from './gfx';
import { clamp } from './math';
import { makeScene, ORDER } from './scenes';
import type { SceneId } from './scenes/types';

export function initSolo(canvas: HTMLCanvasElement) {
  const id = canvas.dataset.scene as SceneId;
  const ctx = canvas.getContext('2d', { alpha: false });
  if (!ctx || !ORDER.includes(id)) return;
  const scene = makeScene(id);
  const calm = matchMedia('(prefers-reduced-motion: reduce)').matches;
  // `band` leaves room for the site bar and margins; `card` is a small poster.
  const band = canvas.dataset.fit === 'band';
  let view: View;
  let raf = 0;
  let last = 0;
  let now = 0;
  let shown = false;
  const mouse = { x: 0, y: 0, at: -99 };

  function size() {
    const W = canvas.clientWidth;
    const H = canvas.clientHeight;
    if (!W || !H) return;
    const q = Math.min(window.devicePixelRatio || 1, 2, Math.sqrt(3_600_000 / (W * H)));
    canvas.width = Math.round(W * q);
    canvas.height = Math.round(H * q);
    const tall = H > W * 1.12;
    const u = tall ? Math.min(W / 390, H / 800) : Math.min(W / 1440, H / (band ? 800 : 860));
    view = {
      c: ctx!,
      W,
      H,
      u,
      tall,
      lod: 1,
      top: band ? (tall ? 84 : clamp(H * 0.11, 76, 100)) : 58 * u,
      bottom: band ? (tall ? 30 : 48 * u) : 58 * u,
      side: band ? (tall ? 20 : clamp(W * 0.03, 20, 56)) : 58 * u,
    };
  }
  function draw() {
    if (!view) return;
    const q = canvas.width / view.W;
    ctx!.setTransform(q, 0, 0, q, 0, 0);
    ctx!.fillStyle = scene.color;
    ctx!.fillRect(0, 0, view.W, view.H);
    scene.draw(view);
  }
  function tick(ts: number) {
    raf = 0;
    const dt = last ? Math.min((ts - last) / 1000, 0.05) : 0.016;
    last = ts;
    now += dt;
    scene.update(dt, view, band ? { x: mouse.x, y: mouse.y, idle: now - mouse.at } : null);
    draw();
    wake();
  }
  function wake() {
    if (!raf && shown && !calm && !document.hidden) raf = requestAnimationFrame(tick);
  }

  size();
  scene.enter();
  if (calm) for (let t = 0; t < scene.still; t += 0.05) scene.update(0.05, view!, null);
  // Cards start a beat in, so none of them is an empty colour when it scrolls into view.
  else if (!band) for (let t = 0; t < 1.25; t += 0.05) scene.update(0.05, view!, null);
  document.fonts?.load(`600 40px ${FONT}`).then(draw);
  draw();
  if (band) {
    canvas.addEventListener('pointermove', (e) => {
      const r = canvas.getBoundingClientRect();
      Object.assign(mouse, { x: e.clientX - r.left, y: e.clientY - r.top, at: now });
    });
    canvas.addEventListener('click', (e) => {
      const r = canvas.getBoundingClientRect();
      scene.click?.(e.clientX - r.left, e.clientY - r.top, view);
    });
  }
  new ResizeObserver(() => {
    size();
    draw();
  }).observe(canvas);
  new IntersectionObserver(
    ([e]) => {
      shown = e.isIntersecting;
      last = 0;
      wake();
    },
    { threshold: 0.05 },
  ).observe(canvas);
  document.addEventListener('visibilitychange', () => {
    last = 0;
    wake();
  });
}
