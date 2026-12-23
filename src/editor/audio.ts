// Editor audio: the clip's recorded tracks, their waveforms, and preview playback.
//
// The playhead runs in source time: it jumps over cuts, races through sped-up spans and
// loops. Rather than scheduling all of that ahead of time, playback follows the playhead.
// While it moves at 1x through audible time, each track plays from wherever the playhead
// is; in a sped-up span the tracks stop (the export mutes those spans too); and whenever
// the playhead and the audio disagree by more than a blink (a seek, a cut jump, a loop,
// a rate change) the track restarts at the right spot.
//
// Voice clean-up (noise removal, even volume) changes the audio itself: the engine
// processes the track on demand, so toggling it (or undoing a toggle) re-fetches that
// track while the old one keeps playing.
import { createMemo, createSignal, onCleanup } from "solid-js";
import { invoke } from "../bridge";
import { t } from "../i18n";
import type { AudioKind, AudioTrack } from "../types";

/** Waveform resolution: peak buckets per second of audio. */
export const PEAK_RATE = 100;
/** Playhead/audio disagreement that triggers a restart, in seconds. */
const RESYNC = 0.12;

export interface TrackData {
  buffer: AudioBuffer;
  /** Peak absolute level per 1/PEAK_RATE s, 0..1. */
  peaks: Float32Array;
  /** RMS energy level per 1/PEAK_RATE s, 0..1 (for studio two-tone waveform bars). */
  rms: Float32Array;
}

interface Voice {
  gain: GainNode;
  src: AudioBufferSourceNode | null;
  /** Context time and buffer position (s) the current source started at. */
  startCtx: number;
  startPos: number;
  rate: number;
}

/** Samples scanned before the interface gets a turn: a few milliseconds of work. */
const WAVEFORM_CHUNK = 1 << 20;

/** Peak and RMS levels per bucket across all channels in a single pass. An hour of audio is
 *  hundreds of millions of samples, so it is scanned in pieces that leave the app responsive. */
export async function computeWaveform(buf: AudioBuffer): Promise<{ peaks: Float32Array; rms: Float32Array }> {
  const n = Math.max(1, Math.ceil(buf.duration * PEAK_RATE));
  const peaks = new Float32Array(n);
  const sumSq = new Float32Array(n);
  const counts = new Uint32Array(n);
  const per = buf.sampleRate / PEAK_RATE;
  for (let c = 0; c < buf.numberOfChannels; c++) {
    const ch = buf.getChannelData(c);
    for (let i = 0; i < ch.length; i++) {
      if (i > 0 && i % WAVEFORM_CHUNK === 0) await new Promise((r) => setTimeout(r));
      const b = Math.min(n - 1, Math.floor(i / per));
      const v = Math.abs(ch[i]);
      if (v > peaks[b]) peaks[b] = v;
      sumSq[b] += v * v;
      counts[b]++;
    }
  }
  const rms = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    rms[i] = counts[i] > 0 ? Math.sqrt(sumSq[i] / counts[i]) : 0;
  }
  return { peaks, rms };
}

export const trackLabel = (k: AudioKind) => (k === "mic" ? t("Microphone") : t("System sound"));
export const effectiveGain = (t: AudioTrack) => (t.muted ? 0 : Math.max(0, Math.min(4, t.gain)));
/** Which processed version of a track plays (older engines send no clean-up fields). */
const version = (t: AudioTrack) => `${t.denoise ? "d" : ""}${t.level ? "l" : ""}`;

export function createAudio(opts: { onEdit: () => void; onError: (e: unknown) => void }) {
  const [tracks, setTracks] = createSignal<AudioTrack[]>([]);
  const [data, setData] = createSignal<Partial<Record<AudioKind, TrackData>>>({});
  /** Tracks being re-processed after a clean-up change. */
  const [cleaning, setCleaning] = createSignal<Partial<Record<AudioKind, boolean>>>({});
  let ctx: AudioContext | null = null;
  const voices = new Map<AudioKind, Voice>();
  let gen = 0;
  /** Latest re-fetch per track, so a stale one never lands over a newer one. */
  const refetches = new Map<AudioKind, number>();

  const context = (): AudioContext | null => {
    if (ctx) return ctx;
    try {
      ctx = new AudioContext();
    } catch {
      ctx = null; // no audio output available: the editor stays silent
    }
    return ctx;
  };

  const stopVoice = (v: Voice) => {
    if (!v.src) return;
    try {
      v.src.stop();
    } catch {
      /* already stopped */
    }
    v.src.disconnect();
    v.src = null;
  };
  const stop = () => {
    for (const v of voices.values()) stopVoice(v);
  };

  const onVisibility = () => {
    if (document.hidden) stop();
  };
  document.addEventListener("visibilitychange", onVisibility);
  onCleanup(() => {
    gen++;
    refetches.clear();
    stop();
    voices.clear();
    document.removeEventListener("visibilitychange", onVisibility);
    if (ctx) {
      void ctx.close().catch(() => undefined);
      ctx = null;
    }
  });

  /** Fetch and decode a track as it plays now; `null` if it can't be read. */
  const fetchTrack = async (c: AudioContext, kind: AudioKind): Promise<TrackData | null> => {
    try {
      const bytes = await invoke<ArrayBuffer>("audio_track", { kind });
      const buffer = await c.decodeAudioData(bytes);
      const { peaks, rms } = await computeWaveform(buffer);
      return { buffer, peaks, rms };
    } catch {
      return null;
    }
  };

  /** Load a freshly opened clip's tracks (decoding each WAV once). */
  const load = async (list: AudioTrack[]) => {
    const g = ++gen;
    refetches.clear();
    stop();
    setTracks(list);
    setData({});
    setCleaning({});
    const c = context();
    if (!c) return;
    await Promise.all(
      list.map(async (t) => {
        const before = refetches.get(t.kind) ?? 0;
        const d = await fetchTrack(c, t.kind);
        if (g !== gen) return;
        // An unreadable track's lane stays empty and it plays nothing. One whose clean-up was
        // switched while this loaded is being fetched again: that is the one to keep.
        if (d && (refetches.get(t.kind) ?? 0) === before) setData((m) => ({ ...m, [t.kind]: d }));
      }),
    );
  };

  /** Re-fetch one track after its clean-up changed. The current audio keeps playing until
   * the processed one is ready; if processing fails, it simply stays. */
  const refetch = async (kind: AudioKind) => {
    const c = context();
    if (!c) return;
    const g = gen;
    const mine = (refetches.get(kind) ?? 0) + 1;
    refetches.set(kind, mine);
    setCleaning((m) => ({ ...m, [kind]: true }));
    const d = await fetchTrack(c, kind);
    if (g !== gen || refetches.get(kind) !== mine) return;
    setCleaning((m) => ({ ...m, [kind]: false }));
    if (!d) {
      opts.onError(t("Vuoom couldn't process that track. It plays as it was recorded."));
      return;
    }
    // Restart the voice on the next sync, from the new buffer.
    const v = voices.get(kind);
    if (v) stopVoice(v);
    setData((m) => ({ ...m, [kind]: d }));
  };

  const unload = () => {
    gen++;
    refetches.clear();
    stop();
    setTracks([]);
    setData({});
    setCleaning({});
  };

  /** Adopt the engine's track settings (after undo/redo or a clip-state refresh). */
  const adopt = (list: AudioTrack[]) => {
    const same = list.length === tracks().length && list.every((t, i) => t.kind === tracks()[i]?.kind);
    if (!same) {
      void load(list);
      return;
    }
    const before = tracks();
    setTracks(list);
    for (const t of list) {
      const v = voices.get(t.kind);
      if (v) v.gain.gain.value = effectiveGain(t);
      const prev = before.find((p) => p.kind === t.kind);
      if (prev && version(prev) !== version(t)) void refetch(t.kind);
    }
  };

  const audible = createMemo(() => tracks().some(tr => effectiveGain(tr) > 0 && !!data()[tr.kind]));
  const clock = () => audible() && ctx?.state === "running" ? ctx.currentTime : null;
  let resuming: Promise<void> | null = null;
  const prime = () => {
    if (!tracks().some(tr => effectiveGain(tr) > 0) || document.hidden) return;
    const c = context();
    if (c?.state !== "suspended" || resuming) return;
    resuming = c.resume().catch(() => undefined).finally(() => { resuming = null; });
  };

  /**
   * Keep playback in step with the playhead. `t` is the playhead (source seconds), `speed`
   * the clip's speed factor there and `rate` the preview rate.
   */
  const sync = (playing: boolean, t: number, speed: number, rate: number, boundary: number, restart: boolean) => {
    if (!playing || document.hidden || Math.abs(speed - 1) > 1e-6 || !audible()) {
      stop();
      return;
    }
    const c = context();
    if (!c) return;
    // A suspended context's clock stands still; scheduling against it would restart every
    // track each frame. Ask it to run and pick up on a later tick.
    if (c.state !== "running") {
      prime();
      return;
    }
    for (const tr of tracks()) {
      const d = data()[tr.kind];
      if (!d) continue;
      let v = voices.get(tr.kind);
      if (!v) {
        const gain = c.createGain();
        gain.connect(c.destination);
        v = { gain, src: null, startCtx: 0, startPos: 0, rate: 1 };
        voices.set(tr.kind, v);
      }
      v.gain.gain.value = effectiveGain(tr);
      const pos = t - tr.offset;
      const heard = v.src ? v.startPos + (c.currentTime - v.startCtx) * v.rate : Number.NaN;
      if (!restart && v.src && v.rate === rate && Math.abs(heard - pos) <= RESYNC) continue;
      stopVoice(v);
      const length = Math.min(d.buffer.duration, boundary - tr.offset) - Math.max(0, pos);
      if (length <= 0 || effectiveGain(tr) === 0) continue;
      const src = c.createBufferSource();
      src.buffer = d.buffer;
      src.playbackRate.value = rate;
      src.connect(v.gain);
      // Before the track's first sample: start it late instead of mid-buffer.
      src.start(c.currentTime + Math.max(0, -pos) / rate, Math.max(0, pos), length);
      v.src = src;
      v.startCtx = c.currentTime;
      v.startPos = pos;
      v.rate = rate;
    }
  };

  const update = async (kind: AudioKind, patch: Partial<Pick<AudioTrack, "gain" | "muted">>) => {
    const cur = tracks().find((t) => t.kind === kind);
    if (!cur) return;
    const next = { ...cur, ...patch };
    setTracks(tracks().map((t) => (t.kind === kind ? next : t)));
    const v = voices.get(kind);
    if (v) v.gain.gain.value = effectiveGain(next);
    opts.onEdit();
    try {
      await invoke("set_audio_track", { kind, gain: next.gain, muted: next.muted });
    } catch (e) {
      // The export would keep the old setting, so the switch and the sound go back to it too,
      // unless it has been changed again since.
      if (tracks().find((t) => t.kind === kind) !== next) return;
      setTracks(tracks().map((t) => (t.kind === kind ? cur : t)));
      if (v) v.gain.gain.value = effectiveGain(cur);
      opts.onError(e);
    }
  };

  /** Turn a track's voice clean-up on or off, then fetch the processed audio. */
  const setCleanup = async (kind: AudioKind, patch: Partial<Pick<AudioTrack, "denoise" | "level">>) => {
    const cur = tracks().find((t) => t.kind === kind);
    if (!cur) return;
    const next = { ...cur, ...patch };
    setTracks(tracks().map((t) => (t.kind === kind ? next : t)));
    try {
      await invoke("set_audio_cleanup", { kind, denoise: !!next.denoise, level: !!next.level });
    } catch (e) {
      // Without the engine the audio can't change, so neither does the switch.
      setTracks(tracks().map((t) => (t.kind === kind ? cur : t)));
      opts.onError(e);
      return;
    }
    opts.onEdit();
    await refetch(kind);
  };

  return {
    tracks,
    data,
    cleaning,
    hasAudio: () => tracks().length > 0,
    load,
    unload,
    adopt,
    sync,
    stop,
    /** Wake the audio output from a user gesture (the Play click), per autoplay rules. */
    prime,
    clock,
    setGain: (kind: AudioKind, gain: number) => update(kind, { gain }),
    toggleMute: (kind: AudioKind) => {
      const t = tracks().find((x) => x.kind === kind);
      if (t) void update(kind, { muted: !t.muted });
    },
    setDenoise: (kind: AudioKind, on: boolean) => setCleanup(kind, { denoise: on }),
    setLevel: (kind: AudioKind, on: boolean) => setCleanup(kind, { level: on }),
  };
}

export type EditorAudio = ReturnType<typeof createAudio>;
