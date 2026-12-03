// One audio track's waveform across the timeline. Bars scale with the track's volume, and
// everything that won't be heard is drawn faint: cuts, the trimmed-off ends, sped-up spans
// (they play silent) and the whole track when it's muted.
import { createEffect, onCleanup, onMount } from "solid-js";
import { PEAK_RATE, effectiveGain, type TrackData } from "../editor/audio";
import type { AudioTrack, SpeedRegion, Trim } from "../types";

/** Widest backing canvas; deeper timeline zoom stretches it (browsers cap canvas size). */
const MAX_W = 8192;
/** Extra horizontal CSS px rendered beyond the scroll viewport to keep scrolling seamless. */
const OVERSCAN_PX = 160;

export default function Waveform(props: {
  data: TrackData | undefined;
  track: AudioTrack;
  duration: number;
  trim: Trim | null;
  cuts: Trim[];
  speed: SpeedRegion[];
  /** Any value that changes with the theme, so colors are re-read. */
  theme: unknown;
  /** Timeline horizontal scroll offset (CSS px) for visible-slice rendering when zoomed. */
  scrollLeft?: number;
  /** Timeline viewport width (CSS px) for visible-slice rendering when zoomed. */
  viewportWidth?: number;
}) {
  let canvas!: HTMLCanvasElement;
  let widthPx = 0;
  let heightPx = 0;
  let raf = 0;
  let cachedColors: { live: string; faint: string } | null = null;

  const resolveColors = () => {
    if (!cachedColors) {
      const css = getComputedStyle(canvas);
      cachedColors = {
        live: css.getPropertyValue("--t-audio").trim() || "currentColor",
        faint: css.getPropertyValue("--line-strong").trim() || "currentColor",
      };
    }
    return cachedColors;
  };

  const draw = () => {
    const d = props.data;
    const ctx = canvas.getContext("2d");
    if (!ctx || widthPx <= 0 || heightPx <= 0) return;
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    const w = Math.max(1, Math.min(MAX_W, Math.round(widthPx * dpr)));
    const h = Math.max(1, Math.round(heightPx * dpr));
    if (canvas.width !== w) canvas.width = w;
    if (canvas.height !== h) canvas.height = h;
    ctx.clearRect(0, 0, w, h);
    const dur = props.duration;
    if (dur <= 0) return;

    const { live, faint } = resolveColors();

    if (!d) {
      // Static calm baseline while audio peaks are still decoding (zero shimmer).
      const bh = Math.max(1, Math.round(dpr));
      ctx.fillStyle = faint;
      ctx.globalAlpha = 0.45;
      ctx.fillRect(0, Math.round(h / 2 - bh / 2), w, bh);
      ctx.globalAlpha = 1;
      return;
    }
    const gain = effectiveGain(props.track);
    const muted = gain === 0;
    const t0 = props.trim?.start ?? 0;
    const t1 = props.trim?.end ?? dur;
    const heard = (t: number) =>
      !muted &&
      t >= t0 &&
      t <= t1 &&
      !props.cuts.some((c) => t >= c.start && t < c.end) &&
      !props.speed.some((r) => t >= r.start && t < r.end && r.factor !== 1);

    const peaks = d.peaks;
    const mid = h / 2;
    const bar = Math.max(2, Math.round(2 * dpr));
    const step = bar + Math.max(1, Math.round(dpr));
    // When zoomed wider than the timeline viewport, only draw the visible horizontal slice
    // (snapped to `step` boundaries so bars never shimmer horizontally while scrolling).
    let xStart = 0;
    let xEnd = w;
    const viewW = props.viewportWidth ?? 0;
    if (viewW > 0 && widthPx > viewW + 1) {
      const scroll = Math.max(0, props.scrollLeft ?? 0);
      const scaleX = w / widthPx;
      xStart = Math.max(0, Math.floor(((scroll - OVERSCAN_PX) * scaleX) / step) * step);
      xEnd = Math.min(w, Math.ceil(((scroll + viewW + OVERSCAN_PX) * scaleX) / step) * step);
    }
    // Unmuted bars show the volume setting; muted ones keep their shape so the lane
    // still reads as speech.
    const scale = muted ? 1 : Math.min(gain, 2.5);
    let lastLive: boolean | null = null;
    for (let x = xStart; x < xEnd; x += step) {
      const ta = (x / w) * dur;
      const tb = ((x + step) / w) * dur;
      const a = Math.floor((ta - props.track.offset) * PEAK_RATE);
      const b = Math.ceil((tb - props.track.offset) * PEAK_RATE);
      let peak = 0;
      for (let i = Math.max(0, a); i < Math.min(peaks.length, b); i++) peak = Math.max(peak, peaks[i]);
      if (peak <= 0.002) continue;
      // Perceptual scale: quiet speech stays visible next to loud peaks.
      const amp = Math.min(1, Math.sqrt(Math.min(1, peak * scale)));
      const isLive = heard((ta + tb) / 2);
      if (isLive !== lastLive) {
        ctx.fillStyle = isLive ? live : faint;
        lastLive = isLive;
      }
      const bh = Math.max(bar, amp * (h - 4 * dpr));
      ctx.fillRect(x, mid - bh / 2, bar, bh);
    }
  };

  const scheduleDraw = () => {
    if (raf) return;
    raf = requestAnimationFrame(() => {
      raf = 0;
      draw();
    });
  };

  onMount(() => {
    const ro = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      widthPx = rect ? rect.width : canvas.clientWidth;
      heightPx = rect ? rect.height : canvas.clientHeight;
      scheduleDraw();
    });
    ro.observe(canvas);
    const mo = new MutationObserver(() => {
      cachedColors = null;
      scheduleDraw();
    });
    mo.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme", "class", "style"],
    });
    onCleanup(() => {
      ro.disconnect();
      mo.disconnect();
      if (raf) {
        cancelAnimationFrame(raf);
        raf = 0;
      }
    });
  });

  createEffect(() => {
    void props.theme;
    cachedColors = null;
    scheduleDraw();
  });

  createEffect(() => {
    // Track every input the drawing depends on.
    void [
      props.data,
      props.track,
      props.duration,
      props.trim,
      props.cuts,
      props.speed,
      props.scrollLeft,
      props.viewportWidth,
    ];
    scheduleDraw();
  });

  return <canvas class="tl-wave" ref={canvas} />;
}
