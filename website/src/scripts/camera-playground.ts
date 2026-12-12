import { SPRING_OMEGA, camTransform, clampCamera, springUpdateOmega, type SpringPreset } from './spring';

const wide = { x: 0.5, y: 0.5, z: 1 };
const closeUp = (x: number, y: number, z = 2) => {
  const [cx, cy] = clampCamera(x, y, z);
  return { x: cx, y: cy, z };
};

// Each shot starts at full frame. Sample the spring at the requested time so
// scrubbing backwards yields exactly the same view as forward playback.
const scenes = {
  computer: {
    label: 'Zoom in on the recording computer',
    start: { x: 0.73, y: 0.31, z: 1 },
    shots: [{ x: 0.33, y: 0.31, z: 2.4 }, { x: 0.505, y: 0.74, z: 2.1 }],
  },
  orbit: {
    label: 'Zoom in on the astronaut',
    start: { x: 0.66, y: 0.62, z: 1 },
    shots: [{ x: 0.70, y: 0.16, z: 2.4 }, { x: 0.59, y: 0.43, z: 2.1 }],
  },
};
type Pose = typeof wide;

export function initCameraPlayground(root: HTMLElement) {
  const well = root.querySelector<HTMLButtonElement>('[data-pg-well]')!;
  const cam = root.querySelector<HTMLElement>('[data-pg-cam]')!;
  const hint = root.querySelector<HTMLElement>('[data-pg-hint]')!;
  const reticle = root.querySelector<HTMLElement>('[data-pg-reticle]')!;
  const pointer = root.querySelector<HTMLElement>('[data-pg-pointer]')!;
  const ripple = root.querySelector<HTMLElement>('[data-pg-click]')!;
  const readout = root.querySelector<HTMLElement>('[data-pg-readout]')!;
  const time = root.querySelector<HTMLElement>('[data-pg-time]')!;
  const seek = root.querySelector<HTMLInputElement>('[data-pg-seek]')!;
  const play = root.querySelector<HTMLButtonElement>('[data-pg-play]')!;
  const preset = root.querySelector<HTMLSelectElement>('[data-pg-preset]')!;
  const live = root.querySelector<HTMLElement>('[data-pg-live]')!;
  const events = new AbortController();
  const options = { signal: events.signal };
  const reduced = matchMedia('(prefers-reduced-motion: reduce)');
  const instant = () => reduced.matches || document.documentElement.dataset.motion === 'reduced';
  const duration = Number(seek.max);
  const scene = document.documentElement.dataset.artwork === 'orbit' ? scenes.orbit : scenes.computer;
  well.setAttribute('aria-label', scene.label);

  let pose = wide;
  let width = 0;
  let height = 0;
  let frame = 0;
  let playing = false;
  let zoomed = false;
  let column = 1;
  let row = 1;

  function draw(next: Pose) {
    if ((pose.z === 1) !== (next.z === 1)) root.classList.toggle('has-crop', next.z !== 1);
    pose = next;
    cam.style.transform = camTransform(next.x, next.y, next.z, width, height);
    const scale = `${next.z.toFixed(2)}×`;
    if (readout.textContent !== scale) readout.textContent = scale;
  }

  const resize = new ResizeObserver(([entry]) => {
    ({ width, height } = entry.contentRect);
    draw(pose);
  });
  resize.observe(well);

  function setZoom(active: boolean) {
    if (active === zoomed) return;
    zoomed = active;
    root.classList.toggle('is-zoomed', active);
    hint.textContent = active ? 'Zoom out' : 'Click to zoom';
    well.setAttribute('aria-label', active ? 'Zoom out' : scene.label);
  }

  function transition(from: Pose, to: Pose, elapsed: number, channel: 'pointer' | 'zoom' = 'zoom'): Pose {
    if (instant() || elapsed >= 1) return to;
    const spring = { x: 0, v: 0 };
    springUpdateOmega(spring, 1, SPRING_OMEGA[preset.value as SpringPreset][channel], elapsed);
    return {
      x: from.x + (to.x - from.x) * spring.x,
      y: from.y + (to.y - from.y) * spring.x,
      z: from.z + (to.z - from.z) * spring.x,
    };
  }

  function pause() {
    cancelAnimationFrame(frame);
    pointer.style.removeProperty('transform');
    ripple.style.opacity = '0';
    playing = false;
    root.classList.remove('is-playing-example');
    play.setAttribute('aria-label', 'Play auto-zoom example');
  }

  function position(seconds: number) {
    seek.valueAsNumber = seconds;
    const label = `00:0${Math.floor(seconds)}`;
    if (time.textContent !== label) time.textContent = label;
  }

  function sample(seconds: number) {
    const index = seconds < duration / 2 ? 0 : 1;
    const point = scene.shots[index];
    const shot = closeUp(point.x, point.y, point.z);
    const t = seconds % (duration / 2);
    const next = t < 0.5 ? wide : t < 2.75
      ? transition(wide, shot, t - 0.5)
      : transition(shot, wide, t - 2.75);
    setZoom(next.z > 1.001);
    draw(next);
    if (!playing) return;

    // Keep the pointer on the clicked detail as the camera moves underneath it.
    const start = index === 0 ? scene.start : scene.shots[0];
    const cursor = transition(start, point, t, 'pointer');
    const [cx, cy] = clampCamera(next.x, next.y, next.z);
    const x = (0.5 + (cursor.x - cx) * next.z) * width;
    const y = (0.5 + (cursor.y - cy) * next.z) * height;
    pointer.style.transform = `translate3d(${x}px, ${y}px, 0)`;
    const phase = (t - 0.5) / 0.5;
    if (!instant() && phase >= 0 && phase < 1) {
      ripple.style.opacity = String(1 - phase);
      ripple.style.transform = `scale(${0.3 + 1.5 * phase})`;
    } else {
      ripple.style.opacity = '0';
    }
  }

  play.addEventListener('click', () => {
    if (playing) return pause();
    pause();
    playing = true;
    root.classList.add('is-playing-example');
    play.setAttribute('aria-label', 'Pause auto-zoom example');
    const offset = seek.valueAsNumber >= duration ? 0 : seek.valueAsNumber;
    const start = performance.now();
    function tick(now: number) {
      const seconds = Math.min(duration, offset + Math.max(0, now - start) / 1000);
      position(seconds);
      sample(seconds);
      if (seconds >= duration) pause();
      else frame = requestAnimationFrame(tick);
    }
    frame = requestAnimationFrame(tick);
  }, options);

  seek.addEventListener('input', () => {
    pause();
    position(seek.valueAsNumber);
    sample(seek.valueAsNumber);
  }, options);

  function focusAt(target: Pose) {
    pause();
    position(0);
    setZoom(target.z > 1);
    const start = performance.now();
    const from = pose;
    function tick(now: number) {
      const next = transition(from, target, Math.max(0, now - start) / 1000);
      draw(next);
      if (next !== target) frame = requestAnimationFrame(tick);
      else live.textContent = zoomed ? 'Zoomed in to 2×' : 'Full frame';
    }
    tick(start);
  }

  well.addEventListener('click', (event) => {
    if (zoomed) return focusAt(wide);
    if (!event.detail) return focusAt(closeUp((column + 0.5) / 3, (row + 0.5) / 3));
    const rect = well.getBoundingClientRect();
    focusAt(closeUp((event.clientX - rect.left) / rect.width, (event.clientY - rect.top) / rect.height));
  }, options);

  well.addEventListener('keydown', (event) => {
    switch (event.key) {
      case 'ArrowLeft': column = Math.max(0, column - 1); break;
      case 'ArrowRight': column = Math.min(2, column + 1); break;
      case 'ArrowUp': row = Math.max(0, row - 1); break;
      case 'ArrowDown': row = Math.min(2, row + 1); break;
      case 'Escape': focusAt(wide); break;
      default: return;
    }
    event.preventDefault();
    reticle.style.left = `${(column + 0.5) * 100 / 3}%`;
    reticle.style.top = `${(row + 0.5) * 100 / 3}%`;
  }, options);

  root.querySelector('[data-open-film]')?.addEventListener('click', pause, options);
  const visibility = new IntersectionObserver(([entry]) => {
    if (!entry.isIntersecting) pause();
  });
  visibility.observe(root);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) pause();
  }, options);
  window.addEventListener('pagehide', (event) => {
    pause();
    if (event.persisted) return;
    resize.disconnect();
    visibility.disconnect();
    events.abort();
  }, options);
}
