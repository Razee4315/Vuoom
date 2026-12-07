// One audio track's waveform across the timeline. Uses a viewport-sized HiDPI backing
// canvas positioned with translate3d so deep timeline zoom stays razor sharp with bounded
// memory. Bars anchor to absolute source time (zero swim while scrolling), render two-tone
// (RMS body + subtle rounded peak tips), and dim inside cuts, trim tails, speed-ups, or mute.
import { createEffect, createSignal, onCleanup, onMount } from "solid-js";
import { PEAK_RATE, effectiveGain, type TrackData } from "../editor/audio";
import { timelineMap } from "../geometry";
import type { AudioTrack, SpeedRegion, Trim } from "../types";

/** Maximum backing canvas width in device pixels (guards ultra-wide displays). */
const MAX_BACKING_W = 8192;
/** Extra horizontal CSS px rendered beyond each edge of the viewport for seamless scrolling. */
const OVERSCAN_PX = 240;
/** Bar geometry in CSS px (anchored to absolute source time). */
const BAR_CSS = 2;
const STEP_CSS = 3;

function addPill(path: Path2D, x: number, y: number, w: number, h: number): void {
  const r = Math.min(w * 0.5, h * 0.5);
  if (typeof path.roundRect === "function") {
    path.roundRect(x, y, w, h, r);
    return;
  }
  path.moveTo(x + r, y);
  path.arcTo(x + w, y, x + w, y + h, r);
  path.arcTo(x + w, y + h, x, y + h, r);
  path.arcTo(x, y + h, x, y, r);
  path.arcTo(x, y, x + w, y, r);
  path.closePath();
}

export default function Waveform(props: {
  data: TrackData | undefined;
  track: AudioTrack;
  duration: number;
  trim: Trim | null;
  cuts: Trim[];
  speed: SpeedRegion[];
  /** Any value that changes with the theme, so colors are re-read. */
  theme: unknown;
  /** Timeline horizontal scroll offset (CSS px) for viewport-sized rendering when zoomed. */
  scrollLeft?: number;
  /** Timeline viewport width (CSS px) for viewport-sized rendering when zoomed. */
  viewportWidth?: number;
}) {
  let canvas!: HTMLCanvasElement;
  let trackWidthPx = 0;
  let heightPx = 0;
  let raf = 0;
  let dirty = true;
  let renderedStart = -1;
  let renderedEnd = -1;
  let cachedColors: { live: string; faint: string } | null = null;
  const [dpr, setDpr] = createSignal(Math.min(3, Math.max(1, window.devicePixelRatio || 1)));

  // Re-render crisply when moving the window between displays with different scale factors.
  createEffect(() => {
    const cur = dpr();
    if (typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia(`(resolution: ${cur}dppx)`);
    const onChange = () => setDpr(Math.min(3, Math.max(1, window.devicePixelRatio || 1)));
    mq.addEventListener("change", onChange);
    onCleanup(() => mq.removeEventListener("change", onChange));
  });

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
    if (document.hidden || trackWidthPx <= 0 || heightPx <= 0) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const viewW = props.viewportWidth ?? 0;
    const scroll = Math.max(0, props.scrollLeft ?? 0);
    let sliceStart = 0;
    let sliceEnd = trackWidthPx;
    if (viewW > 0 && trackWidthPx > viewW + 1) {
      sliceStart = Math.max(0, Math.floor(scroll - OVERSCAN_PX));
      sliceEnd = Math.min(trackWidthPx, Math.ceil(scroll + viewW + OVERSCAN_PX));
      if (sliceEnd <= sliceStart) {
        sliceStart = Math.max(0, Math.floor(trackWidthPx - Math.min(trackWidthPx, viewW + OVERSCAN_PX)));
        sliceEnd = trackWidthPx;
      }
    }
    const sliceW = Math.max(1, sliceEnd - sliceStart);

    // Position the viewport-sized canvas inside the track via compositor transform.
    canvas.style.width = `${sliceW}px`;
    canvas.style.transform = `translate3d(${sliceStart}px, 0, 0)`;

    const scaleDpr = dpr();
    const backW = Math.max(1, Math.min(MAX_BACKING_W, Math.round(sliceW * scaleDpr)));
    const backH = Math.max(1, Math.round(heightPx * scaleDpr));
    if (canvas.width !== backW) canvas.width = backW;
    if (canvas.height !== backH) canvas.height = backH;
    ctx.clearRect(0, 0, backW, backH);

    renderedStart = sliceStart;
    renderedEnd = sliceEnd;
    dirty = false;

    const dur = props.duration;
    if (dur <= 0) return;

    const { live, faint } = resolveColors();
    const sx = backW / sliceW;
    const sy = backH / heightPx;
    const mid = backH * 0.5;
    const d = props.data;

    if (!d) {
      // Static calm baseline while audio peaks are still decoding (zero shimmer).
      const bh = Math.max(1, Math.round(sy));
      ctx.fillStyle = faint;
      ctx.globalAlpha = 0.45;
      ctx.fillRect(0, Math.round(mid - bh * 0.5), backW, bh);
      ctx.globalAlpha = 1;
      return;
    }

    // Subtle center baseline so quiet passages read cleanly across all 6 themes.
    const baseH = Math.max(1, Math.round(sy));
    ctx.fillStyle = faint;
    ctx.globalAlpha = 0.16;
    ctx.fillRect(0, Math.round(mid - baseH * 0.5), backW, baseH);

    const gain = effectiveGain(props.track);
    const muted = gain === 0;
    const scale = muted ? 1 : Math.min(gain, 2.5);
    const map = timelineMap(dur, props.trim, props.speed, props.cuts);
    const peaks = d.peaks;
    const rmsArr = d.rms;
    const offset = props.track.offset;

    const barW = Math.max(1.5, BAR_CSS * sx);
    const maxH = Math.max(barW, backH - 4 * sy);
    const totalBars = Math.ceil(trackWidthPx / STEP_CSS);
    const kStart = Math.max(0, Math.floor(sliceStart / STEP_CSS));
    const kEnd = Math.min(totalBars, Math.ceil(sliceEnd / STEP_CSS) + 1);

    const livePeak = new Path2D();
    const liveBody = new Path2D();
    const dimPeak = new Path2D();
    const dimBody = new Path2D();
    const cutPeak = new Path2D();
    const cutBody = new Path2D();
    let hasLive = false;
    let hasDim = false;
    let hasCut = false;

    for (let k = kStart; k < kEnd; k++) {
      const xCss = k * STEP_CSS;
      const x = (xCss - sliceStart) * sx;
      if (x + barW < 0 || x > backW) continue;

      const ta = (xCss / trackWidthPx) * dur;
      const tb = ((xCss + STEP_CSS) / trackWidthPx) * dur;
      const a = Math.max(0, Math.floor((ta - offset) * PEAK_RATE));
      const b = Math.min(peaks.length, Math.ceil((tb - offset) * PEAK_RATE));
      if (a >= b) continue;

      let peak = 0;
      let rmsSqSum = 0;
      let rmsCount = 0;
      for (let i = a; i < b; i++) {
        const p = peaks[i];
        if (p > peak) peak = p;
        if (rmsArr) {
          const r = rmsArr[i];
          rmsSqSum += r * r;
          rmsCount++;
        }
      }
      if (peak <= 0.002) continue;

      const rmsVal = rmsCount > 0 ? Math.sqrt(rmsSqSum / rmsCount) : peak * 0.62;
      // Perceptual curve: quiet speech stays readable beside loud transients.
      const peakAmp = Math.min(1, Math.sqrt(Math.min(1, peak * scale)));
      const rmsAmp = Math.min(peakAmp, Math.sqrt(Math.min(1, rmsVal * scale)));
      const peakH = Math.max(barW, peakAmp * maxH);
      const bodyH = Math.max(barW, Math.min(peakH, rmsAmp * maxH));

      const span = map.sourceSpan((ta + tb) * 0.5);
      const isCut = span?.factor === Number.POSITIVE_INFINITY;
      const isLive = !muted && !!span && Math.abs(span.factor - 1) <= 1e-6;

      if (isLive) {
        addPill(livePeak, x, mid - peakH * 0.5, barW, peakH);
        addPill(liveBody, x, mid - bodyH * 0.5, barW, bodyH);
        hasLive = true;
      } else if (isCut) {
        addPill(cutPeak, x, mid - peakH * 0.5, barW, peakH);
        addPill(cutBody, x, mid - bodyH * 0.5, barW, bodyH);
        hasCut = true;
      } else {
        addPill(dimPeak, x, mid - peakH * 0.5, barW, peakH);
        addPill(dimBody, x, mid - bodyH * 0.5, barW, bodyH);
        hasDim = true;
      }
    }

    if (hasCut) {
      ctx.fillStyle = faint;
      ctx.globalAlpha = 0.2;
      ctx.fill(cutPeak);
      ctx.globalAlpha = 0.36;
      ctx.fill(cutBody);
    }
    if (hasDim) {
      ctx.fillStyle = faint;
      ctx.globalAlpha = 0.3;
      ctx.fill(dimPeak);
      ctx.globalAlpha = 0.56;
      ctx.fill(dimBody);
    }
    if (hasLive) {
      ctx.fillStyle = live;
      ctx.globalAlpha = 0.38;
      ctx.fill(livePeak);
      ctx.globalAlpha = 0.94;
      ctx.fill(liveBody);
    }
    ctx.globalAlpha = 1;
  };

  const scheduleDraw = () => {
    if (document.hidden || raf) return;
    raf = requestAnimationFrame(() => {
      raf = 0;
      draw();
    });
  };

  onMount(() => {
    const host = canvas.parentElement ?? canvas;
    const ro = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      trackWidthPx = rect ? rect.width : host.clientWidth;
      heightPx = rect ? rect.height : host.clientHeight;
      dirty = true;
      scheduleDraw();
    });
    ro.observe(host);
    const mo = new MutationObserver(() => {
      cachedColors = null;
      dirty = true;
      scheduleDraw();
    });
    mo.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme", "class", "style"],
    });
    const onVisibility = () => {
      if (document.hidden) {
        if (raf) {
          cancelAnimationFrame(raf);
          raf = 0;
        }
      } else if (dirty) {
        scheduleDraw();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    onCleanup(() => {
      ro.disconnect();
      mo.disconnect();
      document.removeEventListener("visibilitychange", onVisibility);
      if (raf) {
        cancelAnimationFrame(raf);
        raf = 0;
      }
    });
  });

  createEffect(() => {
    void props.theme;
    cachedColors = null;
    dirty = true;
    scheduleDraw();
  });

  createEffect(() => {
    // Content, timeline edits, viewport resize, and DPR changes always redraw.
    void [props.data, props.track, props.duration, props.trim, props.cuts, props.speed, props.viewportWidth, dpr()];
    dirty = true;
    scheduleDraw();
  });

  createEffect(() => {
    // Scroll only redraws once the visible viewport leaves the rendered overscan window.
    const scroll = Math.max(0, props.scrollLeft ?? 0);
    if (dirty || trackWidthPx <= 0) {
      scheduleDraw();
      return;
    }
    const viewW = props.viewportWidth ?? trackWidthPx;
    if (viewW <= 0 || trackWidthPx <= viewW + 1) return;
    const visStart = Math.max(0, Math.min(trackWidthPx, scroll));
    const visEnd = Math.min(trackWidthPx, visStart + viewW);
    if (renderedStart < 0 || visStart < renderedStart || visEnd > renderedEnd) {
      dirty = true;
      scheduleDraw();
    }
  });

  return <canvas class="tl-wave" ref={canvas} />;
}
