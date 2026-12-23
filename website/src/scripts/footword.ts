// The wordmark that closes every page. Its letters stand up as the footer arrives, stretch a
// little under the pointer, and the small screens inside them open their feature.
import { layoutWord } from '../take/word';

export function initFootword(svg: SVGSVGElement) {
  const path = svg.querySelector('path');
  const dot = svg.querySelector('circle');
  const chips = [...svg.querySelectorAll<SVGRectElement>('rect')];
  if (!path || !dot) return;
  const calm = matchMedia('(prefers-reduced-motion: reduce)').matches;
  const lift = [1, 1, 1, 1, 1];
  const speed = [0, 0, 0, 0, 0];
  let W = 0;
  let H = 0;
  let mids: number[] = [];
  let mouse = -1;
  let raf = 0;
  let last = 0;

  const draw = () => {
    // Room above the letters is what they stretch into.
    const box = { x0: 1, y0: H * 0.12, x1: W - 1, y1: H - 1 };
    const w = layoutWord(1440, 900, box, lift);
    mids = w.mid;
    path.setAttribute('d', w.d);
    path.setAttribute('stroke-width', String(w.stroke));
    dot.setAttribute('cx', String(w.dot.x));
    dot.setAttribute('cy', String(w.dot.y));
    dot.setAttribute('r', String(w.dot.r));
    w.slots.forEach((s) => {
      const r = chips.find((c) => c.dataset.chip === s.id);
      if (!r) return;
      const cw = w.stroke * 0.62;
      const ch = cw * 0.64;
      r.setAttribute('x', String(s.x - cw / 2));
      r.setAttribute('y', String(s.y - ch / 2));
      r.setAttribute('width', String(cw));
      r.setAttribute('height', String(ch));
      r.setAttribute('rx', String(ch * 0.22));
    });
  };
  /** How far the footer has arrived, 0 to 1. */
  const arrived = () => {
    const r = svg.getBoundingClientRect();
    return Math.min(1, Math.max(0, (window.innerHeight - r.top) / (r.height * 0.95)));
  };
  const step = (ts: number) => {
    raf = 0;
    const dt = last ? Math.min((ts - last) / 1000, 0.04) : 0.016;
    last = ts;
    const a = arrived();
    let moving = false;
    for (let i = 0; i < 5; i++) {
      const up = Math.min(1, Math.max(0, a * 1.5 - i * 0.1));
      const near = mouse < 0 ? 0 : Math.exp(-(((mouse - mids[i]) / (W * 0.1)) ** 2));
      const to = 0.34 + 0.66 * up + near * 0.13 * up;
      speed[i] += (90 * (to - lift[i]) - 13 * speed[i]) * dt;
      lift[i] += speed[i] * dt;
      if (Math.abs(to - lift[i]) > 0.0006 || Math.abs(speed[i]) > 0.002) moving = true;
    }
    draw();
    if (moving) raf = requestAnimationFrame(step);
    else last = 0;
  };
  const wake = () => {
    if (!raf && !document.hidden) raf = requestAnimationFrame(step);
  };
  const size = () => {
    W = svg.clientWidth;
    H = svg.clientHeight;
    if (!W || !H) return;
    svg.setAttribute('viewBox', `0 0 ${W} ${H}`);
    draw();
  };

  if (!calm) lift.fill(0.34);
  size();
  new ResizeObserver(size).observe(svg);
  if (calm) return;
  let near = false;
  new IntersectionObserver(([e]) => {
    near = e.isIntersecting;
    if (near) wake();
  }).observe(svg);
  window.addEventListener('scroll', () => near && wake(), { passive: true });
  svg.addEventListener('pointermove', (e) => {
    mouse = e.clientX - svg.getBoundingClientRect().left;
    wake();
  });
  svg.addEventListener('pointerleave', () => {
    mouse = -1;
    wake();
  });
}
