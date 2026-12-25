// The editor store: every signal, derived getter and action behind the Vuoom editor.
// Created once by <App/> and handed to the UI through EditorContext (see context.ts), so
// the components under src/components render and dispatch without owning any state.
//
// This is the logic that used to live inline in App.tsx, moved verbatim where possible;
// DOM refs are now registered through the `refs` setters at the bottom.
import { batch, createMemo, createSelector, createSignal, createEffect, onMount, onCleanup, untrack } from "solid-js";
import { invoke, isMock, open, openUrl, ask, askToSave, check, markCleanExit, relaunch, type Update } from "../bridge";
import { locale, t } from "../i18n";
import { pickSavePath } from "../saveDir";
import {
  applyTheme,
  hasThemeQueryOverride,
  initialTheme,
  previewTheme,
  resolveTheme,
  type ThemePrefId,
  watchSystemTheme,
  watchWindowFocus,
} from "../themes";
import { createPreviewClient } from "../preview";
import { createAudio } from "./audio";
import { createCaptions } from "./captions";
import { LINE_HEIGHT, textBox } from "./textMetrics";
import { PEN_LOOKS, isMarker, mapStroke, simplify, smooth, strokeBox, strokeDist } from "./strokes";
import { pushAudioChoice } from "../components/AudioControls";
import { pushCameraChoice } from "../components/CameraControls";
import { pushTakeDefaults } from "../takeDefaults";
import { pushCursorMode } from "../cursorMode";
import { pushHotkeys, RECORD_KEYS } from "../hotkeys";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { PickableWindow } from "../components/WindowPicker";
import { IDLE, PENDING, ownsScreen, type RecordFlow, type RecordTarget, type WindowPick } from "./recordFlow";
import { ensureScreenAccess } from "../permissions";
import { toast } from "../ui";
import { createSyncSlot, createPointerFrame, syncSlotsDrained } from "../sync";
import { arrowCtrl } from "../EditorPrimitives";
import { clamp01, distToCurve, keepWithin, rangeOpacity, timelineMap, v2, zoomFrame } from "../geometry";
import { fileStem } from "../fileName";
import { controlTakesKey, inTextField, shortcutCode } from "../keys";
import { baseName, fmt, fmtBytes, friendlyError, hexRgb } from "../format";
import { CROP_KEY, TOOL_KEYS } from "../shortcuts";
import { layout, prefs } from "../prefs";
import type {
  AnnotationSet,
  ArrowAnn,
  BoxAnn,
  CameraOverlay,
  Caption,
  ClickStyle,
  ClipState,
  CropRect,
  CursorStyle,
  FrameInfo,
  DisplayInfo,
  WindowInfo,
  Color,
  Drag,
  Kind,
  PointerLook,
  PointerPicture,
  RecordingSummary,
  Selection,
  SpeedRegion,
  StrokeAnn,
  TextAnn,
  TimeRange,
  Tool,
  Trim,
  Vec2,
  ZoomSeg,
  ZoomStyle,
} from "../types";
import { isMac, mod } from "../platform";

/** A box's name, after the tool that makes it: Hide, Highlight (a see-through fill) or Shape. */
function boxLabel(b: BoxAnn): string {
  if (b.shape === "Mask") return t("Hidden area");
  if (b.shape === "Spotlight") return t("Spotlight");
  if (b.shape === "Ellipse") return t("Ellipse");
  if (b.filled && (b.color.a ?? 1) < 0.6) return t("Highlight");
  return t("Box");
}

/** Any one annotation. */
type AnyAnn = TextAnn | ArrowAnn | BoxAnn | StrokeAnn;
/** Where each kind lives in the annotation set. */
/** With Shift held, a drag being drawn keeps to a clean angle or shape: arrows to steps of 45
 *  degrees, boxes to squares (on the screen, not in the frame's stretched 0..1 space). */
function constrained(mode: string, start: Vec2, cur: Vec2, shift: boolean, aspect: number): Vec2 {
  if (!shift) return cur;
  const dx = (cur.x - start.x) * aspect;
  const dy = cur.y - start.y;
  if (mode === "create-arrow") {
    const step = Math.PI / 4;
    const a = Math.round(Math.atan2(dy, dx) / step) * step;
    const len = Math.hypot(dx, dy);
    return { x: start.x + (Math.cos(a) * len) / aspect, y: start.y + Math.sin(a) * len };
  }
  if (mode === "create-box" || mode === "create-ellipse" || mode === "create-highlight") {
    const side = Math.max(Math.abs(dx), Math.abs(dy));
    return { x: start.x + (Math.sign(dx || 1) * side) / aspect, y: start.y + Math.sign(dy || 1) * side };
  }
  return cur;
}

const LIST = { text: "texts", arrow: "arrows", box: "highlights", stroke: "strokes" } as const;

/** An annotation's geometry moved by (`dx`, `dy`), kept on the canvas. An arrow and a pen
 *  stroke move as one piece: clamping their points one by one would squash them against the
 *  edge. */
function movedGeom(kind: Kind, g: number[], dx: number, dy: number): number[] {
  if (kind === "arrow") {
    const x = keepWithin(dx, Math.min(g[0], g[2]), Math.max(g[0], g[2]));
    const y = keepWithin(dy, Math.min(g[1], g[3]), Math.max(g[1], g[3]));
    return [g[0] + x, g[1] + y, g[2] + x, g[3] + y];
  }
  if (kind === "stroke") {
    return [g[0] + keepWithin(dx, g[0], g[0] + g[2]), g[1] + keepWithin(dy, g[1], g[1] + g[3]), g[2], g[3]];
  }
  return [clamp01(g[0] + dx), clamp01(g[1] + dy), ...g.slice(2)];
}

/** Where the segment now spanning `start`..`end` sits in `list` (engine lists re-sort and may
 *  nudge what they were given), or null when there is none. */
function segmentAt(list: Trim[], start: number, end: number): number | null {
  let best: number | null = null;
  let off = 0.5;
  list.forEach((s, i) => {
    const d = Math.abs(s.start - Math.min(start, end)) + Math.abs(s.end - Math.max(start, end));
    if (d < off) {
      best = i;
      off = d;
    }
  });
  return best;
}
/** The segment `next` has and `prev` hadn't: the one just added, wherever there was room. */
function addedSegment(prev: Trim[], next: Trim[]): number | null {
  const i = next.findIndex((s) => !prev.some((p) => p.start === s.start && p.end === s.end));
  return i >= 0 ? i : null;
}

export function createEditor() {
  const [tool, setTool] = createSignal<Tool>("select");
  // When locked, a drawing tool stays active after creating an element (draw several in a
  // row); when unlocked (default) we fall back to Select so the new element is editable.
  const [toolLock, setToolLock] = createSignal(false);
  // Tool-rail gestures. Single-click just arms a tool (one-shot by default); double-clicking a
  // drawing tool also turns lock on, the discoverable "draw several" gesture. Lock is a sticky
  // user preference, a single click never silently clears it.
  const pickTool = (t: Tool) => setTool(t);
  const lockTool = (t: Tool) => {
    setTool(t);
    setToolLock(true);
  };
  const [status, setStatusRaw] = createSignal(t("Ready"));
  const [statusKind, setStatusKind] = createSignal<"ok" | "busy" | "error">("ok");
  const setStatus = (text: string, kind: "ok" | "busy" | "error" = "ok") => {
    setStatusKind(kind);
    setStatusRaw(text);
  };
  /** Report a failed action where the user will see it: a toast, and the status line for
   *  as long as nothing replaces it. `what` says what failed ("Save failed"). */
  const fail = (what: string, e: unknown, ttl?: number) => {
    const text = t("{what}: {why}", { what, why: friendlyError(e) });
    setStatus(text, "error");
    toast(text, "error", ttl);
  };
  const [projectName, setProjectName] = createSignal(t("Untitled"));
  // The .vuoom folder the loaded clip was opened from or last saved to: where Save writes.
  // `null` for a take that has never been saved.
  const [projectDir, setProjectDir] = createSignal<string | null>(null);
  const [editingText, setEditingText] = createSignal<number | null>(null);
  const [theme, setTheme] = createSignal<ThemePrefId>(initialTheme());
  const [resolvedTheme, setResolvedTheme] = createSignal(resolveTheme(theme()));
  createEffect(() => {
    const pref = theme();
    setResolvedTheme(resolveTheme(pref));
    if (pref === "system") {
      const stop = watchSystemTheme((r) => {
        setResolvedTheme(r);
        previewTheme("system");
      });
      onCleanup(stop);
    }
  });
  const [hasClip, setHasClip] = createSignal(false);
  // Increments whenever a different clip opens or closes so UI state scoped to one clip
  // (such as manual inspector tab lock) resets cleanly without reacting to edits.
  const [clipId, setClipId] = createSignal(0);
  // Output picture dimensions and recorded FPS reported by the engine (null until clip_state returns them).
  const [outSize, setOutSize] = createSignal<{ w: number; h: number } | null>(null);
  /** The recording's own size in pixels, whatever is cropped or framed. */
  const [sourceSize, setSourceSize] = createSignal<{ w: number; h: number } | null>(null);
  const [sourceFps, setSourceFps] = createSignal<number | null>(null);
  // True once the loaded clip has edits its project file doesn't hold (annotations, zooms,
  // trim, cuts, speed, frame, click/key overlays). Shown as the dot by the project name.
  // Set wherever an edit lands; cleared on load / save.
  const [dirty, setDirtyRaw] = createSignal(false);
  // Bumped on every edit; the autosave loop compares it with the last persisted version.
  let editVersion = 0;
  let persistedVersion = 0;
  // The edit version the last export rendered: those edits made it into a file.
  let exportedVersion = -1;
  const [undoDepth, setUndoDepth] = createSignal(0);
  const [redoDepth, setRedoDepth] = createSignal(0);
  // Not behind the crop editor: its draft would no longer match the clip.
  const canUndo = () => hasClip() && !cropEdit() && undoDepth() > 0;
  const canRedo = () => hasClip() && !cropEdit() && redoDepth() > 0;
  const setDirty = (v: boolean) => {
    if (v) {
      editVersion++;
      setUndoDepth((d) => d + 1);
      setRedoDepth(0);
    }
    setDirtyRaw(v);
  };
  /** What an export starting now will contain: this clip, with the edits made so far. */
  const exportRevision = () => ({ clip: clipId(), version: editVersion });
  /** An export finished: those edits are in a file. Anything changed since is still unsaved. */
  const markExported = (rev: { clip: number; version: number }) => {
    if (rev.clip === clipId()) exportedVersion = rev.version;
  };
  // An export is being written (the dialog says so): closing the window would cut it off.
  const [exporting, setExporting] = createSignal(false);
  /** Ask before an action replaces a clip whose edits are neither saved nor exported.
   *  Resolves true when there is nothing to lose or the user chose to go on. */
  const confirmDiscard = async (message: string, okLabel: string): Promise<boolean> => {
    // An export keeps a take, but not the edits of a project that has a file of its own.
    if (!hasClip() || !dirty() || (editVersion === exportedVersion && !projectDir())) return true;
    return (
      (await oneDialog(() =>
        ask(message, { title: t("Discard edits?"), kind: "warning", okLabel, cancelLabel: t("Cancel") }),
      )) ?? false
    );
  };
  const [duration, setDuration] = createSignal(0);
  const [playhead, setPlayhead] = createSignal(0);
  const [playing, setPlaying] = createSignal(false);
  const [looping, setLooping] = createSignal(prefs.loop());

  const [anns, setAnns] = createSignal<AnnotationSet>({ texts: [], arrows: [], highlights: [], strokes: [] });
  /** One annotation by kind and id. */
  const annOf = (kind: Kind, id: number): AnyAnn | undefined =>
    (anns()[LIST[kind]] as AnyAnn[]).find((a) => a.id === id);
  // The Pen tool's look for the next stroke: the pen or the marker, and its color and width.
  const [penLook, setPenLook] = createSignal({ marker: false, ...PEN_LOOKS.pen });
  // How the next arrow looks: the last one's color and weight.
  const [arrowLook, setArrowLook] = createSignal({ color: { r: 0.95, g: 0.25, b: 0.25, a: 1 }, thickness: 0.006 });
  // What the Shape tool draws next.
  const [shapeEllipse, setShapeEllipse] = createSignal(false);
  const [zooms, setZooms] = createSignal<ZoomSeg[]>([]);
  const [trim, setTrimState] = createSignal<Trim | null>(null);
  const [speed, setSpeed] = createSignal<SpeedRegion[]>([]);
  const [cuts, setCuts] = createSignal<Trim[]>([]);
  const [selZoom, setSelZoom] = createSignal<number | null>(null);
  const [selSpeed, setSelSpeed] = createSignal<number | null>(null);
  const [selCut, setSelCut] = createSignal<number | null>(null);
  /** The selected caption's id (captions are edited in the inspector, not on the canvas). */
  const [selCaption, setSelCaption] = createSignal<number | null>(null);
  const isEditingText = createSelector(editingText);
  const isZoomSelected = createSelector(selZoom);
  const isSpeedSelected = createSelector(selSpeed);
  const isCutSelected = createSelector(selCut);
  const isCaptionSelected = createSelector(selCaption);
  const [skimFactor, setSkimFactor] = createSignal(3);
  const [showClicks, setShowClicks] = createSignal(false);
  const [motionBlur, setMotionBlur] = createSignal(true);
  const [showKeys, setShowKeys] = createSignal(false);
  const [crop, setCrop] = createSignal<CropRect | null>(null);
  const [framePreset, setFramePreset] = createSignal("none");
  const [bgPreset, setBgPreset] = createSignal("");
  // Exact frame values (padding, corners, shadow, backdrop colors) for the fine controls.
  const [frameInfo, setFrameInfo] = createSignal<FrameInfo | null>(null);
  const [recoverable, setRecoverable] = createSignal<number | null>(null);
  const [selected, setSelected] = createSignal<Selection | null>(null);
  // Multi-selection foundation (annotations only). `selected` stays the PRIMARY / last-clicked
  // item so all single-selection code + the inspector keep working; `selExtra` holds the extra
  // members as "kind:id" keys. The full selection is primary + extras.
  const [selExtra, setSelExtra] = createSignal<Set<string>>(new Set());
  const selKey = (k: Kind, id: number) => `${k}:${id}`;
  const clearExtra = () => setSelExtra((prev) => (prev.size ? new Set<string>() : prev));
  const selectedKeys = createMemo<string | Set<string> | null>(() => {
    const s = selected();
    const extras = selExtra();
    if (!s && extras.size === 0) return null;
    if (extras.size === 0 && s) return selKey(s.kind, s.id);
    const all = new Set(extras);
    if (s) all.add(selKey(s.kind, s.id));
    return all;
  });
  const isSelectedKey = createSelector<string | Set<string> | null, string>(
    selectedKeys,
    (key, source) => (source === null ? false : typeof source === "string" ? source === key : source.has(key)),
  );
  const isSelected = (k: Kind, id: number) => isSelectedKey(selKey(k, id));
  const selectionAll = (): Selection[] => {
    const out: Selection[] = [];
    const s = selected();
    if (s) out.push(s);
    for (const key of selExtra()) {
      const [k, idStr] = key.split(":");
      out.push({ kind: k as Kind, id: Number(idStr) });
    }
    return out;
  };
  const selCount = () => selectionAll().length;
  // Whenever the primary clears, drop the extras too, this single effect covers every
  // setSelected(null) site (Escape, inspector ✕, undo/redo resync, new recording, delete…).
  createEffect(() => {
    if (selected() === null) clearExtra();
  });
  // Shift/Ctrl-click toggle: add X (promoting it to primary, demoting the old primary to an
  // extra) or remove X (promoting an extra when X was the primary). Annotations-only.
  const toggleSelect = (kind: Kind, id: number) => {
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    const s = selected();
    const key = selKey(kind, id);
    if (s && s.kind === kind && s.id === id) {
      const extras = new Set(selExtra());
      const first = extras.values().next().value as string | undefined;
      if (first) {
        extras.delete(first);
        const [k, idStr] = first.split(":");
        setSelExtra(extras);
        setSelected({ kind: k as Kind, id: Number(idStr) });
      } else {
        setSelected(null);
      }
      return;
    }
    const extras = new Set(selExtra());
    if (extras.has(key)) {
      extras.delete(key);
      setSelExtra(extras);
      return;
    }
    if (s) extras.add(selKey(s.kind, s.id));
    setSelExtra(extras);
    setSelected({ kind, id });
  };
  const [drag, setDrag] = createSignal<Drag>(null);
  // Temp ids (negative) for optimistic creations map to their in-flight engine promise;
  // anything that must act on a REAL engine id (empty-text delete, duplicate, copy)
  // awaits this first.
  const pendingTemp = new Map<number, Promise<number>>();
  // What a temp id became: an edit queued under it can still be on its way afterwards.
  const realIds = new Map<number, number>();
  const ensureRealId = async (id: number): Promise<number> => {
    if (id >= 0) return id;
    const p = pendingTemp.get(id);
    return realIds.get(id) ?? (p ? await p.catch(() => id) : id);
  };
  const [stage, setStage] = createSignal({ w: 1, h: 1 });
  const [frameAspect, setFrameAspect] = createSignal(16 / 9);
  // Pixel width of the timeline *viewport* (the outer .tl box), drives the fit-to-width
  // scale and the adaptive ruler ticks (kept in sync via a ResizeObserver in onMount).
  const [tlWidth, setTlWidth] = createSignal(800);
  // Timeline horizontal scale. null = fit-to-width (the default: the track exactly fills
  // the viewport, every position resolves in % of duration, identical to the old layout).
  // A number is a fixed px-per-second scale; the inner track grows wider than the viewport
  // and the wrapper scrolls. Ctrl+wheel / the +/−/Fit cluster drive it.
  const [tlScale, setTlScale] = createSignal<number | null>(null);
  // While an annotation is dragged on the canvas, the normalized x/y of an active
  // center/edge snap guide (or null). Drawn as crosshair lines on the overlay.
  const [snapX, setSnapX] = createSignal<number | null>(null);
  const [snapY, setSnapY] = createSignal<number | null>(null);
  const [showExport, setShowExport] = createSignal(false);
  // The record flow, one step at a time (see recordFlow.ts): which of the source picker,
  // the point-at-a-window overlay and the record overlay is up, with what it needs.
  const [recordFlow, setRecordFlow] = createSignal<RecordFlow>(IDLE);
  const recordStep = () => recordFlow().step;
  /** The source picker dialog is open. */
  const showSource = () => recordStep() === "choosing";
  // Zoom strength used by Ctrl+Shift+Z while recording, and for new zoom blocks.
  const zoomAmount = prefs.recordZoom;
  const setZoomAmount = (v: number) => prefs.recordZoom.set(v);
  // Auto-update, one step at a time: nothing found (yet), checking, a release ready to
  // install, or installing it (the app restarts at the end; a failed install is ready again).
  //   idle ⇄ checking ──found──▶ ready ⇄ installing ──▶ restart
  type UpdateFlow =
    | { step: "idle" }
    | { step: "checking" }
    | { step: "ready"; update: Update }
    | { step: "installing"; update: Update };
  const [updateFlow, setUpdateFlow] = createSignal<UpdateFlow>({ step: "idle" });
  /** The release ready to install, if one was found. */
  const update = (): Update | null => {
    const f = updateFlow();
    return f.step === "ready" || f.step === "installing" ? f.update : null;
  };
  const updating = () => updateFlow().step === "installing";
  const checkingUpdate = () => updateFlow().step === "checking";
  /** 0..1 while an update downloads, null otherwise (or while its size is unknown). */
  const [updateProgress, setUpdateProgress] = createSignal<number | null>(null);
  // The outcome of the last manual "Check for updates", shown under the button.
  const [updateNote, setUpdateNote] = createSignal<{ text: string; error?: boolean } | null>(null);
  // The GPU compositor failed at boot: preview and export are dead (recording to disk
  // still works). Drives a persistent, dismissible warning strip under the top bar.
  const [gpuLost, setGpuLost] = createSignal(false);
  /** Why the engine couldn't start: nothing can be recorded until Vuoom is restarted. */
  const [engineError, setEngineError] = createSignal<string | null>(null);
  // First-run onboarding: a one-time welcome card and a shortcut hint in the status bar.
  const [showWelcome, setShowWelcome] = createSignal(false);
  // Keyboard cheat-sheet modal (opened with "?").
  // Settings dialog: null = closed, else the open tab. "?" opens it on Shortcuts.
  type SettingsTab = "general" | "recording" | "editing" | "storage" | "shortcuts" | "about";
  const [settingsTab, setSettingsTab] = createSignal<SettingsTab | null>(null);
  const showShortcuts = () => settingsTab() !== null;
  const setShowShortcuts = (v: boolean | ((prev: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(showShortcuts()) : v;
    setSettingsTab(next ? "shortcuts" : null);
  };
  // Command palette (Ctrl+K).
  const [showPalette, setShowPalette] = createSignal(false);
  // Any dialog that owns the keyboard: editor accelerators stand down behind it.
  const isModal = () =>
    showExport() || showWelcome() || settingsTab() !== null || showPalette() || showSource() || busy() !== null;
  /** The keyboard belongs to something other than the editor: a dialog, the record flow, a
   *  loading veil, or a hotkey being typed in Settings. */
  const keysTaken = () =>
    isModal() || recordStep() !== "idle" || "hotkeyCapture" in document.documentElement.dataset;
  // Recovery-store disk usage, shown in the shortcuts panel. `null` until first probed.
  const [recoveryBytes, setRecoveryBytes] = createSignal<number | null>(null);
  const [clearingStorage, setClearingStorage] = createSignal(false);

  // ── recent projects (local) ─────────────────────────────────────────────────
  // A lightweight "pick up where you left off" grid for the empty state. Entries are
  // {dir, name, ts} recorded on every successful save/open, kept newest-first.
  interface Recent {
    dir: string;
    name: string;
    ts: number;
    /** Sharp aspect-preserving JPEG snapshot of the project frame, captured at save time. */
    thumb?: string;
    /** Clip duration in seconds (optional for legacy entries). */
    duration?: number;
    /** Output pixel dimensions (optional for legacy entries). */
    width?: number;
    height?: number;
  }
  const RECENTS_KEY = "vuoom-recents";
  const [recents, setRecents] = createSignal<Recent[]>([]);
  const saveRecents = (next: Recent[]) => {
    setRecents(next);
    try {
      localStorage.setItem(RECENTS_KEY, JSON.stringify(next));
    } catch {
      /* storage unavailable */
    }
  };
  const loadRecents = () => {
    try {
      const raw = localStorage.getItem(RECENTS_KEY);
      const list = raw ? (JSON.parse(raw) as Recent[]) : [];
      // Preserve user display names; only strip paths left behind by legacy builds.
      setRecents(
        Array.isArray(list)
          ? list
              .filter((r) => r?.dir)
              .slice(0, 6)
              .map((r) => {
                const rawName = (r.name || "").trim();
                const clean =
                  !rawName || /[\\/]/.test(rawName)
                    ? baseName(r.dir).replace(/\.vuoom$/i, "")
                    : rawName.replace(/\.vuoom$/i, "");
                return { ...r, name: clean || t("Untitled") };
              })
          : [],
      );
    } catch {
      setRecents([]);
    }
  };
  // Aspect-preserving HiDPI preview thumbnail for the Home library cards.
  const captureThumb = (): string | undefined => {
    try {
      if (!canvasEl || canvasEl.classList.contains("hidden") || canvasEl.width <= 0 || canvasEl.height <= 0) {
        return undefined;
      }
      const maxW = 360;
      const maxH = 202;
      const scale = Math.min(maxW / canvasEl.width, maxH / canvasEl.height, 1);
      const off = document.createElement("canvas");
      off.width = Math.max(1, Math.round(canvasEl.width * scale));
      off.height = Math.max(1, Math.round(canvasEl.height * scale));
      const ctx = off.getContext("2d");
      if (!ctx) return undefined;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";
      ctx.drawImage(canvasEl, 0, 0, off.width, off.height);
      return off.toDataURL("image/jpeg", 0.82);
    } catch {
      return undefined;
    }
  };
  const rememberRecent = (
    dir: string,
    thumb?: string,
    displayName?: string,
    clip = { duration: duration(), size: outSize() },
  ) => {
    const prev = recents().find((r) => r.dir === dir);
    const name =
      (displayName ?? "").trim() ||
      prev?.name ||
      baseName(dir).replace(/\.vuoom$/i, "") ||
      t("Untitled");
    const sz = clip.size;
    const next = [
      {
        dir,
        name,
        ts: Date.now(),
        thumb: thumb ?? prev?.thumb,
        duration: clip.duration > 0 ? clip.duration : prev?.duration,
        width: sz?.w ?? prev?.width,
        height: sz?.h ?? prev?.height,
      },
      ...recents().filter((r) => r.dir !== dir),
    ].slice(0, 6);
    saveRecents(next);
  };
  const removeRecent = (dir: string) => {
    saveRecents(recents().filter((r) => r.dir !== dir));
  };
  const [renamingProject, setRenamingProject] = createSignal(false);
  const requestRenameProject = () => {
    if (hasClip()) setRenamingProject(true);
  };
  let renameChain: Promise<void> = Promise.resolve();
  const commitProjectName = async (raw: string): Promise<boolean> => {
    const trimmed = raw.trim();
    if (!trimmed) return false;
    const prev = projectName();
    if (trimmed === prev) return true;
    setProjectName(trimmed);
    setDirty(true);
    const p = renameChain
      .then(() => invoke<string | null>("set_project_name", { name: trimmed }))
      .then(() => {
        const dir = projectDir();
        if (dir) {
          saveRecents(recents().map((r) => (r.dir === dir ? { ...r, name: trimmed } : r)));
        }
      })
      .catch((e) => {
        if (projectName() === trimmed) setProjectName(prev);
        fail(t("Rename failed"), e);
        throw e;
      });
    renameChain = p.catch(() => undefined);
    try {
      await p;
      return true;
    } catch {
      return false;
    }
  };
  const renameRecentProject = async (dir: string, raw: string): Promise<boolean> => {
    const trimmed = raw.trim();
    if (!trimmed) return false;
    const prev = recents().find((r) => r.dir === dir)?.name ?? "";
    if (trimmed === prev) return true;
    try {
      await invoke<string | null>("rename_project_bundle", { dir, name: trimmed });
      saveRecents(recents().map((r) => (r.dir === dir ? { ...r, name: trimmed } : r)));
      if (projectDir() === dir) setProjectName(trimmed);
      toast(t("Project renamed"), "success");
      return true;
    } catch (e) {
      fail(t("Rename failed"), e);
      return false;
    }
  };
  const [recentSearch, setRecentSearch] = createSignal("");
  // A slow job the whole app waits on (opening a project), for the screen to say so.
  const [busy, setBusy] = createSignal<string | null>(null);
  // One file dialog at a time: a double click would open two, one behind the other.
  let dialogOpen = false;
  const oneDialog = async <T,>(show: () => Promise<T | null>): Promise<T | null> => {
    if (dialogOpen) return null;
    dialogOpen = true;
    try {
      return await show();
    } finally {
      dialogOpen = false;
    }
  };

  // Open a project folder. A failed open leaves the current clip as it was; a folder that
  // is gone (moved or deleted) can be dropped from the recents grid.
  const openProjectAt = async (dir: string) => {
    if (busy() !== null) return;
    stopPlayback();
    setStatus(t("Opening project…"), "busy");
    setBusy(t("Opening project…"));
    try {
      await flushEdits();
      const summary = await invoke<RecordingSummary>("open_project_bundle", { dir });
      const fallbackName = baseName(dir).replace(/\.vuoom$/i, "") || t("Untitled");
      setProjectName(fallbackName);
      await loadFinishedClip(summary);
      setProjectDir(dir);
      rememberRecent(dir, undefined, projectName());
      void refreshRecoverable(); // the take that was open can be brought back now
      if (summary.warning) {
        setStatus(t("Project opened. {warning}", { warning: friendlyError(summary.warning) }));
        toast(t("Project opened. {warning}", { warning: friendlyError(summary.warning) }), "error", 9000);
      } else {
        setStatus(t("Project opened"));
        toast(t("Project opened"), "success");
      }
    } catch (e) {
      setBusy(null);
      fail(t("Could not open project"), e, 9000);
      if (!String(e).includes("no longer exists") || !recents().some((r) => r.dir === dir)) return;
      const remove = await ask(
        t("This project folder is gone. It may have been moved or deleted. Remove it from the recents list?"),
        { title: t("Project unavailable"), kind: "warning", okLabel: t("Remove"), cancelLabel: t("Keep") },
      );
      if (remove) removeRecent(dir);
    } finally {
      setBusy(null);
    }
  };
  const openDiscard = () => t("Open another project? Unsaved edits to the current clip will be discarded.");
  const openRecent = async (dir: string) => {
    if (await confirmDiscard(openDiscard(), t("Discard & open"))) await openProjectAt(dir);
  };
  const fmtAgo = (ts: number) => {
    const mins = Math.round((Date.now() - ts) / 60000);
    if (mins < 1) return t("just now");
    if (mins < 60) return t("{mins} min ago", { mins });
    const hrs = Math.round(mins / 60);
    if (hrs < 24) return t("{hrs} hr ago", { hrs });
    const days = Math.round(hrs / 24);
    return days === 1 ? t("yesterday") : t("{days} days ago", { days });
  };

  // ── timeline hover affordances ───────────────────────────────────────────────
  // A ghost playhead tracks the pointer across the whole track, and the zoom row shows a
  // ghost block with a + under the cursor; a plain click (not a drag-scrub) adds the zoom.
  // Click detection lives on the .tl pointer pair because pointer capture retargets
  // pointerup to the capturing element, so a child's click handler would never fire.
  // ALL pointermove work runs once per animation frame (createPointerFrame) and reads a
  // cached track rect: hovering used to hit-test + sort on every single pointer event.
  const [hoverT, setHoverT] = createSignal<number | null>(null);
  const [ghostT, setGhostT] = createSignal<number | null>(null);
  let tlDownX = -1;
  let tlDownY = -1;
  let tlDownInZoomLane = false;
  let tlMoved = false;
  const onTlHoverMove = (e: PointerEvent) => {
    if (tlDrag || zoomDrag() || speedDrag() || cutDrag() || !hasClip()) {
      setHoverT(null);
      setGhostT(null);
      return;
    }
    const t = tlTime(e);
    setHoverT(t);
    setGhostT(e.target instanceof Element && e.target.closest(".tl-zoomlane") ? t : null);
  };
  const onTlHoverLeave = () => {
    frameTl.cancel();
    setHoverT(null);
    setGhostT(null);
  };
  const onTlPointerMove = (e: PointerEvent) => {
    onTlHoverMove(e);
    if (tlDrag) {
      tlMoved = true;
      tlSeekFromEvent(e);
    }
  };
  // One frame-runner per gesture owner: events within a frame coalesce to the latest.
  const frameTl = createPointerFrame();
  const frameZoom = createPointerFrame();
  const frameSpeed = createPointerFrame();
  const frameCut = createPointerFrame();
  const frameCaption = createPointerFrame();
  const frameAnn = createPointerFrame();
  const frameTrim = createPointerFrame();
  const frameCanvas = createPointerFrame();
  const frameFocus = createPointerFrame();

  const preview = createPreviewClient();
  let canvasEl: HTMLCanvasElement | undefined;
  let stageEl: HTMLDivElement | undefined;

  const onContextMenu = (e: MouseEvent) => {
    if (!(e.target instanceof Element && e.target.closest("input, textarea, [contenteditable=true]"))) e.preventDefault();
  };
  const onDragStart = (e: DragEvent) => {
    if (!(e.target instanceof Element && e.target.closest("input, textarea, [contenteditable=true]"))) e.preventDefault();
  };
  let unwatchFocus: (() => void) | undefined;

  // Desktop-app hardening: this is a native app, not a website. Swallow the WebView2
  // browser chrome accelerators (Ctrl+J downloads, Ctrl+F find, Ctrl+R reload, F5, zoom
  // keys, Alt-nav, devtools chords) and map the useful ones to app actions instead.
  const BROWSER_CODES = new Set([
    "KeyJ", "KeyF", "KeyG", "KeyH", "KeyL", "KeyK", "KeyT", "KeyN",
    "KeyP", "KeyU", "KeyD", "KeyW", "Equal", "Minus", "Digit0",
  ]);
  const onGlobalKey = (e: KeyboardEvent) => {
    const inField = inTextField(e.target);
    const code = shortcutCode(e);
    // While a modal owns the screen, skip the editor accelerators (undo/save/export/…) so
    // they can't mutate the clip behind it, but still swallow browser chords further down.
    const modalOpen = keysTaken();
    // Undo / redo (Ctrl+Z, Ctrl+Shift+Z, Ctrl+Y), inputs keep their native undo.
    if (!modalOpen && mod(e) && !e.altKey && !inField && code === "KeyZ") {
      e.preventDefault();
      void (e.shiftKey ? doRedo() : doUndo());
      return;
    }
    if (!modalOpen && mod(e) && !e.shiftKey && !e.altKey && !inField && code === "KeyY") {
      e.preventDefault();
      void doRedo();
      return;
    }
    if (!modalOpen && mod(e) && e.shiftKey && !e.altKey && code === "KeyS") {
      e.preventDefault();
      void onSaveProjectAs();
      return;
    }
    if (!modalOpen && mod(e) && !e.shiftKey && !e.altKey) {
      if (code === "KeyS") {
        e.preventDefault();
        if (hasClip()) void onSaveProject();
        return;
      }
      if (code === "KeyO") {
        e.preventDefault();
        void onOpenProject();
        return;
      }
      if (code === "KeyE") {
        e.preventDefault();
        if (hasClip()) setShowExport(true);
        return;
      }
      // Ctrl+D would otherwise be swallowed below as a browser-bookmark chord.
      if (code === "KeyD" && !inField) {
        e.preventDefault();
        if (hasClip() && selected()) void duplicateSelected();
        return;
      }
      // Ctrl+C / Ctrl+V, copy the annotation selection, paste at the playhead. Both no-op
      // silently when there's nothing to act on: Ctrl+C with no annotation selected (a
      // zoom/speed/cut selection leaves selected() null) and Ctrl+V with an empty clipboard
      // both fall through WITHOUT preventDefault, so they never steal native copy/paste in a
      // text field (guarded by !inField) or hijack the event from a non-annotation selection.
      if (code === "KeyC" && !inField && hasClip() && selected()) {
        if (copySelected()) {
          e.preventDefault();
          return;
        }
      }
      if (code === "KeyV" && !inField && hasClip() && clipboard().length > 0) {
        e.preventDefault();
        void pasteClipboard();
        return;
      }
    }
    // Z-order for the primary selected annotation: Ctrl+] / Ctrl+[ nudge one step,
    // Ctrl+Shift+] / Ctrl+Shift+[ jump to front / back. Guarded like the other editor
    // accelerators (no modal, not in a field, an annotation selected).
    if (!modalOpen && mod(e) && !e.altKey && !inField && hasClip() && selected()) {
      if (code === "BracketRight") {
        e.preventDefault();
        void reorderSelected(e.shiftKey ? "front" : "forward");
        return;
      }
      if (code === "BracketLeft") {
        e.preventDefault();
        void reorderSelected(e.shiftKey ? "back" : "backward");
        return;
      }
    }
    const browserChord =
      (mod(e) && !e.shiftKey && !e.altKey && BROWSER_CODES.has(code)) ||
      (mod(e) && !e.shiftKey && code === "KeyR") ||
      (mod(e) && e.shiftKey && code === "KeyR" && modalOpen) ||
      (mod(e) && e.shiftKey && (code === "KeyI" || code === "KeyJ" || code === "KeyC") && !inField) ||
      (e.altKey && (e.code === "ArrowLeft" || e.code === "ArrowRight") && !inField) ||
      e.code === "F12" || e.code === "F3" || e.code === "F5" || e.code === "F7" || e.code === "F11";
    if (browserChord && !("hotkeyCapture" in document.documentElement.dataset)) {
      e.preventDefault();
      e.stopPropagation();
    }
  };
  const onWheelGuard = (e: WheelEvent) => {
    // Ctrl+wheel is browser page-zoom, meaningless in a desktop editor.
    if (e.ctrlKey || e.metaKey) e.preventDefault();
  };

  onMount(async () => {
    applyTheme(theme(), !hasThemeQueryOverride());
    document.addEventListener("contextmenu", onContextMenu);
    document.addEventListener("dragstart", onDragStart);
    window.addEventListener("keydown", onGlobalKey, true);
    window.addEventListener("wheel", onWheelGuard, { passive: false });
    window.addEventListener("keydown", onKey);
    unwatchFocus = watchWindowFocus();
    preview.onAspectChange((a) => setFrameAspect(a));
    preview.onCanvasReplaced?.((el) => {
      canvasEl = el;
    });
    preview.onReconnect?.(() => {
      if (hasClip() && !document.hidden) void pushSeek(playhead(), !playing());
    });
    await connectEngine();
    loadRecents();
    void checkForUpdate();
    // Browser-mock helpers for screenshots/tests: ?demo=1 loads the sample take,
    // &export=1 opens the export card, &record=1 jumps into the region selector.
    const mockParams = new URLSearchParams(window.location.search);
    if (isMock && mockParams.has("demo")) {
      try {
        localStorage.setItem("vuoom-seen-welcome", "1");
      } catch {
        /* ignore */
      }
      void invoke("set_pref", { key: "seen_welcome", value: "1" }).catch(() => undefined);
      setShowWelcome(false);
      try {
        const summary = await invoke<RecordingSummary>("recover_session");
        setRecoverable(null);
        await loadFinishedClip(summary);
      } catch (e) {
        console.warn("[mock] demo load failed", e);
      }
      if (mockParams.has("export")) setShowExport(true);
      if (mockParams.has("record")) void startRecord();
    }
  });

  // The engine (GPU compositor + preview server) boots on a background thread; retry
  // until it's up, keeping the launch splash visible so startup never looks dead.
  const hideSplash = () => {
    const el = document.getElementById("splash");
    if (el) {
      el.classList.add("hide");
      setTimeout(() => el.remove(), 300);
    }
  };
  const [previewConn, setPreviewConn] = createSignal<{ port: number; token: string } | null>(null);
  createEffect(() => {
    const conn = previewConn();
    if (!conn || ownsScreen(recordFlow())) {
      preview.disconnect();
      return;
    }
    preview.connect(conn.port, conn.token);
  });
  const connectEngine = async () => {
    for (let tries = 0; tries < 200; tries++) {
      try {
        const conn = await invoke<{ port: number; token: string }>("preview_port");
        setPreviewConn(conn);
        setStatus(t("Ready"));
        hideSplash();
        void maybeShowWelcome();
        // One-shot health probe: a failed GPU compositor still "boots", but preview and
        // export are dead, warn up front instead of every operation failing cryptically.
        invoke<{ gpu: boolean }>("engine_health")
          .then((h) => setGpuLost(!h.gpu))
          .catch(() => setGpuLost(false));
        // A previous session's frames are still on disk (crash or accidental close)?
        invoke<number | null>("check_recovery")
          .then((d) => setRecoverable(d ?? null))
          .catch(() => setRecoverable(null));
        // The last run didn't exit normally: offer the report that would help fix it.
        invoke<boolean>("last_run_cut_short")
          .then((cut) => {
            if (!cut) return;
            toast(t("Vuoom didn't close normally last time. A report helps get it fixed."), "error", 15000, {
              label: t("Copy report"),
              run: () => void copyDiagnostics(),
            });
          })
          .catch(() => undefined);
        return;
      } catch (e) {
        const msg = String(e);
        if (!msg.includes("engine-starting")) {
          setStatus(t("Engine error: {why}", { why: friendlyError(msg) }), "error");
          setEngineError(friendlyError(msg));
          hideSplash();
          return;
        }
        await new Promise((r) => setTimeout(r, 150));
      }
    }
    setStatus(t("The engine did not start. Try restarting Vuoom."), "error");
    setEngineError(t("The engine did not start. Try restarting Vuoom."));
    hideSplash();
  };

  // ── problem reports ─────────────────────────────────────────────────────────────
  // Versions, GPU, displays and the end of the log, gathered locally. Nothing is sent: the
  // text goes on the clipboard for the user to paste into a bug report.
  const BUG_REPORT_URL = "https://github.com/Razee4315/Vuoom/issues/new?template=bug_report.yml";
  const copyDiagnostics = async () => {
    try {
      const text = await invoke<string>("diagnostics");
      await navigator.clipboard.writeText(text);
      toast(t("Report copied. Paste it into a bug report."), "success", 8000, {
        label: t("New bug report"),
        run: () => void openUrl(BUG_REPORT_URL),
      });
    } catch (e) {
      toast(t("Couldn't make the report: {why}", { why: friendlyError(e) }), "error");
    }
  };
  const openLogsFolder = async () => {
    try {
      await invoke("open_folder", { dir: await invoke<string>("log_folder") });
    } catch (e) {
      toast(t("Couldn't open the logs folder: {why}", { why: friendlyError(e) }), "error");
    }
  };

  // ── auto-update (signed GitHub releases) ───────────────────────────────────────
  // Check once on launch; surfaces an "Update" pill in the top bar if one is ready.
  /** Look for a newer release. The launch check stays quiet; a check the user asked for
   *  (`manual`) always answers: the update found, "up to date", or why it failed. */
  const checkForUpdate = async (manual = false) => {
    // Checking already, or a release is in hand: nothing more to ask GitHub.
    if (updateFlow().step !== "idle") return;
    setUpdateFlow({ step: "checking" });
    if (manual) setUpdateNote(null);
    let found: Update | null = null;
    try {
      found = (await check()) ?? null;
      if (manual) {
        setUpdateNote({
          text: found
            ? t("Version {version} is ready to install.", { version: found.version })
            : t("You have the latest version."),
        });
      }
    } catch (e) {
      // Offline, GitHub unreachable, or the updater isn't configured (dev builds).
      if (manual) setUpdateNote({ text: t("Could not check for updates: {why}", { why: friendlyError(e) }), error: true });
    } finally {
      setUpdateFlow(found ? { step: "ready", update: found } : { step: "idle" });
    }
  };
  /** The release that has been downloaded already, for when installing it was put off. */
  let downloaded: Update | null = null;
  /** The installer is about to end Vuoom: too late to start anything. */
  let restarting = false;
  const runUpdate = async () => {
    const f = updateFlow();
    if (f.step !== "ready") return;
    const u = f.update;
    setUpdateFlow({ step: "installing", update: u });
    setUpdateProgress(null);
    try {
      if (downloaded !== u) {
        setStatus(t("Downloading update v{version}…", { version: u.version }), "busy");
        let total = 0;
        let got = 0;
        await u.download((ev) => {
          if (ev.event === "Started") {
            total = ev.data.contentLength ?? 0;
          } else if (ev.event === "Progress") {
            got += ev.data.chunkLength;
            if (total > 0) setUpdateProgress(Math.min(1, got / total));
            setStatus(
              total > 0
                ? t("Downloading update… {percent}%", { percent: Math.round((got / total) * 100) })
                : t("Downloading update…"),
              "busy",
            );
          }
        });
        downloaded = u;
      }
      // Installing ends Vuoom on the spot, and everything went on working while the update
      // came down: only now is it known what would be lost (edits, an export, a recording).
      restarting = recordStep() === "idle" && busy() === null && (await readyToLeave());
      if (!restarting) {
        setUpdateFlow({ step: "ready", update: u });
        setStatus(t("The update is ready. Press Update when you want to install it."));
        return;
      }
      setStatus(t("Update downloaded. Restarting…"), "busy");
      // Mark clean exit BEFORE launching the installer: on Windows the MSI/NSIS updater
      // terminates vuoom.exe immediately, before an unawaited IPC can flush, which otherwise
      // triggers a false "Vuoom didn't close normally" toast on relaunch.
      await markCleanExit().catch(() => undefined);
      await u.install();
      await relaunch();
    } catch (e) {
      restarting = false;
      setUpdateFlow({ step: "ready", update: u });
      fail(t("Update failed"), e);
    } finally {
      setUpdateProgress(null);
    }
  };

  // ── first-run onboarding ───────────────────────────────────────────────────────
  // The disk-backed pref is the durable source of truth (localStorage doesn't survive an app
  // restart on every machine); localStorage is only a same-session fast-path cache. The card
  // shows only when NEITHER store has recorded a dismissal, so once dismissed it never returns.
  const maybeShowWelcome = async () => {
    // Screenshot/test mode: the mock can suppress the first-run card entirely.
    if (isMock && new URLSearchParams(window.location.search).has("nowelcome")) {
      try {
        localStorage.setItem("vuoom-seen-welcome", "1");
      } catch {
        /* ignore */
      }
      return;
    }
    let seen = false;
    try {
      seen = !!localStorage.getItem("vuoom-seen-welcome");
    } catch {
      /* storage unavailable */
    }
    try {
      const pref = await invoke<string | null>("get_pref", { key: "seen_welcome" });
      seen = seen || !!pref;
    } catch {
      /* pref store unavailable, fall back to the cache result */
    }
    if (!seen) setShowWelcome(true);
  };
  // Keep the shortcut hint out of the way of project and recovery actions. Persist
  // to BOTH the disk pref (durable) and localStorage (fast cache) so it stays dismissed.
  const dismissWelcome = (hint: boolean) => {
    try {
      localStorage.setItem("vuoom-seen-welcome", "1");
    } catch {
      /* ignore */
    }
    void invoke("set_pref", { key: "seen_welcome", value: "1" }).catch(() => {
      /* pref store unavailable, localStorage cache still covers this session */
    });
    setShowWelcome(false);
    if (hint && prefs.hints() && statusKind() === "ok") setStatus(t("Record any time from here, or press {keys}.", { keys: RECORD_KEYS }));
  };

  onCleanup(() => {
    document.removeEventListener("contextmenu", onContextMenu);
    document.removeEventListener("dragstart", onDragStart);
    window.removeEventListener("keydown", onGlobalKey, true);
    window.removeEventListener("wheel", onWheelGuard);
    window.removeEventListener("keydown", onKey);
    tlEl?.removeEventListener("wheel", onTlWheel);
    unwatchFocus?.();
    preview.detach?.();
    preview.disconnect();
  });

  const [stageZoom, setStageZoom] = createSignal<"fit" | "100%">("fit");
  // Exact physical pixel width of the stage canvas (via ResizeObserver devicePixelContentBoxSize
  // or fractional rect * DPR). Rendering settled frames at the canvas's exact physical pixels
  // eliminates Chromium's secondary bilinear CSS rescale and keeps UI text razor sharp.
  const [stagePhysWidth, setStagePhysWidth] = createSignal(0);
  // Adaptive preview resolution during playback and rapid timeline scrubbing: cap pixel area
  // cleanly across 4 quantized tiers based on recent seek latency so low-end laptops stay
  // smooth with zero backlog and without thrashing GPU render-target dimensions, then snap
  // back to full physical pixels as soon as playback pauses or scrubbing settles (~120 ms).
  const PLAYBACK_MAX_WIDTH = 1600;
  const SCRUB_SETTLE_MS = 120;
  const INTERACTIVE_MIN_WIDTH = 480;
  let seekLatencyMs = 0;
  let interactiveScrub = false;
  let lastScrubMs = 0;
  let settleSeekTimer = 0;

  const exactPhysWidth = (): number | undefined => {
    const phys = stagePhysWidth();
    if (phys > 0) return phys;
    const w = canvasEl?.getBoundingClientRect().width ?? 0;
    if (w <= 0) return undefined;
    return Math.max(64, Math.round(w * (window.devicePixelRatio || 1)));
  };

  const adaptiveInteractiveWidth = (exact: number): number => {
    const aspect = Math.max(0.2, untrack(frameAspect) || 16 / 9);
    const maxPixels =
      seekLatencyMs <= 18
        ? 1_440_000
        : seekLatencyMs <= 30
          ? 921_600
          : seekLatencyMs <= 50
            ? 576_000
            : 368_640;
    const areaWidth = Math.max(INTERACTIVE_MIN_WIDTH, Math.floor(Math.sqrt(maxPixels * aspect) / 64) * 64);
    return Math.min(exact, areaWidth, PLAYBACK_MAX_WIDTH);
  };

  const previewWidth = (forceExact = false): number | undefined => {
    const exact = exactPhysWidth();
    if (exact === undefined) return undefined;
    if (forceExact || (!playing() && !interactiveScrub)) return exact;
    return adaptiveInteractiveWidth(exact);
  };
  /** The width the last frame was asked for at. */
  let sentWidth = 0;

  // How the picture on the stage moves what was hidden: hide masks are kept where they are
  // with no zoom, and the camera carries them along. [scale x, scale y, offset x, offset y].
  const STILL_VIEW = [1, 1, 0, 0];
  const [maskView, setMaskView] = createSignal<number[]>(STILL_VIEW, {
    equals: (a, b) => a.every((v, i) => v === b[i]),
  });

  // ── seek throttling (shared by scrubbing, playback, live edits) ────────────────
  let seekBusy = false;
  let seekPending: { t: number; exact: boolean } | null = null;
  const pushSeek = async (t: number, forceExact = false) => {
    if (seekBusy) {
      seekPending = { t, exact: forceExact || (seekPending?.exact ?? false) };
      return;
    }
    seekBusy = true;
    try {
      const interactive = !forceExact && (playing() || interactiveScrub);
      const maxWidth = previewWidth(forceExact);
      sentWidth = maxWidth ?? Number.POSITIVE_INFINITY;
      const t0 = performance.now();
      const view = await invoke<number[] | null>("seek", { t, maxWidth, uncropped: cropEdit() });
      if (view) setMaskView(view);
      const elapsed = performance.now() - t0;
      if (interactive && elapsed > 0) {
        const alpha = elapsed < 1.5 ? 0.05 : 0.25;
        seekLatencyMs = seekLatencyMs === 0 ? elapsed : seekLatencyMs * (1 - alpha) + elapsed * alpha;
      }
    } catch {
      /* no clip yet */
    }
    seekBusy = false;
    if (seekPending !== null) {
      const next = seekPending;
      seekPending = null;
      void pushSeek(next.t, next.exact);
    }
  };
  const scheduleScrubSettle = (delayMs = SCRUB_SETTLE_MS) => {
    window.clearTimeout(settleSeekTimer);
    settleSeekTimer = window.setTimeout(() => {
      settleSeekTimer = 0;
      if (tlDrag) {
        scheduleScrubSettle(SCRUB_SETTLE_MS);
        return;
      }
      interactiveScrub = false;
      if (!hasClip() || playing()) return;
      const target = exactPhysWidth() ?? 0;
      if (target > 0 && target !== sentWidth) {
        void pushSeek(playhead(), true);
      }
    }, delayMs);
  };
  const scrub = (t: number) => {
    const now = performance.now();
    const rapid = tlDrag || now - lastScrubMs < SCRUB_SETTLE_MS;
    lastScrubMs = now;
    if (rapid && !playing()) {
      interactiveScrub = true;
      scheduleScrubSettle(SCRUB_SETTLE_MS);
    } else if (!playing()) {
      window.clearTimeout(settleSeekTimer);
      settleSeekTimer = 0;
      interactiveScrub = false;
    }
    if (playing()) {
      const map = playbackMap();
      const out = map.sourceToOut(t);
      anchor(out, now / 1000, audio.clock());
      t = map.outToSource(out);
      syncVoices(t, true);
    }
    setPlayhead(t);
    void pushSeek(t, !rapid && !playing());
  };
  /** When something added now starts: at the playhead. Playback leaves that at the very end,
   *  where nothing is shown any more, so from there it goes back a second first. */
  const addMoment = (): number => {
    const end = tEnd();
    const back = Math.max(tStart(), end - 1);
    if (Math.abs(end - playhead()) < 0.05 && back < playhead()) scrub(back);
    return playhead();
  };
  // Whenever the stage grows OR shrinks (panel resize, window resize, Fit <-> 100%, DPR swap)
  // or playback stops, render a pixel-exact settled preview frame. Debounced briefly during
  // live panel dragging so we never flood seeks, immediate when stopping playback.
  let resizeSeekTimer = 0;
  let wasPlaying = false;
  onCleanup(() => {
    window.clearTimeout(resizeSeekTimer);
    window.clearTimeout(settleSeekTimer);
  });
  createEffect(() => {
    const phys = stagePhysWidth();
    const isPlaying = playing();
    const has = hasClip();
    untrack(() => {
      const stoppedNow = wasPlaying && !isPlaying;
      wasPlaying = isPlaying;
      window.clearTimeout(resizeSeekTimer);
      if (!has || isPlaying) return;
      const target = phys > 0 ? phys : exactPhysWidth() ?? 0;
      if (target > 0 && target !== sentWidth) {
        if (stoppedNow) {
          window.clearTimeout(settleSeekTimer);
          settleSeekTimer = 0;
          interactiveScrub = false;
          void pushSeek(playhead(), true);
        } else {
          resizeSeekTimer = window.setTimeout(() => {
            if (hasClip() && !playing()) void pushSeek(playhead(), true);
          }, 45);
        }
      }
    });
  });

  // Reconcile a fresh engine snapshot into the model in O(N) using an id Map + WeakMap
  // serialization cache: unchanged items keep their object reference (Solid <For> keeps
  // that DOM row), changed items take the fresh object, new ids append, missing ids drop.
  const annJsonCache = new WeakMap<object, string>();
  const annJson = (obj: object): string => {
    let s = annJsonCache.get(obj);
    if (s === undefined) {
      s = JSON.stringify(obj);
      annJsonCache.set(obj, s);
    }
    return s;
  };
  const reconcileAnns = (next: AnnotationSet) => {
    const cur = anns();
    const merge = <T extends { id: number }>(curList: T[], nextList: T[]): T[] => {
      const byId = new Map<number, T>();
      for (const item of curList) byId.set(item.id, item);
      return nextList.map((nu) => {
        const old = byId.get(nu.id);
        return old && annJson(old) === annJson(nu) ? old : nu;
      });
    };
    setAnns({
      texts: merge(cur.texts, next.texts),
      arrows: merge(cur.arrows, next.arrows),
      highlights: merge(cur.highlights, next.highlights),
      strokes: merge(cur.strokes, next.strokes ?? []),
    });
  };
  const refresh = async () => {
    try {
      reconcileAnns(await invoke<AnnotationSet>("list_annotations"));
      // Every annotation edit re-syncs through here; refresh() is never called on a
      // pristine load without loadFinishedClip() clearing the flag straight after.
      setDirty(true);
    } catch {
      /* no recording */
    }
  };
  /** What the engine can undo and redo, after anything here guessed at it. */
  const adoptDepths = (cs: ClipState) => {
    if (cs.undo_depth !== undefined) setUndoDepth(cs.undo_depth);
    if (cs.redo_depth !== undefined) setRedoDepth(cs.redo_depth);
  };
  /// Re-sync trim / speed / zooms from the backend's clip state.
  const refreshClip = async () => {
    try {
      const cs = await invoke<ClipState>("clip_state");
      if (cs.name?.trim()) setProjectName(cs.name.trim());
      setZooms(cs.zooms);
      setTrimState(cs.trim);
      setSpeed(cs.speed_regions);
      setCuts(cs.cuts);
      setShowClicks(cs.show_clicks);
      setClickStyle(cs.click_style ?? DEFAULT_CLICK);
      setMotionBlur(cs.motion_blur ?? true);
      setShowKeys(cs.show_keys);
      setCrop(cs.crop);
      setFramePreset(cs.frame_preset);
      setBgPreset(cs.background_preset);
      setFrameInfo(cs.frame ?? null);
      audio.adopt(cs.audio ?? []);
      setCursorStyle(cs.cursor ?? null);
      setPointerCaptured(cs.pointer_captured ?? true);
      setCameraOverlay(cs.camera ?? null);
      captions.adopt(cs.captions, cs.caption_style);
      if (cs.out_width && cs.out_height) setOutSize({ w: cs.out_width, h: cs.out_height });
      if (cs.source_width && cs.source_height) setSourceSize({ w: cs.source_width, h: cs.source_height });
      if (typeof cs.source_fps === "number" && cs.source_fps > 0) setSourceFps(cs.source_fps);
      // Covers trim edits and undo/redo, which re-sync clip state through here.
      setDirty(true);
      adoptDepths(cs);
    } catch {
      /* no recording */
    }
  };

  // ── playback transport (honors trim bounds + exact cut/speed segment mapping) ──
  const tStart = () => trim()?.start ?? 0;
  const tEnd = () => trim()?.end ?? duration();

  const playbackMap = createMemo(() => timelineMap(duration(), trim(), speed(), cuts()));

  // Recorded audio follows the playhead (see editor/audio.ts); any stop silences it.
  const audio = createAudio({ onEdit: () => setDirty(true), onError: (e) => fail(t("Sound change failed"), e) });
  // Captions: made from the narration, drawn by the engine in the preview and export.
  const captions = createCaptions({
    hasClip,
    clipId,
    fileName: () => safeName(),
    onEdit: async () => {
      setDirty(true);
      await pushSeek(playhead());
    },
  });
  createEffect(() => {
    if (!playing()) audio.stop();
  });

  let raf = 0;
  let anchorOut = 0;
  let anchorClock = 0;
  let anchorWall = 0;
  let usingAudioClock = false;
  let anchorRate = 1;
  let anchorMap = playbackMap();
  let lastSpan: ReturnType<typeof anchorMap.sourceSpan> | undefined;
  const anchor = (out: number, wall: number, audioTime: number | null) => {
    anchorMap = playbackMap();
    anchorOut = out;
    anchorWall = wall;
    anchorClock = audioTime ?? wall;
    usingAudioClock = audioTime !== null;
    anchorRate = prefs.previewRate();
  };
  const syncVoices = (t: number, restart: boolean) => {
    const span = anchorMap.sourceSpan(t);
    audio.sync(
      playing(),
      t,
      span ? span.factor : Number.POSITIVE_INFINITY,
      anchorRate,
      span?.end ?? anchorMap.end,
      restart || span !== lastSpan,
    );
    lastSpan = span;
  };
  const stopPlayback = () => {
    if (playing()) setPlaying(false);
    if (raf) {
      cancelAnimationFrame(raf);
      raf = 0;
    }
    lastSpan = undefined;
    audio.stop();
  };
  const onPlaybackVisibility = () => {
    if (document.hidden && playing()) stopPlayback();
  };
  document.addEventListener("visibilitychange", onPlaybackVisibility);
  onCleanup(() => {
    document.removeEventListener("visibilitychange", onPlaybackVisibility);
    stopPlayback();
  });
  createEffect(() => {
    if (recordStep() !== "idle") stopPlayback();
  });

  const tick = () => {
    raf = 0;
    if (!playing() || document.hidden) {
      stopPlayback();
      return;
    }
    const map = playbackMap();
    const wall = performance.now() / 1000;
    const audioTime = audio.clock();
    const clockChanged = usingAudioClock !== (audioTime !== null);
    const editsChanged = map !== anchorMap;
    const elapsed = clockChanged ? wall - anchorWall : (audioTime ?? wall) - anchorClock;
    let out = editsChanged ? map.sourceToOut(playhead()) : anchorOut + Math.max(0, elapsed) * anchorRate;
    const looped = out >= map.outDur;
    if (looped) {
      if (!looping() || map.outDur <= 0) {
        stopPlayback();
        setPlayhead(map.end);
        void pushSeek(map.end, true);
        return;
      }
      out %= map.outDur;
    }
    const rebase = clockChanged || editsChanged || looped || prefs.previewRate() !== anchorRate;
    if (rebase) anchor(out, wall, audioTime);
    const t = map.outToSource(out);
    setPlayhead(t);
    syncVoices(t, rebase);
    void pushSeek(t);
    raf = requestAnimationFrame(tick);
  };
  const togglePlay = () => {
    if (!hasClip() || document.hidden) return;
    if (playing()) {
      stopPlayback();
      return;
    }
    const map = playbackMap();
    if (map.outDur <= 0) return;
    const pos = map.sourceToOut(playhead());
    const out = pos >= map.outDur - 1e-4 ? 0 : pos;
    const t = map.outToSource(out);
    audio.prime();
    anchor(out, performance.now() / 1000, audio.clock());
    if (Math.abs(t - playhead()) > 1e-6) void pushSeek(t);
    setPlayhead(t);
    setPlaying(true);
    syncVoices(t, true);
    raf = requestAnimationFrame(tick);
  };
  const restart = () => {
    stopPlayback();
    scrub(tStart());
  };

  /** Put an annotation (`a`, with id `id`) at `g`, its geometry on screen. */
  const placeAt = (kind: Kind, id: number, a: AnyAnn, g: number[]) => {
    if (kind === "arrow") {
      (a as ArrowAnn).from = [g[0], g[1]];
      (a as ArrowAnn).to = [g[2], g[3]];
    } else if (kind === "box") {
      const [x, y, w, h] = keptGeom(kind, id, g);
      (a as BoxAnn).rect = { x, y, w, h };
    } else if (kind === "stroke") {
      (a as StrokeAnn).points = mapStroke((a as StrokeAnn).points, g);
    } else {
      (a as TextAnn).pos = [g[0], g[1]];
    }
  };
  // Move everything selected by a normalized delta (arrow-key nudging).
  const nudgeSelected = async (dx: number, dy: number) => {
    const items = selectionAll().map((s) => ({ ...s, orig: geomOf(s.kind, s.id) }));
    if (items.length === 0) return;
    const [mx, my] = sharedMove(items, dx, dy);
    const moved = items.map((it) => ({ ...it, geom: moveItem(it.kind, it.id, it.orig, mx, my) }));
    for (const m of moved) patchAnn(m.kind, m.id, (a) => placeAt(m.kind, m.id, a, m.geom));
    // A run of presses on the same items is one undo step.
    const tag = moved.length > 1 ? `nudge:${moved.map((m) => m.id).join()}` : undefined;
    try {
      for (const m of moved) await applyGeom(m.kind, m.id, m.geom, tag);
      await refresh();
      await pushSeek(playhead());
    } catch (e) {
      await refresh();
      toast(t("Move failed: {why}", { why: friendlyError(e) }), "error");
    }
  };

  const onKey = (e: KeyboardEvent) => {
    // Whatever has the focus answers first: a field, a list, a control that used the key.
    if (e.defaultPrevented || e.isComposing) return;
    const el = e.target instanceof HTMLElement ? e.target : document.body;
    if (inTextField(el) || controlTakesKey(e)) return;
    const code = shortcutCode(e);
    // Space and Enter press a button reached with Tab. One that was only clicked doesn't
    // count: after a click on a tool, Space still plays.
    if ((e.code === "Space" || e.key === "Enter") && el.closest("button, a, [role=button]")?.matches(":focus-visible")) return;
    // "?" toggles the keyboard cheat-sheet (Shift+/), available any time except behind another modal.
    if (e.key === "?" && (settingsTab() !== null || !keysTaken())) {
      e.preventDefault();
      setShowShortcuts((v) => !v);
      return;
    }
    // Something else owns the keyboard; don't drive the editor behind it.
    if (keysTaken()) return;
    // The crop editor owns the keyboard: Enter applies, Esc cancels.
    if (cropEdit()) {
      if (e.key === "Enter" || e.key === "Escape") {
        e.preventDefault();
        void finishCropEdit(e.key === "Enter");
      }
      return;
    }
    if (mod(e) && e.shiftKey && code === "KeyR" && recordStep() === "idle") {
      e.preventDefault();
      void startRecord();
    } else if ((e.key === "Delete" || e.key === "Backspace") && selZoom() !== null) {
      e.preventDefault();
      void deleteSelectedZoom();
    } else if ((e.key === "Delete" || e.key === "Backspace") && selSpeed() !== null) {
      e.preventDefault();
      void deleteSelectedSpeed();
    } else if ((e.key === "Delete" || e.key === "Backspace") && selCut() !== null) {
      e.preventDefault();
      void deleteSelectedCut();
    } else if (
      (e.key === "Enter" || e.key === "F2") &&
      selected()?.kind === "text" &&
      selCount() === 1 &&
      editingText() === null
    ) {
      e.preventDefault();
      beginTextEdit(selected()!.id);
    } else if (e.key === "F2" && hasClip()) {
      e.preventDefault();
      requestRenameProject();
    } else if ((e.key === "Delete" || e.key === "Backspace") && selCaption() !== null) {
      e.preventDefault();
      void deleteSelectedCaption();
    } else if ((e.key === "Delete" || e.key === "Backspace") && selected()) {
      e.preventDefault();
      void deleteSelection();
    } else if (
      e.key === "Escape" &&
      (selected() ||
        selZoom() !== null ||
        selSpeed() !== null ||
        selCut() !== null ||
        selCaption() !== null ||
        tool() !== "select")
    ) {
      // One key clears everything: disarm the current drawing tool (back to Select) AND
      // drop any selection. Whatever state the user is in, Escape returns them to neutral.
      if (tool() !== "select") setTool("select");
      setSelected(null);
      setSelZoom(null);
      setSelSpeed(null);
      setSelCut(null);
      setSelCaption(null);
    } else if (e.code === "Space" && hasClip()) {
      e.preventDefault();
      togglePlay();
    } else if ((e.key === "ArrowLeft" || e.key === "ArrowRight") && hasClip() && !mod(e)) {
      e.preventDefault();
      const dir = e.key === "ArrowRight" ? 1 : -1;
      if (selected() && !playing()) {
        void nudgeSelected(dir * (e.shiftKey ? 0.02 : 0.005), 0);
      } else {
        const step = e.shiftKey ? 1 : 0.05;
        scrub(Math.min(Math.max(playhead() + dir * step, tStart()), tEnd()));
      }
    } else if ((e.key === "ArrowUp" || e.key === "ArrowDown") && hasClip() && !mod(e) && selected() && !playing()) {
      e.preventDefault();
      const dir = e.key === "ArrowDown" ? 1 : -1;
      void nudgeSelected(0, dir * (e.shiftKey ? 0.02 : 0.005));
    } else if ((code === "Comma" || code === "Period") && hasClip() && !mod(e) && !e.altKey) {
      // Frame step (one recorded frame; Shift = 10), pausing playback like any precise seek.
      e.preventDefault();
      if (playing()) togglePlay();
      const step = (e.shiftKey ? 10 : 1) / (sourceFps() || 30);
      scrub(Math.min(Math.max(playhead() + (code === "Period" ? step : -step), tStart()), tEnd()));
    } else if (e.key === "Home" && hasClip()) {
      e.preventDefault();
      scrub(tStart());
    } else if (e.key === "End" && hasClip()) {
      e.preventDefault();
      scrub(tEnd());
    } else if (hasClip() && !mod(e) && !e.altKey && !e.metaKey && code === "KeyG" && editingText() === null) {
      // G toggles the composition guides over the stage.
      e.preventDefault();
      layout.guides.set(!layout.guides());
    } else if (
      hasClip() &&
      !mod(e) &&
      !e.altKey &&
      !e.metaKey &&
      editingText() === null &&
      (code === "KeyI" || code === "KeyO")
    ) {
      // I / O set the trim in / out point at the playhead (Shift clears that side).
      e.preventDefault();
      if (code === "KeyI") void commitTrim(e.shiftKey ? 0 : playhead(), tEnd());
      else void commitTrim(tStart(), e.shiftKey ? duration() : playhead());
    } else if (
      hasClip() &&
      !mod(e) &&
      !e.altKey &&
      !e.metaKey &&
      !e.shiftKey &&
      editingText() === null &&
      (code === "KeyX" || code === "KeyC")
    ) {
      // Insert a segment at the playhead: X speeds up, C cuts (Z arms the zoom tool).
      e.preventDefault();
      if (code === "KeyX") void addSpeedAtPlayhead();
      else void addCutAtPlayhead();
    } else if (
      hasClip() &&
      !mod(e) &&
      !e.altKey &&
      !e.metaKey &&
      !e.shiftKey &&
      editingText() === null &&
      code === CROP_KEY.code
    ) {
      e.preventDefault();
      void beginCropEdit();
    } else if (
      hasClip() &&
      !mod(e) &&
      !e.altKey &&
      !e.metaKey &&
      !e.shiftKey &&
      TOOL_KEYS[code] &&
      editingText() === null
    ) {
      // Single-key tool switching (V/Z/T/A/P/S/H/M), matches the badges on the tool rail.
      e.preventDefault();
      setTool(TOOL_KEYS[code]);
    }
  };

  // ── coordinate mapping ──────────────────────────────────────────────────────────
  // Cache the stage rect once at pointerdown so annotation drag/resize/pen coalesced
  // pointermoves never trigger per-event synchronous getBoundingClientRect() layouts.
  let dragStageRect: DOMRect | null = null;
  const captureStageRect = () => {
    dragStageRect = stageEl?.getBoundingClientRect() ?? null;
  };
  const clearStageRect = () => {
    dragStageRect = null;
  };
  const norm = (e: PointerEvent): Vec2 => {
    const r = dragStageRect ?? stageEl!.getBoundingClientRect();
    const w = r.width || 1;
    const h = r.height || 1;
    return { x: clamp01((e.clientX - r.left) / w), y: clamp01((e.clientY - r.top) / h) };
  };
  const px = (n: Vec2) => ({ x: n.x * stage().w, y: n.y * stage().h });

  // Visible at the current playhead. A selected element also shows while PAUSED (so it
  // stays editable when scrubbed past its window), but never during playback, which
  // must match the exported GIF exactly.
  const inWindow = (r: TimeRange) => playhead() >= r.start && playhead() < r.end;
  const inView = (r: TimeRange, sel: boolean) => inWindow(r) || (sel && !playing());
  // Selected but outside its window → drawn ghosted, so it's obvious the element is NOT
  // visible at this moment (it's only on screen to stay editable).
  const isGhost = (r: TimeRange, sel: boolean) => sel && !playing() && !inWindow(r);
  // Real fade-in / fade-out envelope (matching vuoom_project::timing::TimeRange::opacity_at),
  // with a 0.35 floor while paused & selected so editing handles/elements never vanish when
  // scrubbing to the exact start/end or outside the window.
  const annOpacity = (r: TimeRange, sel: boolean): number => {
    const o = rangeOpacity(r, playhead());
    return sel && !playing() ? Math.max(0.35, o) : o;
  };

  // ── live edit queue (optimistic + keyed coalescing) ───────────────────────────
  // pushEdit(key, patch, command):
  //   1. patch() runs SYNCHRONOUSLY against the local model, so the UI reacts this frame.
  //   2. command() is queued under `key`. A newer push for the same key replaces the
  //      queued command (latest value wins); pushes for OTHER keys are never dropped.
  //   3. The loop drains everything queued, then re-composites ONCE via the shared seek
  //      scheduler, so scrubbing stays smooth under a storm of slider/scrub input.
  //   4. A failed command re-syncs from the engine (which still holds the old value) and
  //      surfaces a toast; later commands for other keys proceed untouched.
  const editQueues = new Map<string, () => Promise<void>>();
  /** How to put back what the engine has when the edit under that key is refused. */
  const failedEdit = new Map<string, () => Promise<void>>();
  let editsBusy = false;
  /** Resolves once the queued edits have reached the engine. */
  let editsDrained: Promise<void> = Promise.resolve();
  /** Wait until everything the user changed has reached the engine: before a save, an export,
   *  an undo or another clip, which would otherwise miss the last drag or keystroke. */
  const flushEdits = async () => {
    do {
      await renameChain;
      await editsDrained;
      await syncSlotsDrained();
      // Waiting for one can let another in.
    } while (editsBusy);
  };
  const pushEdit = (
    key: string,
    patch: () => void,
    command: () => Promise<void>,
    onFail: () => Promise<void> = refresh,
  ) => {
    failedEdit.set(key, onFail);
    patch();
    setDirty(true); // live property / geometry / text edits flow through here
    editQueues.set(key, command);
    if (editsBusy) return;
    editsBusy = true;
    editsDrained = (async () => {
      while (editQueues.size > 0) {
        const entries = [...editQueues];
        editQueues.clear();
        for (const [k, cmd] of entries) {
          try {
            await cmd();
          } catch (e) {
            await (failedEdit.get(k) ?? refresh)(); // engine truth undoes the optimistic patch
            toast(t("Edit failed: {why}", { why: friendlyError(e) }), "error");
          }
        }
        await pushSeek(playhead());
      }
      editsBusy = false;
    })();
  };

  // Optimistic local model patch. The patched annotation is REPLACED with a new object
  // (clone + mutate): Solid's <For> diffs by reference and plain object properties are not
  // reactive, so an in-place mutation would never re-render the canvas label. Untouched
  // annotations keep their references, so their timeline rows stay put.
  const patchAnn = (kind: Kind, id: number, mut: (a: AnyAnn) => void) => {
    const cur = anns();
    const list = (cur[LIST[kind]] as AnyAnn[]).map((x) => {
      if (x.id !== id) return x;
      const clone = structuredClone(x);
      mut(clone);
      return clone;
    });
    setAnns({ ...cur, [LIST[kind]]: list });
  };

  // A box as it is on screen now. Only masks differ from what is kept (see `maskView`).
  const boxGeom = (b: BoxAnn): number[] => {
    const { x, y, w, h } = b.rect;
    return b.shape === "Mask" ? shownMask([x, y, w, h]) : [x, y, w, h];
  };
  const shownMask = ([x, y, w, h]: number[]): number[] => {
    const [sx, sy, ox, oy] = maskView();
    return [x * sx + ox, y * sy + oy, w * sx, h * sy];
  };
  // The other way round: what to keep for a mask drawn or moved to `g` on screen.
  const keptMask = (g: number[]): number[] => {
    const [sx, sy, ox, oy] = maskView();
    return [(g[0] - ox) / sx, (g[1] - oy) / sy, g[2] / sx, g[3] / sy];
  };
  const isMaskId = (kind: Kind, id: number) =>
    kind === "box" && anns().highlights.some((b) => b.id === id && b.shape === "Mask");
  const keptGeom = (kind: Kind, id: number, g: number[]): number[] => (isMaskId(kind, id) ? keptMask(g) : g);
  /** An item's geometry moved on screen by (`dx`, `dy`). A mask can reach past the edge of a
   *  zoomed picture, so it is kept inside the whole picture and not inside what shows. */
  const moveItem = (kind: Kind, id: number, g: number[], dx: number, dy: number): number[] => {
    if (!isMaskId(kind, id)) return movedGeom(kind, g, dx, dy);
    const [sx, sy] = maskView();
    return shownMask(movedGeom(kind, keptMask(g), dx / sx, dy / sy));
  };

  /** The part of a move by (`dx`, `dy`) that every item can make: a group stops as one at the
   *  edge of the picture instead of being pushed together there. */
  const sharedMove = (items: { kind: Kind; id: number; orig: number[] }[], dx: number, dy: number): [number, number] => {
    let [mx, my] = [dx, dy];
    for (const { kind, id, orig } of items) {
      const g = moveItem(kind, id, orig, mx, my);
      if (Math.abs(g[0] - orig[0]) < Math.abs(mx)) mx = g[0] - orig[0];
      if (Math.abs(g[1] - orig[1]) < Math.abs(my)) my = g[1] - orig[1];
    }
    return [mx, my];
  };

  // Geometry of an annotation as a flat number[] (for the drag override + live updates).
  const geomOf = (kind: Kind, id: number): number[] => {
    if (kind === "box") return boxGeom(anns().highlights.find((a) => a.id === id)!);
    if (kind === "arrow") {
      const a = anns().arrows.find((x) => x.id === id)!;
      return [a.from[0], a.from[1], a.to[0], a.to[1]];
    }
    if (kind === "stroke") return strokeBox(anns().strokes.find((x) => x.id === id)!.points);
    const t = anns().texts.find((x) => x.id === id)!;
    return [t.pos[0], t.pos[1]];
  };
  // Per-ID drag selector so pointermove updates only invalidate the actively dragged
  // annotation(s); every unrelated annotation on Stage stays completely untouched.
  const draggedKeys = createMemo<string | Set<string> | null>(
    () => {
      const d = drag();
      if (!d) return null;
      if (d.mode === "move") {
        if (!d.group?.length) return selKey(d.kind, d.id);
        const keys = new Set<string>([selKey(d.kind, d.id)]);
        for (const m of d.group) keys.add(selKey(m.kind, m.id));
        return keys;
      }
      if (d.mode === "resize") return selKey(d.kind, d.id);
      if (d.mode === "scale-text") return `font:${d.id}`;
      return null;
    },
    null,
    {
      equals: (prev, next) => {
        if (prev === next) return true;
        if (!prev || !next || typeof prev === "string" || typeof next === "string") return false;
        if (prev.size !== next.size) return false;
        for (const k of prev) if (!next.has(k)) return false;
        return true;
      },
    },
  );
  const isDraggingKey = createSelector<string | Set<string> | null, string>(
    draggedKeys,
    (key, source) => (source === null ? false : typeof source === "string" ? source === key : source.has(key)),
  );
  // The geometry the overlay should draw for an item (drag override if it is being dragged).
  // When callers pass the row's own `fallback`, untouched annotations never subscribe to
  // `anns()` or `drag()` on edits/drags of unrelated items.
  const liveGeom = (kind: Kind, id: number, fallback?: number[]): number[] => {
    if (isDraggingKey(selKey(kind, id))) {
      const d = drag();
      if (d && (d.mode === "move" || d.mode === "resize") && d.kind === kind && d.id === id) return d.geom;
      if (d && d.mode === "move" && d.group) {
        const m = d.group.find((x) => x.kind === kind && x.id === id);
        if (m) return m.geom;
      }
    }
    return fallback ?? geomOf(kind, id);
  };
  /** Edits sent with the same `tag` right after each other are one undo step. */
  const applyGeom = async (kind: Kind, id: number, shown: number[], tag?: string) => {
    const g = keptGeom(kind, id, shown);
    if (kind === "box") await invoke("update_box", { id, x: g[0], y: g[1], w: g[2], h: g[3], tag });
    else if (kind === "arrow")
      await invoke("update_arrow", { id, fx: g[0], fy: g[1], tx: g[2], ty: g[3], tag });
    else if (kind === "stroke") {
      const st = anns().strokes.find((x) => x.id === id);
      if (st) await invoke("update_stroke", { id, points: mapStroke(st.points, g), tag });
    } else await invoke("update_text", { id, x: g[0], y: g[1], tag });
  };
  /** A tag of its own for one gesture that edits several things. */
  let gestures = 0;
  const gestureTag = (what: string) => `${what}:${++gestures}`;
  // Approximate width of a text label in normalized-X space (glyph width is in height-
  // fraction units; convert to width fraction). Shared by hit-testing and resize handles.
  // A label's measured size (normalized): its widest line, and all its lines.
  const textWNorm = (t: TextAnn, font = t.font_size) =>
    Math.max(textBox(t, font * stage().h).w / Math.max(stage().w, 1), 0.02);
  const textHNorm = (t: TextAnn, font = t.font_size) =>
    t.text.split("\n").length * LINE_HEIGHT * font;
  // The live font size for a text label (the scale-text drag override, else the stored size).
  const liveFont = (id: number, fallback: number) => {
    if (isDraggingKey(`font:${id}`)) {
      const d = drag();
      if (d && d.mode === "scale-text" && d.id === id) return d.cur;
    }
    return fallback;
  };
  // ── hit testing (normalized) ─────────────────────────────────────────────────────
  const TOL = () => 11 / Math.max(stage().w, stage().h); // ~11px grab radius in normalized space
  const handleAt = (p: Vec2): string | null => {
    const s = selected();
    if (!s) return null;
    const g = liveGeom(s.kind, s.id);
    const near = (hx: number, hy: number) => Math.hypot(p.x - hx, p.y - hy) <= TOL() * 1.4;
    if (s.kind === "box" || s.kind === "stroke") {
      const [x, y, w, h] = g;
      if (near(x, y)) return "nw";
      if (near(x + w, y)) return "ne";
      if (near(x, y + h)) return "sw";
      if (near(x + w, y + h)) return "se";
    } else if (s.kind === "arrow") {
      if (near(g[0], g[1])) return "from";
      if (near(g[2], g[3])) return "to";
    } else if (s.kind === "text") {
      const t = anns().texts.find((x) => x.id === s.id);
      if (t) {
        const pos = v2(t.pos);
        const w = textWNorm(t);
        const h = textHNorm(t);
        if (near(pos.x, pos.y)) return "nw";
        if (near(pos.x + w, pos.y)) return "ne";
        if (near(pos.x, pos.y + h)) return "sw";
        if (near(pos.x + w, pos.y + h)) return "se";
      }
    }
    return null;
  };
  // Topmost first, the way the canvas stacks them: text over arrows over pen strokes over
  // boxes, and within
  // each kind the later one on top. A label sitting on a box is picked, not the box.
  const hitTest = (p: Vec2): Selection | null => {
    for (const t of [...anns().texts].reverse()) {
      if (!inView(t.range, false)) continue;
      const pos = v2(t.pos);
      if (t.badge) {
        const r = t.font_size * 0.92 * stage().h;
        const near = Math.hypot((p.x - pos.x) * stage().w, (p.y - pos.y) * stage().h) <= r + 4;
        if (near) return { kind: "text", id: t.id };
        continue;
      }
      const [w, h] = [textWNorm(t), textHNorm(t)];
      if (p.x >= pos.x - TOL() && p.x <= pos.x + w + TOL() && p.y >= pos.y - TOL() && p.y <= pos.y + h + TOL())
        return { kind: "text", id: t.id };
    }
    for (const a of [...anns().arrows].reverse()) {
      if (!inView(a.range, false)) continue;
      // In pixels, and along the bow: that is the line the user sees.
      const [from, to] = [px(v2(a.from)), px(v2(a.to))];
      if (distToCurve(px(p), from, arrowCtrl(from, to, a.curve ?? 0), to) <= 16) return { kind: "arrow", id: a.id };
    }
    for (const st of [...anns().strokes].reverse()) {
      if (!inView(st.range, false)) continue;
      const { w, h } = stage();
      if (strokeDist(p, st.points, w, h) <= Math.max(9, (st.thickness * h) / 2 + 5)) return { kind: "stroke", id: st.id };
    }
    for (const b of [...anns().highlights].reverse()) {
      if (!inView(b.range, false)) continue;
      const [x, y, w, h] = boxGeom(b);
      if (p.x >= x - TOL() && p.x <= x + w + TOL() && p.y >= y - TOL() && p.y <= y + h + TOL())
        return { kind: "box", id: b.id };
    }
    return null;
  };

  // Snap a moved annotation's geometry to the canvas edges/center (0, 0.5, 1) within a
  // pixel-constant threshold, shifting the whole element and flashing crosshair guides.
  const CANVAS_SNAPS = [0, 0.5, 1];
  const snapMoveGeom = (kind: Kind, g: number[]): number[] => {
    const tx = 8 / Math.max(stage().w, 1);
    const ty = 8 / Math.max(stage().h, 1);
    let xs: number[];
    let ys: number[];
    if (kind === "box" || kind === "stroke") {
      xs = [g[0], g[0] + g[2] / 2, g[0] + g[2]];
      ys = [g[1], g[1] + g[3] / 2, g[1] + g[3]];
    } else if (kind === "arrow") {
      xs = [g[0], g[2], (g[0] + g[2]) / 2];
      ys = [g[1], g[3], (g[1] + g[3]) / 2];
    } else {
      xs = [g[0]];
      ys = [g[1]];
    }
    let offX = 0;
    let gx: number | null = null;
    let bestX = tx;
    for (const x of xs)
      for (const s of CANVAS_SNAPS) {
        const dd = Math.abs(x - s);
        if (dd < bestX) {
          bestX = dd;
          offX = s - x;
          gx = s;
        }
      }
    let offY = 0;
    let gy: number | null = null;
    let bestY = ty;
    for (const y of ys)
      for (const s of CANVAS_SNAPS) {
        const dd = Math.abs(y - s);
        if (dd < bestY) {
          bestY = dd;
          offY = s - y;
          gy = s;
        }
      }
    const ng = g.slice();
    ng[0] += offX;
    ng[1] += offY;
    if (kind === "arrow") {
      ng[2] += offX;
      ng[3] += offY;
    }
    setSnapX(gx);
    setSnapY(gy);
    return ng;
  };

  // ── pointer interaction on the overlay ───────────────────────────────────────────
  // Chromium (and so WebView2) reports `detail` 0 on pointerdown, so presses are counted
  // here: a second press soon after the first, in about the same place, is a double-click.
  let lastPress = { t: -1e9, x: 0, y: 0, n: 0 };
  const pressCount = (e: PointerEvent) => {
    const near = Math.hypot(e.clientX - lastPress.x, e.clientY - lastPress.y) <= 6;
    const n = e.timeStamp - lastPress.t < 450 && near ? lastPress.n + 1 : 1;
    lastPress = { t: e.timeStamp, x: e.clientX, y: e.clientY, n };
    return Math.max(n, e.detail);
  };
  let canvasMoved = false;
  let canvasDownX = 0;
  let canvasDownY = 0;
  const onPointerDown = async (e: PointerEvent) => {
    // The right button opens the context menu; only the left one draws and drags.
    if (!hasClip() || e.button !== 0) return;
    frameCanvas.cancel();
    canvasMoved = false;
    canvasDownX = e.clientX;
    canvasDownY = e.clientY;
    const presses = pressCount(e);
    try { (e.currentTarget as Element).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    captureStageRect();
    const p = norm(e);
    const activeTool = tool();

    if (activeTool === "text") {
      // Optimistic creation: the label appears, is selected, and its inline editor opens
      // THIS frame under a negative temp id. The engine call runs in the background and
      // the temp id is remapped to the real one when it resolves. Any action that needs
      // the real id (empty-text delete, duplicate, copy) awaits `ensureRealId` first.
      const tempId = -Date.now() - Math.floor(Math.random() * 1e6);
      const t0 = addMoment();
      const cur = anns();
      const temp: TextAnn = {
        id: tempId,
        text: t("Text"),
        pos: [p.x, p.y],
        font_size: 0.05,
        color: { r: 255, g: 255, b: 255, a: 1 },
        bold: true,
        italic: false,
        background: false,
        font: "",
        range: {
          start: Math.max(0, t0 - 0.2),
          end: Math.min(duration(), t0 + 2.8),
          fade_in: 0.15,
          fade_out: 0.25,
        },
      };
      setAnns({ ...cur, texts: [...cur.texts, temp] });
      setDirty(true);
      setSelZoom(null);
      setSelSpeed(null);
      setSelCut(null);
      clearExtra();
      setSelected({ kind: "text", id: tempId });
      // The inline editor must NOT open during pointerdown: the compatibility mousedown
      // that fires right after this listener would pull focus (its default action) and
      // blur the freshly mounted input, closing it instantly. This is the same focus race
      // documented for double-click inline editing; mounting on pointerup sidesteps it.
      // `resolvedId` tracks the temp-to-real remap so a fast engine response (which
      // re-points the selection BEFORE the user releases the button) still opens.
      let resolvedId = tempId;
      window.addEventListener(
        "pointerup",
        () => {
          const sid = selected()?.id;
          if (sid === tempId || sid === resolvedId) beginTextEdit(sid, true);
        },
        { once: true },
      );
      if (!toolLock()) setTool("select");
      const creation = (async () => {
        const realId = await invoke<number>("add_text", { text: temp.text, x: p.x, y: p.y, t: t0 });
        resolvedId = realId;
        realIds.set(tempId, realId);
        const cs = anns();
        const activeTool = cs.texts.find((x) => x.id === tempId);
        if (activeTool) activeTool.id = realId;
        // One update, so the open inline editor never sees its label missing and closes.
        batch(() => {
          setAnns({ ...cs, texts: [...cs.texts] });
          if (selected()?.id === tempId) setSelected({ kind: "text", id: realId });
          if (editingText() === tempId) setEditingText(realId);
        });
        if (editOrigin?.id === tempId) editOrigin.id = realId;
        return realId;
      })();
      pendingTemp.set(tempId, creation);
      void creation
        .then(async () => {
          pendingTemp.delete(tempId);
          // Words typed while the label was being made come first, or the refresh would put
          // "Text" back over them.
          await editsDrained;
          await refresh();
          await pushSeek(playhead());
        })
        .catch(async (e) => {
          pendingTemp.delete(tempId);
          const cs = anns();
          setAnns({ ...cs, texts: cs.texts.filter((x) => x.id !== tempId) });
          if (selected()?.id === tempId) setSelected(null);
          if (editingText() === tempId) setEditingText(null);
          toast(t("Could not add text: {why}", { why: friendlyError(e) }), "error");
        });
      return;
    }
    if (activeTool === "arrow") {
      setDrag({ mode: "create-arrow", start: p, cur: p });
      return;
    }
    if (activeTool === "step") {
      void (async () => {
        try {
          const id = await invoke<number>("add_step", { x: p.x, y: p.y, t: addMoment() });
          await refresh();
          await pushSeek(playhead());
          selectAnnotation("text", id);
          if (!toolLock()) setTool("select");
        } catch (err) {
          fail(t("Could not add the step"), err);
        }
      })();
      return;
    }
    if (activeTool === "pen") {
      setDrag({ mode: "create-stroke", pts: [p], marker: penLook().marker });
      return;
    }
    if (activeTool === "zoom") {
      setDrag({ mode: "create-zoom", start: p, cur: p });
      return;
    }
    if (activeTool === "shape") {
      setDrag({ mode: shapeEllipse() ? "create-ellipse" : "create-box", start: p, cur: p });
      return;
    }
    if (activeTool === "highlight") {
      setDrag({ mode: "create-highlight", start: p, cur: p });
      return;
    }
    if (activeTool === "mask") {
      setDrag({ mode: "create-mask", start: p, cur: p });
      return;
    }
    if (activeTool === "spotlight") {
      setDrag({ mode: "create-spotlight", start: p, cur: p });
      return;
    }

    // Second click of a double-click on a text label → inline edit. Detected here (see
    // pressCount) because pointer capture can swallow the synthesized dblclick event.
    if (presses >= 2) {
      const hit = hitTest(p);
      if (hit?.kind === "text") {
        setDrag(null);
        // Release the pointer capture grabbed at the top of this handler so the pending
        // pointerup resolves normally on the window.
        try {
          (e.currentTarget as Element).releasePointerCapture(e.pointerId);
        } catch {
          /* capture already released */
        }
        setSelected(hit);
        // Open the inline editor on the double-click's RELEASE, not here on its press.
        //
        // Verified root cause of the "editor opens then instantly closes / now nothing shows"
        // regression: the second click dispatches `pointerdown` → (microtask checkpoint) →
        // `mousedown` → `pointerup` → `mouseup` → `click` → `dblclick`. If we `setEditingText`
        // here, Solid mounts the <input> and the ref focuses it in the microtask that runs
        // immediately after THIS pointerdown listener, i.e. BEFORE the compatibility
        // `mousedown`. `mousedown`'s (uncancelled) default action then runs the HTML focusing
        // steps on the non-focusable overlay, pulling focus off the freshly-focused input; its
        // onBlur fires, `finishTextEdit()` commits + unmounts it, and the editor vanishes in the
        // same frame. Releasing pointer capture alone never helped because the focus theft is the
        // `mousedown` default action, not the capture. (The Text-TOOL create path is immune only
        // because its `setEditingText` runs after an awaited `invoke`, i.e. after every mouse
        // event of that click has already fired.)
        //
        // The focus-changing default action is bound to `mousedown` (press). Deferring the mount
        // to the gesture's `pointerup` (release) means we mount + focus AFTER `mousedown` has
        // passed; the trailing `mouseup`/`click`/`dblclick` carry no focus default, so the input
        // keeps focus until the user blurs / presses Enter / Esc. This is event-driven (no timer).
        const id = hit.id;
        window.addEventListener("pointerup", () => beginTextEdit(id), { once: true });
        return;
      }
    }

    // select tool: handle → resize, body → move, empty → deselect (see the fall-through below)
    const h = handleAt(p);
    if (h && selected()) {
      const s = selected()!;
      if (s.kind === "text") {
        // Corner-resize a text label = scale its font, anchored to the opposite corner.
        const tx = anns().texts.find((x) => x.id === s.id)!;
        const pos = v2(tx.pos);
        const w = textWNorm(tx);
        const ht = textHNorm(tx);
        const opp: Record<string, Vec2> = {
          nw: { x: pos.x + w, y: pos.y + ht },
          ne: { x: pos.x, y: pos.y + ht },
          sw: { x: pos.x + w, y: pos.y },
          se: { x: pos.x, y: pos.y },
        };
        const anchor = opp[h];
        const startDist = Math.hypot(p.x - anchor.x, p.y - anchor.y) || 1e-4;
        setDrag({ mode: "scale-text", id: s.id, anchor, startFont: tx.font_size, startDist, cur: tx.font_size });
        return;
      }
      const g = geomOf(s.kind, s.id);
      setDrag({ mode: "resize", kind: s.kind, id: s.id, handle: h, orig: g, geom: g.slice() });
      return;
    }
    const hit = hitTest(p);
    if (hit) {
      // Shift/Ctrl-click toggles the item in/out of the multi-selection (no drag).
      if (e.shiftKey || e.ctrlKey || e.metaKey) {
        toggleSelect(hit.kind, hit.id);
        return;
      }
      // Plain click on a NEW / lone item replaces the selection; plain click on a member of an
      // existing multi-selection keeps the whole group so the drag below moves all of it.
      if (!isSelected(hit.kind, hit.id) || selCount() <= 1) {
        setSelZoom(null);
        setSelSpeed(null);
        setSelCut(null);
        clearExtra();
        setSelected(hit);
      }
      const group = selectionAll()
        .filter((s) => !(s.kind === hit.kind && s.id === hit.id))
        .map((s) => {
          const gg = geomOf(s.kind, s.id);
          return { kind: s.kind, id: s.id, orig: gg, geom: gg.slice() };
        });
      const g = geomOf(hit.kind, hit.id);
      setDrag({ mode: "move", kind: hit.kind, id: hit.id, grab: p, orig: g, geom: g.slice(), group });
      return;
    }
    // Clicking empty canvas deselects, the trivial "get me out of this" gesture users expect
    // (Figma/Excalidraw). The inspector column stays reserved while a clip is loaded (it falls
    // back to a hint), so clearing the selection never reflows the canvas.
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    clearExtra();
  };

  // Every pointer position of a pen stroke, including the ones the browser coalesced and the
  // ones between animation frames (onPointerMove runs once a frame), so fast lines stay round.
  const trackStroke = (e: PointerEvent) => {
    const d = drag();
    if (d?.mode !== "create-stroke") return;
    const { w, h } = stage();
    for (const ev of e.getCoalescedEvents?.() ?? [e]) {
      const p = norm(ev);
      const last = d.pts[d.pts.length - 1];
      if (Math.hypot((p.x - last.x) * w, (p.y - last.y) * h) >= 1.5) d.pts.push(p);
    }
  };
  const onPointerMove = (e: PointerEvent) => {
    const d = drag();
    if (!d) return;
    canvasMoved = true;
    if (d.mode === "create-stroke") {
      setDrag({ ...d });
      return;
    }
    const p = norm(e);
    if (
      d.mode === "create-arrow" ||
      d.mode === "create-zoom" ||
      d.mode === "create-box" ||
      d.mode === "create-ellipse" ||
      d.mode === "create-highlight" ||
      d.mode === "create-mask" ||
      d.mode === "create-spotlight"
    ) {
      setDrag({ ...d, cur: constrained(d.mode, d.start, p, e.shiftKey, stage().w / stage().h) });
      return;
    }
    if (d.mode === "scale-text") {
      // Font scales with the cursor's distance from the anchored opposite corner.
      const dist = Math.hypot(p.x - d.anchor.x, p.y - d.anchor.y);
      const f = Math.min(0.2, Math.max(0.02, (d.startFont * dist) / d.startDist));
      setDrag({ ...d, cur: f });
      return;
    }
    if (d.mode === "move") {
      const og = d.orig;
      const all = [{ kind: d.kind, id: d.id, orig: og }, ...(d.group ?? [])];
      const [dx, dy] = sharedMove(all, p.x - d.grab.x, p.y - d.grab.y);
      let g = snapMoveGeom(d.kind, moveItem(d.kind, d.id, og, dx, dy));
      // Translate the rest of the multi-selection by the SAME net delta the primary took
      // (post-snap), so the group moves rigidly and snapping keys off the primary alone.
      let group = d.group;
      if (group?.length) {
        let [ndx, ndy] = [g[0] - og[0], g[1] - og[1]];
        const [sx, sy] = sharedMove(all, ndx, ndy);
        if (Math.abs(sx - ndx) > 1e-9 || Math.abs(sy - ndy) > 1e-9) {
          // The snap would push another item over the edge: the group stays where it fits.
          [ndx, ndy] = [dx, dy];
          g = moveItem(d.kind, d.id, og, dx, dy);
          setSnapX(null);
          setSnapY(null);
        }
        group = group.map((m) => ({ ...m, geom: moveItem(m.kind, m.id, m.orig, ndx, ndy) }));
      }
      setDrag({ ...d, geom: g, group });
    } else if (d.mode === "resize") {
      const og = d.orig;
      let g = og.slice();
      if (d.kind === "box" || d.kind === "stroke") {
        let [x, y, w, h] = og;
        let x2 = x + w;
        let y2 = y + h;
        if (d.handle.includes("w")) x = p.x;
        if (d.handle.includes("e")) x2 = p.x;
        if (d.handle.includes("n")) y = p.y;
        if (d.handle.includes("s")) y2 = p.y;
        g = [Math.min(x, x2), Math.min(y, y2), Math.abs(x2 - x), Math.abs(y2 - y)];
      } else if (d.kind === "arrow") {
        g = d.handle === "from" ? [p.x, p.y, og[2], og[3]] : [og[0], og[1], p.x, p.y];
      }
      setDrag({ ...d, geom: g });
    }
  };

  const onCanvasCancel = () => {
    frameCanvas.cancel();
    canvasMoved = false;
    clearStageRect();
    setDrag(null);
    setSnapX(null);
    setSnapY(null);
  };

  const onPointerUp = async (e: PointerEvent) => {
    let d = drag();
    if (!d) {
      frameCanvas.cancel();
      canvasMoved = false;
      clearStageRect();
      return;
    }
    if (d.mode === "move" || d.mode === "resize" || d.mode === "scale-text") {
      // Flush exact release coordinates when the pointer moved (skip stationary clicks so
      // clicking an annotation near a guide never triggers snapMoveGeom).
      const moved =
        frameCanvas.pending() ||
        canvasMoved ||
        Math.hypot(e.clientX - canvasDownX, e.clientY - canvasDownY) > 0;
      if (moved) {
        frameCanvas.flush(e, onPointerMove);
        d = drag();
      } else {
        frameCanvas.cancel();
      }
      if (!d) {
        canvasMoved = false;
        clearStageRect();
        return;
      }
    } else {
      frameCanvas.cancel();
    }
    canvasMoved = false;
    setSnapX(null);
    setSnapY(null);
    const raw = norm(e);
    clearStageRect();
    const aspect = stage().w / stage().h;
    const p = "start" in d ? constrained(d.mode, d.start as Vec2, raw, e.shiftKey, aspect) : raw;
    if (d.mode === "create-zoom") {
      setDrag(null);
      await addZoomAimed(zoomFrame(d.start, p, zoomStrength()));
      if (!toolLock()) setTool("select");
    } else if (d.mode === "create-arrow") {
      setDrag(null);
      if (Math.hypot(p.x - d.start.x, p.y - d.start.y) > 0.01) {
        try {
          // The next arrow looks like the last one.
          const id = await invoke<number>("add_arrow", {
            fx: d.start.x,
            fy: d.start.y,
            tx: p.x,
            ty: p.y,
            t: addMoment(),
            color: arrowLook().color,
            thickness: arrowLook().thickness,
          });
          await refresh();
          await pushSeek(playhead());
          setSelZoom(null);
          setSelSpeed(null);
          setSelCut(null);
          clearExtra();
          setSelected({ kind: "arrow", id });
          if (!toolLock()) setTool("select");
        } catch (err) {
          fail(t("Could not add the arrow"), err);
        }
      }
    } else if (
      d.mode === "create-box" ||
      d.mode === "create-ellipse" ||
      d.mode === "create-highlight" ||
      d.mode === "create-mask" ||
      d.mode === "create-spotlight"
    ) {
      const cmd = {
        "create-box": "add_box",
        "create-ellipse": "add_ellipse",
        "create-mask": "add_mask",
        "create-spotlight": "add_spotlight",
        "create-highlight": "add_highlighter",
      }[d.mode];
      setDrag(null);
      const drawn = [
        Math.min(d.start.x, p.x),
        Math.min(d.start.y, p.y),
        Math.abs(p.x - d.start.x),
        Math.abs(p.y - d.start.y),
      ];
      if (drawn[2] > 0.01 && drawn[3] > 0.01) {
        const [x, y, w, h] = d.mode === "create-mask" ? keptMask(drawn) : drawn;
        try {
          const id = await invoke<number>(cmd, { x, y, w, h, t: addMoment() });
          await refresh();
          await pushSeek(playhead());
          setSelZoom(null);
          setSelSpeed(null);
          setSelCut(null);
          clearExtra();
          setSelected({ kind: "box", id });
          if (!toolLock()) setTool("select");
        } catch (err) {
          fail(t("Could not add the shape"), err);
        }
      }
    } else if (d.mode === "create-stroke") {
      setDrag(null);
      const { w, h } = stage();
      const pts = simplify(smooth([...d.pts, p]), 0.35, w, h);
      const look = penLook();
      try {
        const id = await invoke<number>("add_stroke", {
          points: pts.map((q) => [clamp01(q.x), clamp01(q.y)]),
          color: look.color,
          thickness: look.width,
          t: addMoment(),
        });
        await refresh();
        await pushSeek(playhead());
        setSelZoom(null);
        setSelSpeed(null);
        setSelCut(null);
        clearExtra();
        // The pen stays in hand for the next line; the new one is selected once you put it down.
        if (tool() === "pen") setSelected(null);
        else setSelected({ kind: "stroke", id });
      } catch (err) {
        fail(t("Could not draw"), err);
      }
    } else if (d.mode === "scale-text") {
      const f = d.cur;
      setDrag(null);
      if (f === d.startFont) return;
      try {
        await invoke("update_text", { id: d.id, fontSize: f });
      } catch (err) {
        fail(t("Resize failed"), err);
      }
      await refresh();
      await pushSeek(playhead());
    } else {
      // A plain click moved nothing: writing the same place back would mark the project
      // edited and throw away Redo.
      if (d.geom.every((v, i) => v === d.orig[i])) {
        setDrag(null);
        return;
      }
      // Commit the moved/resized geometry and refresh the source of truth BEFORE clearing
      // the drag, so the overlay never flashes back to the pre-drag position for a frame.
      // A rejected commit still clears the drag: the refresh puts back the engine's truth.
      try {
        // The whole group is one undo step.
        const tag = gestureTag(d.mode);
        await applyGeom(d.kind, d.id, d.geom, tag);
        if (d.mode === "move" && d.group) {
          for (const m of d.group) await applyGeom(m.kind, m.id, m.geom, tag);
        }
      } catch (err) {
        fail(d.mode === "move" ? t("Move failed") : t("Resize failed"), err);
      }
      await refresh();
      setDrag(null);
      // Hidden areas are drawn by the engine, so the picture has to follow them.
      await pushSeek(playhead());
    }
  };

  // ── selected-element editing ─────────────────────────────────────────────────────
  const selectedText = () => {
    const s = selected();
    return s?.kind === "text" ? anns().texts.find((t) => t.id === s.id) : undefined;
  };
  const selectedBox = () => {
    const s = selected();
    return s?.kind === "box" ? anns().highlights.find((b) => b.id === s.id) : undefined;
  };
  const selectedArrow = () => {
    const s = selected();
    return s?.kind === "arrow" ? anns().arrows.find((a) => a.id === s.id) : undefined;
  };
  const selectedStroke = () => {
    const s = selected();
    return s?.kind === "stroke" ? anns().strokes.find((a) => a.id === s.id) : undefined;
  };
  // Switch the selected stroke between the pen and the marker look (color, width, opacity).
  const setStrokeLook = (marker: boolean) => {
    const st = selectedStroke();
    if (!st) return;
    const look = marker ? PEN_LOOKS.marker : PEN_LOOKS.pen;
    const { id } = st;
    patchAnn("stroke", id, (a) => {
      (a as StrokeAnn).color = look.color;
      (a as StrokeAnn).thickness = look.width;
    });
    void (async () => {
      try {
        const { r, g, b, a } = look.color;
        const tag = gestureTag("look");
        await invoke("set_annotation_color", { id, r, g, b, tag });
        await invoke("set_annotation_opacity", { id, a, tag });
        await invoke("set_annotation_style", { id, thickness: look.width, tag });
        await refresh();
      } catch (e) {
        await refresh();
        toast(t("Could not restyle: {why}", { why: friendlyError(e) }), "error");
      }
    })();
  };
  // The inspector "Content" field is seeded from the model while it is NOT focused, so the
  // async edit→refresh round-trip can't reset the caret to the end mid-typing. Another label
  // being picked seeds it either way: a press on the canvas selects before the field loses
  // the focus, and it would go on showing (and then overwrite the new label with) the old one's
  // words.
  let contentInput: HTMLTextAreaElement | undefined;
  let contentOf: number | undefined;
  createEffect(() => {
    const t = selectedText();
    const el = contentInput;
    if (!el || !t) return;
    if ((document.activeElement !== el || contentOf !== t.id) && el.value !== t.text) el.value = t.text;
    contentOf = t.id;
  });
  // Scrub-driven inspector edits (thickness / opacity / colour / font size / text) fire on
  // every pointer-move or keystroke, so they run through pushEdit, the same edit throttle
  // the inline text editor uses, to bound the invoke→refresh→seek round-trips. pushEdit
  // appends the seek and always lets the trailing value land, so the drag-end value sticks.
  const editStyle = (patch: { thickness?: number; filled?: boolean; radius?: number; curve?: number }) => {
    const s = selected();
    if (!s) return;
    const { id, kind } = s;
    if (kind === "arrow" && patch.thickness !== undefined) {
      const thickness = patch.thickness;
      setArrowLook((look) => ({ ...look, thickness }));
    }
    pushEdit(
      // One key per property: a thickness still waiting must not be dropped for a curve.
      `sty:${id}:${Object.keys(patch).join()}`,
      () =>
        patchAnn(kind, id, (a) => {
          if (patch.thickness !== undefined) (a as ArrowAnn).thickness = patch.thickness;
          if (patch.curve !== undefined && kind === "arrow") (a as ArrowAnn).curve = patch.curve;
          if (patch.filled !== undefined && kind === "box") (a as BoxAnn).filled = patch.filled;
          if (patch.radius !== undefined && kind === "box") (a as BoxAnn).radius = patch.radius;
        }),
      async () => {
        await invoke("set_annotation_style", { id: await ensureRealId(id), ...patch });
        await refresh();
      },
    );
  };
  const setShape = (ellipse: boolean) => {
    const s = selected();
    if (s?.kind !== "box") return;
    const { id } = s;
    patchAnn("box", id, (a) => (a as BoxAnn).shape = ellipse ? "Ellipse" : "Rect");
    void (async () => {
      try {
        await invoke("set_highlight_shape", { id, ellipse });
        await refresh();
        await pushSeek(playhead());
      } catch (e) {
        await refresh();
        toast(t("Shape failed: {why}", { why: friendlyError(e) }), "error");
      }
    })();
  };
  // Whether a hide mask pixelates or blacks out. Drawn by the engine, so it needs a new frame.
  const setMaskPixelate = (pixelate: boolean) => {
    const s = selected();
    if (s?.kind !== "box") return;
    const { id } = s;
    patchAnn("box", id, (a) => {
      (a as BoxAnn).pixelate = pixelate;
    });
    void (async () => {
      try {
        await invoke("set_mask_pixelate", { id, pixelate });
        await refresh();
        await pushSeek(playhead());
      } catch (e) {
        await refresh();
        toast(t("Could not change it: {why}", { why: friendlyError(e) }), "error");
      }
    })();
  };
  const setArrowStyle = (style: "arrow" | "line" | "double") => {
    const s = selected();
    if (s?.kind !== "arrow") return;
    const { id } = s;
    patchAnn("arrow", id, (a) => {
      (a as ArrowAnn).style = style === "arrow" ? "Arrow" : style === "line" ? "Line" : "DoubleArrow";
    });
    void (async () => {
      try {
        await invoke("set_arrow_style", { id, style });
        await refresh();
        await pushSeek(playhead());
      } catch (e) {
        await refresh();
        toast(t("Style failed: {why}", { why: friendlyError(e) }), "error");
      }
    })();
  };
  const setOpacity = (a: number) => {
    const s = selected();
    if (!s) return;
    const { id, kind } = s;
    pushEdit(
      `opa:${id}`,
      () =>
        patchAnn(kind, id, (ann) => {
          const c = (ann as TextAnn).color;
          (ann as TextAnn).color = { ...c, a };
        }),
      async () => {
        await invoke("set_annotation_opacity", { id: await ensureRealId(id), a });
        await refresh();
      },
    );
  };
  const isMask = () => selectedBox()?.shape === "Mask";
  const isSpotlight = () => selectedBox()?.shape === "Spotlight";
  const inspTitle = () => {
    const s = selected()!;
    if (s.kind === "box") {
      const b = selectedBox();
      return b ? boxLabel(b) : t("Box");
    }
    if (s.kind === "arrow") return selectedArrow()?.style === "Line" ? t("Line") : t("Arrow");
    if (s.kind === "stroke") {
      const st = selectedStroke();
      return st && isMarker(st) ? t("Marker") : t("Pen");
    }
    return t("Text");
  };
  const selectedColor = (): Color | undefined => {
    const s = selected();
    if (!s) return undefined;
    if (s.kind === "text") return anns().texts.find((t) => t.id === s.id)?.color;
    return annOf(s.kind, s.id)?.color;
  };
  const setColor = (hex: string) => {
    const s = selected();
    if (!s) return;
    const { id, kind } = s;
    const c = hexRgb(hex);
    if (kind === "arrow") setArrowLook((look) => ({ ...look, color: { ...look.color, ...c } }));
    pushEdit(
      `col:${id}`,
      () =>
        patchAnn(kind, id, (ann) => {
          (ann as TextAnn).color = { ...(ann as TextAnn).color, ...c };
        }),
      async () => {
        await invoke("set_annotation_color", { id: await ensureRealId(id), r: c.r, g: c.g, b: c.b });
        await refresh();
      },
    );
  };
  const editText = (text: string) => {
    const s = selected();
    if (s?.kind !== "text") return;
    const { id } = s;
    pushEdit(
      `text:${id}`,
      () => patchAnn("text", id, (a) => (a as TextAnn).text = text),
      async () => {
        await invoke("update_text", { id: await ensureRealId(id), text });
        await refresh();
      },
    );
  };
  const editFontSize = (size: number) => {
    const s = selected();
    if (s?.kind !== "text") return;
    const { id } = s;
    pushEdit(
      `fs:${id}`,
      () => patchAnn("text", id, (a) => (a as TextAnn).font_size = size),
      async () => {
        await invoke("update_text", { id: await ensureRealId(id), fontSize: size });
        await refresh();
      },
    );
  };
  const editTextStyle = (patch: {
    bold?: boolean;
    italic?: boolean;
    background?: boolean;
    font?: string;
  }) => {
    const s = selected();
    if (s?.kind !== "text") return;
    const { id } = s;
    const field = Object.keys(patch)[0] ?? "style";
    pushEdit(
      `tstyle:${id}:${field}`,
      () => patchAnn("text", id, (a) => Object.assign(a, patch)),
      async () => {
        await invoke("update_text", { id: await ensureRealId(id), ...patch });
        await refresh();
        await pushSeek(playhead());
      },
    );
  };
  const selectedRange = (): TimeRange | undefined => {
    const s = selected();
    if (!s) return undefined;
    if (s.kind === "text") return anns().texts.find((t) => t.id === s.id)?.range;
    return annOf(s.kind, s.id)?.range;
  };
  const editRange = (start: number, end: number) => {
    const s = selected();
    if (!s || Number.isNaN(start) || Number.isNaN(end)) return;
    const { id, kind } = s;
    pushEdit(
      `range:${id}`,
      () =>
        patchAnn(kind, id, (a) => {
          const r = (a as TextAnn).range;
          (a as TextAnn).range = { ...r, start, end };
        }),
      async () => {
        await invoke("update_annotation_range", { id: await ensureRealId(id), start, end });
        await refresh();
        await pushSeek(playhead());
      },
    );
  };
  const editFades = (fadeIn: number, fadeOut: number) => {
    const s = selected();
    if (!s || Number.isNaN(fadeIn) || Number.isNaN(fadeOut)) return;
    const { id, kind } = s;
    pushEdit(
      `fades:${id}`,
      () =>
        patchAnn(kind, id, (a) => {
          const r = (a as TextAnn).range;
          (a as TextAnn).range = { ...r, fade_in: fadeIn, fade_out: fadeOut };
        }),
      async () => {
        await invoke("set_annotation_fades", { id: await ensureRealId(id), fadeIn, fadeOut });
        await refresh();
        await pushSeek(playhead());
      },
    );
  };
  // Delete the whole selection (primary + extras). A lone delete keeps today's behaviour
  // (empty, non-coalescing undo tag). A group delete passes ONE shared non-empty tag for the
  // run so the backend's snapshot() coalesces every removal into a single undo step.
  const deleteSelection = async () => {
    const all = selectionAll();
    if (all.length === 0) return;
    // Temp (optimistic) ids must become real before the engine can delete them.
    const resolved: Selection[] = [];
    for (const it of all) resolved.push({ kind: it.kind, id: await ensureRealId(it.id) });
    try {
      if (resolved.length === 1) {
        await invoke("delete_annotation", { id: resolved[0].id });
      } else {
        const tag = gestureTag("multidel");
        for (const it of resolved) await invoke("delete_annotation", { id: it.id, tag });
      }
    } catch (e) {
      fail(t("Delete failed"), e);
    }
    setSelected(null);
    await refresh();
    await pushSeek(playhead());
  };
  /** All currently selected annotations, resolved against the live annotation sets. */
  const selectedAnns = (): { kind: Kind; ann: AnyAnn }[] =>
    selectionAll().flatMap((s) => {
      const ann = annOf(s.kind, s.id);
      return ann ? [{ kind: s.kind, ann }] : [];
    });
  /** Apply a color to every non-mask annotation in the current multi-selection. */
  const setColorMulti = (hex: string) => {
    const items = selectedAnns().filter((x) => !(x.kind === "box" && (x.ann as BoxAnn).shape === "Mask"));
    if (items.length === 0) return;
    const c = hexRgb(hex);
    // The same items again while the picker is dragged: one undo step.
    const tag = `color:${items.map((x) => x.ann.id).join()}`;
    pushEdit(
      "col:multi",
      () => {
        for (const it of items) {
          patchAnn(it.kind, it.ann.id, (ann) => {
            (ann as TextAnn).color = { ...(ann as TextAnn).color, ...c };
          });
        }
      },
      async () => {
        for (const it of items) {
          const id = await ensureRealId(it.ann.id);
          await invoke("set_annotation_color", { id, r: c.r, g: c.g, b: c.b, tag });
        }
        await refresh();
      },
    );
  };
  /** Apply opacity to every non-mask annotation in the current multi-selection. */
  const setOpacityMulti = (a: number) => {
    const items = selectedAnns().filter((x) => !(x.kind === "box" && (x.ann as BoxAnn).shape === "Mask"));
    if (items.length === 0) return;
    const tag = `opacity:${items.map((x) => x.ann.id).join()}`;
    pushEdit(
      "opa:multi",
      () => {
        for (const it of items) {
          patchAnn(it.kind, it.ann.id, (ann) => {
            const col = (ann as TextAnn).color;
            (ann as TextAnn).color = { ...col, a };
          });
        }
      },
      async () => {
        for (const it of items) {
          const id = await ensureRealId(it.ann.id);
          await invoke("set_annotation_opacity", { id, a, tag });
        }
        await refresh();
      },
    );
  };
  /** Apply shared start and/or end timing bounds to every selected annotation. */
  const editRangeMulti = (patch: { start?: number; end?: number }) => {
    const items = selectedAnns();
    if (items.length === 0) return;
    const dur = duration();
    const updates = items.map((it) => {
      const r = it.ann.range;
      let start = patch.start !== undefined ? Math.max(0, Math.min(dur, patch.start)) : r.start;
      let end = patch.end !== undefined ? Math.max(0, Math.min(dur, patch.end)) : r.end;
      if (patch.start !== undefined && patch.end === undefined) end = Math.max(end, Math.min(dur, start + 0.1));
      if (patch.end !== undefined && patch.start === undefined) start = Math.min(start, Math.max(0, end - 0.1));
      if (end < start) [start, end] = [end, start];
      return { kind: it.kind, id: it.ann.id, start, end };
    });
    pushEdit(
      "range:multi",
      () => {
        for (const u of updates) {
          patchAnn(u.kind, u.id, (ann) => {
            const r = (ann as TextAnn).range;
            (ann as TextAnn).range = { ...r, start: u.start, end: u.end };
          });
        }
      },
      async () => {
        const tag = gestureTag("range");
        for (const u of updates) {
          const id = await ensureRealId(u.id);
          await invoke("update_annotation_range", { id, start: u.start, end: u.end, tag });
        }
        await refresh();
        await pushSeek(playhead());
      },
    );
  };
  /** Shift the multi-selection rigidly so its earliest item starts at the playhead. */
  const moveMultiToPlayhead = () => {
    const items = selectedAnns();
    if (items.length === 0) return;
    const dur = duration();
    const minStart = Math.min(...items.map((x) => x.ann.range.start));
    const maxEnd = Math.max(...items.map((x) => x.ann.range.end));
    const span = Math.max(0, maxEnd - minStart);
    const targetStart = Math.min(Math.max(0, playhead()), Math.max(0, dur - span));
    const delta = targetStart - minStart;
    const updates = items.map((it) => ({
      kind: it.kind,
      id: it.ann.id,
      start: Math.max(0, Math.min(dur, it.ann.range.start + delta)),
      end: Math.max(0, Math.min(dur, it.ann.range.end + delta)),
    }));
    pushEdit(
      "range:multi",
      () => {
        for (const u of updates) {
          patchAnn(u.kind, u.id, (ann) => {
            const r = (ann as TextAnn).range;
            (ann as TextAnn).range = { ...r, start: u.start, end: u.end };
          });
        }
      },
      async () => {
        const tag = gestureTag("range");
        for (const u of updates) {
          const id = await ensureRealId(u.id);
          await invoke("update_annotation_range", { id, start: u.start, end: u.end, tag });
        }
        await refresh();
        await pushSeek(playhead());
      },
    );
  };
  /** Keyboard-accessible placement: insert an editable default item for the armed tool
   *  at the playhead and center of the frame through the normal creation & undo path. */
  const placeDefaultForTool = async (which: Tool = tool()) => {
    if (!hasClip() || which === "select") return;
    const t0 = addMoment();
    if (which === "zoom") {
      await addZoomAimed({ x: 0.5, y: 0.5, amount: zoomStrength() });
      if (!toolLock()) setTool("select");
      return;
    }
    try {
      if (which === "text") {
        const id = await invoke<number>("add_text", { text: t("Text"), x: 0.44, y: 0.47, t: t0 });
        await refresh();
        await pushSeek(t0);
        selectAnnotation("text", id);
        if (!toolLock()) setTool("select");
        return;
      }
      if (which === "arrow") {
        const { color, thickness } = arrowLook();
        const id = await invoke<number>("add_arrow", { fx: 0.36, fy: 0.56, tx: 0.64, ty: 0.42, t: t0, color, thickness });
        await refresh();
        await pushSeek(t0);
        selectAnnotation("arrow", id);
        if (!toolLock()) setTool("select");
        return;
      }
      if (which === "step") {
        const id = await invoke<number>("add_step", { x: 0.5, y: 0.5, t: t0 });
        await refresh();
        await pushSeek(t0);
        selectAnnotation("text", id);
        if (!toolLock()) setTool("select");
        return;
      }
      if (which === "pen") {
        const look = penLook();
        const id = await invoke<number>("add_stroke", {
          points: [
            [0.35, 0.52],
            [0.5, 0.47],
            [0.65, 0.52],
          ],
          color: look.color,
          thickness: look.width,
          t: t0,
        });
        await refresh();
        await pushSeek(t0);
        selectAnnotation("stroke", id);
        if (!toolLock()) setTool("select");
        return;
      }
      const boxSpec: Record<"shape" | "highlight" | "spotlight" | "mask", { cmd: string; x: number; y: number; w: number; h: number }> = {
        shape: { cmd: shapeEllipse() ? "add_ellipse" : "add_box", x: 0.35, y: 0.35, w: 0.3, h: 0.3 },
        highlight: { cmd: "add_highlighter", x: 0.35, y: 0.42, w: 0.3, h: 0.16 },
        spotlight: { cmd: "add_spotlight", x: 0.32, y: 0.32, w: 0.36, h: 0.36 },
        mask: { cmd: "add_mask", x: 0.35, y: 0.42, w: 0.3, h: 0.14 },
      };
      const spec = boxSpec[which];
      const at = [spec.x, spec.y, spec.w, spec.h];
      const [x, y, w, h] = which === "mask" ? keptMask(at) : at;
      const id = await invoke<number>(spec.cmd, { x, y, w, h, t: t0 });
      await refresh();
      await pushSeek(t0);
      selectAnnotation("box", id);
      if (!toolLock()) setTool("select");
    } catch (err) {
      fail(t("Could not add the shape"), err);
    }
  };
  // ── undo / redo ────────────────────────────────────────────────────────────────
  const refreshAll = async () => {
    // An undo can change anything, clear selections that may now dangle, resync all.
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    setSelCaption(null);
    setEditingText(null);
    await refresh();
    await refreshClip();
    await pushSeek(playhead());
  };
  // One step at a time: two at once would each count from the same place.
  let historyBusy = false;
  const doUndo = async () => {
    if (!hasClip() || cropEdit() || historyBusy) return;
    historyBusy = true;
    try {
      await flushEdits();
      if (!(await invoke<boolean>("undo"))) {
        setUndoDepth(0);
        setStatus(t("Nothing to undo"));
        return;
      }
      // Reads the depths back from the engine too: a run of small edits is one step there.
      await refreshAll();
      setStatus(t("Undone"));
    } catch (e) {
      fail(t("Undo failed"), e);
    } finally {
      historyBusy = false;
    }
  };
  const doRedo = async () => {
    if (!hasClip() || cropEdit() || historyBusy) return;
    historyBusy = true;
    try {
      await flushEdits();
      if (!(await invoke<boolean>("redo"))) {
        setRedoDepth(0);
        setStatus(t("Nothing to redo"));
        return;
      }
      await refreshAll();
      setStatus(t("Redone"));
    } catch (e) {
      fail(t("Redo failed"), e);
    } finally {
      historyBusy = false;
    }
  };

  /** Copy everything selected, beside the originals and at the same moments, and select the
   *  copies. One undo step. */
  const duplicateSelected = async () => {
    // A label just made has to exist in the engine before it can be copied.
    for (const s of selectionAll()) await ensureRealId(s.id);
    const all = selectionAll().filter((s) => s.id >= 0);
    if (all.length === 0) return;
    const items = all.map((s) => ({ ...s, orig: geomOf(s.kind, s.id) }));
    // Down and to the right, or the other way where there is no room for that.
    const step = 0.03;
    const [right, down] = sharedMove(items, step, step);
    const [left, up] = sharedMove(items, -step, -step);
    const [dx, dy] = [right > step / 2 ? right : left, down > step / 2 ? down : up];
    const copies = snapshotSelection();
    for (const c of copies) placeAt(c.kind, c.id, c, moveItem(c.kind, c.id, geomOf(c.kind, c.id), dx, dy));
    if (await pasteItems(copies, Math.min(...copies.map((c) => c.range.start)), t("Duplicate failed"))) {
      setStatus(
        copies.length > 1
          ? t("Duplicated {n} annotations. Drag the copies into place.", { n: copies.length })
          : t("Duplicated. Drag the copy into place."),
      );
    }
  };

  // Change the stacking order of the primary selected annotation within its own type. Stacking
  // is per-type (highlights below arrows below texts), so this only reorders relative to items
  // of the same kind. dir: "forward" | "backward" | "front" | "back".
  const reorderSelected = async (dir: "forward" | "backward" | "front" | "back") => {
    const s = selected();
    if (!s) return;
    try {
      await invoke("reorder_annotation", { id: s.id, dir });
      await refresh();
      await pushSeek(playhead());
      setStatus(
        {
          forward: t("Brought forward"),
          backward: t("Sent backward"),
          front: t("Brought to front"),
          back: t("Sent to back"),
        }[dir],
      );
    } catch (e) {
      fail(t("Reorder failed"), e);
    }
  };

  // ── copy / paste ─────────────────────────────────────────────────────────────────
  // A frontend-only clipboard of deep-copied annotation snapshots (geometry + style + their
  // absolute time windows). It never touches the OS clipboard, and, being self-contained,
  // survives the originals being moved or deleted, and can be pasted repeatedly.
  type ClipItem =
    | ({ kind: "text" } & TextAnn)
    | ({ kind: "arrow" } & ArrowAnn)
    | ({ kind: "box" } & BoxAnn)
    | ({ kind: "stroke" } & StrokeAnn);
  const [clipboard, setClipboard] = createSignal<ClipItem[]>([]);
  /** Copies of everything selected. */
  const snapshotSelection = (): ClipItem[] => {
    const items: ClipItem[] = [];
    for (const sel of selectionAll()) {
      if (sel.kind === "text") {
        const a = anns().texts.find((t) => t.id === sel.id);
        if (a) items.push({ kind: "text", ...structuredClone(a) });
      } else if (sel.kind === "arrow") {
        const a = anns().arrows.find((x) => x.id === sel.id);
        if (a) items.push({ kind: "arrow", ...structuredClone(a) });
      } else if (sel.kind === "stroke") {
        const a = anns().strokes.find((x) => x.id === sel.id);
        if (a) items.push({ kind: "stroke", ...structuredClone(a) });
      } else {
        const a = anns().highlights.find((b) => b.id === sel.id);
        if (a) items.push({ kind: "box", ...structuredClone(a) });
      }
    }
    return items;
  };
  // Snapshot the current annotation selection into the clipboard. Returns whether anything was
  // captured so the caller only swallows Ctrl+C when there was a selection to copy.
  const copySelected = (): boolean => {
    if (selectionAll().some((x) => x.id < 0)) return false;
    const items = snapshotSelection();
    if (items.length === 0) return false;
    setClipboard(items);
    setStatus(items.length > 1 ? t("Copied {n} annotations", { n: items.length }) : t("Copied 1 annotation"));
    return true;
  };
  // Paste the clipboard at the playhead. The backend re-anchors the set so its earliest item
  // starts at the playhead (relative offsets + durations preserved), assigns fresh ids in one
  // undo step, and hands back the new (kind,id) refs so we can select them (primary = first).
  const pasteClipboard = async () => {
    const n = clipboard().length;
    if (n > 0 && (await pasteItems(clipboard(), addMoment(), t("Paste failed")))) {
      setStatus(n > 1 ? t("Pasted {n} annotations", { n }) : t("Pasted 1 annotation"));
    }
  };
  /** Add copies of `items`, the earliest one starting at `at`, and select them. `false` when
   *  it failed, which has been said then (`failed` says what). */
  const pasteItems = async (items: ClipItem[], at: number, failed: string): Promise<boolean> => {
    try {
      const refs = await invoke<{ kind: Kind; id: number }[]>("paste_annotations", { items, at });
      await refresh();
      await pushSeek(playhead());
      setSelZoom(null);
      setSelSpeed(null);
      setSelCut(null);
      clearExtra();
      if (refs.length > 0) {
        setSelected({ kind: refs[0].kind, id: refs[0].id });
        const extras = new Set<string>();
        for (let i = 1; i < refs.length; i++) extras.add(selKey(refs[i].kind, refs[i].id));
        setSelExtra(extras);
      }
      return true;
    } catch (e) {
      fail(failed, e);
      return false;
    }
  };

  // ── inline text editing ──────────────────────────────────────────────────────────
  const editingTextAnn = () => {
    const id = editingText();
    return id === null ? undefined : anns().texts.find((t) => t.id === id);
  };
  const editTextLive = (text: string) => {
    const id = editingText();
    if (id === null) return;
    if (editOrigin) editOrigin.typed = true;
    pushEdit(
      `text:${id}`,
      () => patchAnn("text", id, (a) => (a as TextAnn).text = text),
      async () => {
        await invoke("update_text", { id: await ensureRealId(id), text });
      },
    );
  };
  // What a label said when its editing began, so Escape can put it back (and a label just
  // made with the Text tool can be taken away again).
  let editOrigin: { id: number; text: string; isNew: boolean; typed: boolean } | null = null;
  const beginTextEdit = (id: number, isNew = false) => {
    const t = anns().texts.find((x) => x.id === id);
    editOrigin = { id, text: t?.text ?? "", isNew, typed: false };
    setEditingText(id);
  };
  /** End inline editing: keep the words, or with `cancel` (Escape) put back what was there. */
  const finishTextEdit = async (cancel = false) => {
    const picked = editingText();
    setEditingText(null);
    if (picked === null) return;
    const origin = editOrigin?.id === picked ? editOrigin : null;
    editOrigin = null;
    // Opened and closed again without typing: nothing changed, so it is no edit (and Redo
    // stays). A new label that is cancelled still has to go.
    if (origin && !origin.typed && !(cancel && origin.isNew)) return;
    const id = await ensureRealId(picked);
    // Let the typing still on its way land first: a late keystroke would undo the Escape
    // below, or leave the label showing older words than the export.
    if (cancel) editQueues.delete(`text:${picked}`);
    await editsDrained;
    try {
      if (cancel && origin && !origin.isNew) {
        patchAnn("text", id, (a) => ((a as TextAnn).text = origin.text));
        await invoke("update_text", { id, text: origin.text });
      }
      await refresh(); // sync the live-typed value before deciding
      const ann = anns().texts.find((t) => t.id === id);
      if (ann && (ann.text.trim() === "" || (cancel && origin?.isNew))) {
        await invoke("delete_annotation", { id });
        // Ending the edit by picking something else keeps that picked.
        const s = selected();
        if (s?.kind === "text" && (s.id === id || s.id === picked)) setSelected(null);
        await refresh();
      }
    } catch (e) {
      fail(t("Edit failed"), e);
    }
    await pushSeek(playhead());
  };

  // ── recording / export ───────────────────────────────────────────────────────────
  // The record flow (region selector → countdown → stop bar) runs as an overlay INSIDE
  // this window, the window is excluded from the capture and grown/shrunk by the backend,
  // so the overlay never lands in the recording and we avoid fragile extra webviews.
  // ── record source: display picker + window capture ──────────────────────────────
  // A single display records directly (the old behavior); with several attached, a
  // chooser offers displays AND app windows before the region overlay appears.
  const [sources, setSources] = createSignal<{
    displays: DisplayInfo[];
    windows: WindowInfo[];
  }>({ displays: [], windows: [] });
  /** Close the source picker without recording. */
  const closeSourcePicker = () => {
    if (recordStep() === "choosing") setRecordFlow(IDLE);
  };

  // How the next take is framed: the whole display, a region the user draws, or one app
  // window. Home's source cards and the File menu pick it; Ctrl+Shift+R reuses the last.
  type RecordMode = "full" | "region" | "window";
  // Remembered between launches: someone who records the full screen every time shouldn't
  // land on the region picker each morning.
  const recordMode = (): RecordMode => {
    const m = prefs.recordMode();
    return m === "full" || m === "window" ? m : "region";
  };
  const setRecordMode = (m: RecordMode) => prefs.recordMode.set(m);
  const [sourceTab, setSourceTab] = createSignal<"display" | "window">("display");
  /** The project the take being recorded is added to; `null` for a take of its own. */
  let addingTo: { name: string; dir: string | null } | null = null;

  const startRecord = async (mode: RecordMode = recordMode(), add = false) => {
    // One flow at a time: a double click, a held shortcut or a second menu pick is ignored.
    if (recordStep() !== "idle" || restarting || busy() !== null) return;
    stopPlayback();
    setRecordFlow(PENDING);
    try {
      await flushEdits();
      // macOS: without Screen Recording there is nothing to record. Take the user through
      // turning it on (or the restart that finishes it) instead of failing later.
      if (!(await ensureScreenAccess())) {
        setRecordFlow(IDLE);
        return;
      }
      await chooseSource(mode, add);
    } catch (e) {
      setRecordFlow(IDLE);
      fail(t("Could not start"), e);
    }
  };
  /** startRecord's steps, run in `pending`: confirm, list the sources, then hand over to
   *  the picker, the point-at-a-window overlay or the record overlay (or back to idle). */
  const chooseSource = async (mode: RecordMode, add: boolean) => {
    // A new recording replaces the loaded clip, so warn before throwing away unsaved edits.
    // Soft copy: the previous session's recovery dir survives one more recording.
    const ok =
      add ||
      (await confirmDiscard(
        t("Start new recording? Unsaved edits to the current clip will be discarded."),
        t("Discard & record"),
      ));
    if (!ok) {
      setRecordFlow(IDLE);
      return;
    }
    // Recording keeps the take before this one; the one before that loses its video now.
    // If that take never reached a project or an export, say so before it goes.
    const atRisk = await invoke<number | null>("take_at_risk", { add }).catch(() => null);
    if (typeof atRisk === "number") {
      const go = await ask(
        t("An earlier take ({length} long) was never saved or exported. Starting a new recording deletes its video for good.", { length: fmt(atRisk) }),
        { title: t("Delete the earlier take?"), kind: "warning", okLabel: t("Record anyway"), cancelLabel: t("Keep it") },
      );
      if (!go) {
        setRecordFlow(IDLE);
        void refreshRecoverable();
        toast(t("Bring it back with File > Recover last session, then save or export it."), "info", 9000);
        return;
      }
    }
    setRecordMode(mode);
    addingTo = add && hasClip() ? { name: projectName(), dir: projectDir() } : null;
    await invoke("set_append_take", { on: add }).catch(() => undefined);
    let displays: DisplayInfo[] = [];
    try {
      displays = await invoke<DisplayInfo[]>("list_displays");
    } catch (e) {
      // No display enumeration (older backend): fall straight through to the editor's monitor.
      setStatus(t("Falling back to the editor's display: {why}", { why: friendlyError(e) }));
    }
    let windows: WindowInfo[] = [];
    if (mode === "window" || displays.length > 1) {
      try {
        windows = await invoke<WindowInfo[]>("list_windows");
      } catch {
        /* window capture unavailable: displays only */
      }
    }
    setSources({ displays, windows });
    if (mode === "window") {
      // Point at the window to record, on the main display; the list (below) remains for
      // a window that is covered, on another display, or from an engine without positions.
      const home = displays.find((d) => d.primary) ?? displays[0];
      const onHome = home
        ? windows.filter(
            (w): w is PickableWindow =>
              typeof w.x === "number" &&
              typeof w.y === "number" &&
              w.x < home.x + home.w &&
              w.x + w.w > home.x &&
              w.y < home.y + home.h &&
              w.y + w.h > home.y,
          )
        : [];
      if (home && onHome.length > 0) {
        await beginRecordWith(
          { kind: "display", name: home.name, label: t("Display {index}", { index: home.index }) },
          { windows: onHome, origin: { x: home.x, y: home.y } },
        );
        return;
      }
    }
    if (mode !== "window" && displays.length <= 1) {
      await beginRecordWith({ kind: "display", name: displays[0]?.name ?? "", label: t("Display 1") });
      return;
    }
    setSourceTab(mode === "window" && windows.length > 0 ? "window" : "display");
    setRecordFlow({ step: "choosing" });
  };

  /** Leave the point-at-a-window overlay (`pending` while the editor window is restored).
   *  False when that overlay isn't up, e.g. a second click already left it. */
  const leaveWindowPick = async (): Promise<boolean> => {
    if (recordStep() !== "pointing") return false;
    setRecordFlow(PENDING);
    await invoke("cancel_record_flow").catch(() => undefined);
    return true;
  };
  /** The window the user pointed at: record it. */
  const pickWindow = async (w: PickableWindow) => {
    if (await leaveWindowPick()) await beginRecordWith({ kind: "window", hwnd: w.hwnd, label: w.title });
  };
  /** The plain list instead of the overlay. */
  const listWindowsInstead = async () => {
    if (!(await leaveWindowPick())) return;
    setSourceTab("window");
    setRecordFlow({ step: "choosing" });
  };
  const cancelWindowPick = async () => {
    if (!(await leaveWindowPick())) return;
    setRecordFlow(IDLE);
    setStatus(t("Recording cancelled"));
    if (hasClip()) queueMicrotask(() => void pushSeek(playhead(), true));
  };

  /** Bring up the overlay for `target`: the record overlay, or with `pick` the
   *  point-at-a-window overlay over that display. Runs from `pending` or `choosing`. */
  const beginRecordWith = async (target: RecordTarget, pick?: WindowPick) => {
    // A second click on a source, after the first one already moved the flow on.
    if (recordStep() !== "pending" && recordStep() !== "choosing") return;
    // The overlay shows immediately (dark + presets); the backdrop lands when it arrives.
    const entered: RecordFlow = pick
      ? { step: "pointing", pick, target, backdrop: null }
      : { step: "framing", target, backdrop: null };
    // The step this call owns: the one it started from, then `entered`. A failure resets the
    // flow only while it is still there, so nothing can leave it stuck in `pending`.
    let owned = recordFlow();
    try {
      // The capture rate is a preference; older engines without the command just keep theirs.
      void invoke("set_capture_fps", { fps: prefs.captureFps() }).catch(() => undefined);
      void invoke("set_live_preview", { on: prefs.livePreview() }).catch(() => undefined);
      pushCursorMode();
      pushHotkeys();
      pushAudioChoice();
      pushCameraChoice();
      pushTakeDefaults();
      setStatus(t("Choose the area to record…"));
      owned = entered;
      setRecordFlow(entered);
      // enter_overlay hides the editor, grabs the target as the selector backdrop, then
      // brings the window back fullscreen + excluded from capture. It returns the frozen
      // frame as a data-URL (empty string if the grab failed → dark canvas fallback).
      const shot =
        target.kind === "display"
          ? await invoke<string>("enter_overlay", { monitorName: target.name || null })
          : await invoke<string>("enter_overlay", { windowHwnd: target.hwnd });
      // Only for the step that asked: the user may have cancelled, or picked a window,
      // while the screenshot was on its way.
      if (recordFlow() === entered) setRecordFlow({ ...entered, backdrop: shot || null });
    } catch (e) {
      if (recordFlow() !== owned) return; // already left that step: nothing to undo
      setRecordFlow(IDLE);
      fail(t("Could not start"), e);
      // macOS: take the user straight to the switch that fixes it.
      if (String(e).includes("screen-recording-permission")) {
        void invoke("request_permission", { kind: "screen" }).catch(() => undefined);
      }
    }
  };

  /** Ask the engine whether an earlier take can be recovered (it leaves out the loaded one). */
  const refreshRecoverable = async () => {
    try {
      setRecoverable((await invoke<number | null>("check_recovery")) ?? null);
    } catch {
      setRecoverable(null);
    }
  };

  /** Open the built-in sample clip, to try everything without recording anything first. */
  const trySample = async () => {
    const ok = await confirmDiscard(
      t("Open the sample? Unsaved edits to the current clip will be discarded."),
      t("Discard & open"),
    );
    if (!ok || busy() !== null) return;
    stopPlayback();
    setBusy(t("Getting the sample ready…"));
    try {
      await flushEdits();
      const summary = await invoke<RecordingSummary>("load_sample");
      setProjectName(t("Sample clip"));
      await loadFinishedClip(summary);
      void refreshRecoverable();
      toast(t("This is a sample. Press Space to play it, then try the tools on the left."), "info", 9000);
    } catch (e) {
      fail(t("Could not open the sample"), e);
    } finally {
      setBusy(null);
    }
  };
  const defaultTakeName = () => {
    const now = new Date();
    const date = now.toLocaleDateString(undefined, { month: "short", day: "numeric" });
    const time = now.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit", hour12: false });
    return t("Recording {date} {time}", { date, time });
  };
  /** Something went wrong during a take that still gave a clip (the disk filled up, the
   *  microphone dropped out): say it where it can't be missed. */
  const warnAboutTake = (summary: RecordingSummary) => {
    if (summary.warning) toast(friendlyError(summary.warning), "error", 12000);
  };
  const onRecordFinished = async (summary: RecordingSummary) => {
    const flow = recordFlow();
    const prevTarget = flow.step === "framing" ? flow.target : null;
    setRecordFlow(IDLE);
    warnAboutTake(summary);
    if (addingTo) {
      // Another take on the end of this clip: it is still the same project, and its folder
      // doesn't hold the new footage until it is saved again.
      const project = addingTo;
      addingTo = null;
      await loadFinishedClip(summary);
      setProjectName(project.name);
      setProjectDir(project.dir);
      setDirty(true);
      setUndoDepth(0);
      void refreshRecoverable();
      return;
    }
    const suggested =
      prevTarget?.kind === "window" && prevTarget.label.trim()
        ? prevTarget.label.trim()
        : defaultTakeName();
    setProjectName(suggested);
    await loadFinishedClip(summary);
    if (!projectDir() && projectName() === suggested) {
      // Written down at once, so the take still has its name if it has to be recovered.
      void invoke("set_project_name", { name: suggested })
        .then(() => invoke("persist_edits"))
        .catch(() => undefined);
    }
    // The take before this one is still on disk: keep Recover last session on offer.
    void refreshRecoverable();
  };
  /** Record another take onto the end of this clip, at the same size. */
  const addTake = () => startRecord(recordMode(), true);
  const onRecordCancel = () => {
    addingTo = null;
    void invoke("set_append_take", { on: false }).catch(() => undefined);
    setRecordFlow(IDLE);
    setStatus(t("Recording cancelled"));
    if (hasClip()) queueMicrotask(() => void pushSeek(playhead(), true));
  };
  const onRecordFailed = async (message: string) => {
    addingTo = null;
    void invoke("set_append_take", { on: false }).catch(() => undefined);
    setRecordFlow(IDLE);
    fail(t("Recording failed"), message, 9000);
    // A new take replaces the loaded clip when it starts, so if it failed at stop the engine
    // may have no clip left. Don't keep showing one it can't play or edit: go back to Home.
    // (An added take puts the clip back, and a take that never started keeps it.)
    if (!hasClip()) return;
    const kept = await invoke("clip_state").then(
      () => true,
      () => false,
    );
    if (!kept) {
      stopPlayback();
      setHasClip(false);
      setClipId((n) => n + 1);
      setThumbClip(0);
      setThumbs([]);
      thumbsLoadedFor = 0;
      thumbGen++;
      setOutSize(null);
      setSourceSize(null);
      setSourceFps(null);
      setProjectDir(null);
      setProjectName(t("Untitled"));
      audio.unload();
      captions.adopt([], undefined);
      setAnns({ texts: [], arrows: [], highlights: [], strokes: [] });
      setZooms([]);
      setSpeed([]);
      setCuts([]);
      setSelected(null);
      setSelZoom(null);
      setSelSpeed(null);
      setSelCut(null);
      setSelCaption(null);
      setEditingText(null);
      setCropEdit(false);
      setDirtyRaw(false);
      setUndoDepth(0);
      setRedoDepth(0);
    }
  };

  // ── timeline filmstrip ────────────────────────────────────────────────────────────
  // Thumbnails of the raw recording, fetched on demand once per loaded clip ONLY when the
  // timeline is open and the filmstrip is visible. A newer clip load supersedes in-flight work.
  const FILM_COUNT = 32;
  const [thumbs, setThumbs] = createSignal<string[]>([]);
  const [thumbClip, setThumbClip] = createSignal(0);
  let thumbGen = 0;
  let thumbsLoadedFor = 0;
  const loadThumbs = async (forClipId: number) => {
    const gen = ++thumbGen;
    try {
      const list = await invoke<string[]>("thumbnails", { count: FILM_COUNT, width: 160 });
      if (gen === thumbGen && thumbClip() === forClipId) setThumbs(list);
    } catch {
      /* older engine or no clip: the filmstrip simply stays empty */
    }
  };
  createEffect(() => {
    const id = thumbClip();
    const visible = hasClip() && id > 0 && layout.timelineOpen() && layout.filmstrip();
    if (!visible || thumbsLoadedFor === id) return;
    thumbsLoadedFor = id;
    void loadThumbs(id);
  });

  const loadFinishedClip = async (summary: RecordingSummary) => {
    stopPlayback();
    // A new clip's tracks load fresh (refreshClip below adopts and decodes them).
    audio.unload();
    setThumbClip(0);
    setThumbs([]);
    thumbsLoadedFor = 0;
    thumbGen++;
    // A take, a recovered session and an opened project all start without a save folder;
    // opening a project sets its own right after.
    setProjectDir(null);
    setHasClip(true);
    setClipId((n) => n + 1);
    setOutSize(null);
    setSourceSize(null);
    setSourceFps(null);
    setDuration(summary.duration);
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    setSelCaption(null);
    setEditingText(null);
    setCropEdit(false);
    setMaskView(STILL_VIEW);
    const duration = summary.duration.toFixed(1);
    const recorded =
      summary.zooms === 1
        ? t("Recorded {duration}s · 1 zoom", { duration })
        : t("Recorded {duration}s · {zooms} zooms", { duration, zooms: summary.zooms });
    setStatus(summary.warning ? friendlyError(summary.warning) : recorded);
    await refresh();
    await refreshClip();
    scrub(trim()?.start ?? 0);
    // A freshly loaded clip (new recording / recover / open project) starts clean,
    // reset after the syncs above, which optimistically flag dirty.
    setDirty(false);
    setUndoDepth(0);
    setRedoDepth(0);
    setThumbClip(clipId());
    persistedVersion = editVersion; // nothing new for autosave to write
  };

  // ── zoom segment editing ───────────────────────────────────────────────────────
  const selectedZoom = () => {
    const i = selZoom();
    return i === null ? undefined : zooms()[i];
  };
  const addZoomAt = async (time: number = addMoment()) => {
    if (!hasClip()) return;
    // Optimistic: the block appears and is selected THIS frame; the engine call follows
    // and its result replaces the local insert. On failure the insert is rolled back.
    const start = Math.max(0, Math.min(time, duration() - 0.5));
    const end = Math.min(duration(), start + 1.6);
    const inserted: ZoomSeg = { start, end, amount: zoomAmount(), mode: "Auto", style: "Smooth" };
    const before = zooms();
    const local = [...before, inserted].sort((a, b) => a.start - b.start);
    const localIdx = local.indexOf(inserted);
    setZooms(local);
    setDirty(true);
    setSelected(null);
    setSelSpeed(null);
    setSelCut(null);
    setSelZoom(localIdx >= 0 ? localIdx : null);
    try {
      const list = await invoke<ZoomSeg[]>("add_zoom", { t: time });
      setZooms(list);
      setSelZoom(addedSegment(before, list));
      setStatus(t("Zoom added. Drag its edges to retime."));
      try {
        if (!localStorage.getItem("vuoom-hint-zoom-undo")) {
          localStorage.setItem("vuoom-hint-zoom-undo", "1");
          toast(t("Zoom added. Ctrl+Z undoes it."), "info");
        }
      } catch {
        /* hint is best-effort */
      }
      await pushSeek(playhead());
    } catch (e) {
      setZooms(zooms().filter((z) => z !== inserted));
      setSelZoom(null);
      toast(t("Could not add zoom: {why}", { why: friendlyError(e) }), "error");
    }
  };
  /** The zoom tool: a zoom at the playhead, aimed and sized by what the user framed. One
   *  undo step. */
  const addZoomAimed = async (f: { x: number; y: number; amount: number }) => {
    if (!hasClip()) return;
    const time = addMoment();
    try {
      const before = zooms();
      const list = await invoke<ZoomSeg[]>("add_zoom_aimed", { t: time, x: f.x, y: f.y, amount: f.amount });
      setZooms(list);
      setDirty(true);
      setSelected(null);
      setSelSpeed(null);
      setSelCut(null);
      setSelZoom(addedSegment(before, list));
      setStatus(t("Zoom {amount}× added. Drag its ends on the timeline to retime it.", { amount: f.amount.toFixed(1) }));
      await pushSeek(time);
    } catch (e) {
      toast(t("Could not add zoom: {why}", { why: friendlyError(e) }), "error");
    }
  };
  // The strength slider fires on every step, and each change re-plans the whole camera: only
  // the latest value is worth sending, and an older answer must not undo a newer drag.
  const applyZoomEdit = async (index: number, start: number, end: number, amount: number) => {
    const key = `zoom:${index}`;
    pushEdit(
      key,
      () => setZooms(zooms().map((z, i) => (i === index ? { ...z, start: Math.min(start, end), end: Math.max(start, end), amount } : z))),
      async () => {
        const list = await invoke<ZoomSeg[]>("update_zoom", { index, start, end, amount });
        if (editQueues.has(key)) return;
        setZooms(list);
        // Re-find the edited segment (the list re-sorts by start).
        const idx = segmentAt(list, start, end);
        if (idx !== null && selZoom() !== null) setSelZoom(idx);
      },
      refreshClip, // the drag already moved the local block; restore engine truth
    );
  };
  const deleteSelectedZoom = async () => {
    const i = selZoom();
    if (i === null) return;
    setSelZoom(null); // at once: a second press must not take the next one too
    try {
      await flushEdits();
      setZooms(await invoke<ZoomSeg[]>("delete_zoom", { index: i }));
      setDirty(true);
      await pushSeek(playhead());
    } catch (e) {
      fail(t("Zoom delete failed"), e);
    }
  };

  // ── zoom focus (follow the cursor, or hold a fixed draggable point) ──────────────
  const selZoomFocus = (): Vec2 | null => {
    const z = selectedZoom();
    if (!z || typeof z.mode !== "object") return null;
    // It can lie outside a crop made later: the camera then stops at the edge.
    const { x, y } = v2(z.mode.Manual.pos);
    return { x: clamp01(x), y: clamp01(y) };
  };
  const applyZoomFocus = async (focus: Vec2 | null) => {
    const i = selZoom();
    if (i === null) return;
    try {
      const args = focus ? { index: i, x: focus.x, y: focus.y } : { index: i };
      setZooms(await invoke<ZoomSeg[]>("set_zoom_focus", args));
      setDirty(true);
      await pushSeek(playhead());
      setStatus(focus ? t("Zoom aimed at the crosshair") : t("Zoom follows the pointer"));
    } catch (e) {
      fail(t("Zoom focus failed"), e);
    }
  };
  // ── zoom easing/feel preset ──────────────────────────────────────────────────────
  const applyZoomStyle = async (style: ZoomStyle) => {
    const i = selZoom();
    if (i === null) return;
    try {
      setZooms(await invoke<ZoomSeg[]>("set_zoom_style", { index: i, style }));
      setDirty(true);
      await pushSeek(playhead());
    } catch (e) {
      fail(t("Zoom feel failed"), e);
    }
  };
  // Crosshair dragging on the canvas.
  const [focusDrag, setFocusDrag] = createSignal<Vec2 | null>(null);
  const onFocusDown = (e: PointerEvent) => {
    e.stopPropagation();
    frameFocus.cancel();
    try { (e.currentTarget as Element).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    captureStageRect();
    setFocusDrag(norm(e));
  };
  const onFocusMove = (e: PointerEvent) => {
    if (focusDrag()) setFocusDrag(norm(e));
  };
  const onFocusUp = async (e?: PointerEvent) => {
    if (focusDrag()) {
      if (e) frameFocus.flush(e, onFocusMove);
      else frameFocus.flush();
    } else {
      frameFocus.cancel();
    }
    clearStageRect();
    const f = focusDrag();
    if (!f) return;
    setFocusDrag(null);
    await applyZoomFocus(f);
  };
  const onFocusCancel = () => {
    frameFocus.cancel();
    clearStageRect();
    setFocusDrag(null);
  };

  // ── speed-up dead time ─────────────────────────────────────────────────────────
  const skimSync = createSyncSlot<{ clear: boolean; factor: number; prev: SpeedRegion[] }>();
  const toggleSkim = () => {
    if (!hasClip()) return;
    const clearing = speed().length > 0;
    const prev = speed();
    if (clearing) {
      setSpeed([]);
      setSelSpeed(null);
    }
    setDirty(true);
    skimSync.push({ clear: clearing, factor: skimFactor(), prev }, async (val, superseded) => {
      try {
        if (val.clear) {
          await invoke("clear_speed");
          if (!superseded()) setStatus(t("Idle stretches back to normal speed"));
        } else {
          const regions = await invoke<SpeedRegion[]>("auto_speed", { factor: val.factor });
          setSpeed(regions);
          if (!superseded()) {
            setStatus(
              regions.length > 0
                ? regions.length === 1
                  ? t("1 idle stretch will play at {factor}×", { factor: val.factor })
                  : t("{n} idle stretches will play at {factor}×", { n: regions.length, factor: val.factor })
                : t("No idle stretches longer than ~2.5s found"),
            );
          }
        }
      } catch (e) {
        if (!superseded()) {
          setSpeed(val.prev);
          toast(t("Skim idle failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  // ── crop ───────────────────────────────────────────────────────────────────────
  // Presets anchor on the full frame; custom rects come from the Appearance popover.
  const sameCrop = (a: CropRect | null, b: CropRect | null) =>
    a === null || b === null ? a === b : (["x", "y", "w", "h"] as const).every((k) => a[k] === b[k]);
  const applyCrop = async (c: CropRect | null) => {
    if (!hasClip()) return;
    try {
      const cs = c
        ? await invoke<ClipState>("set_crop", { x: c.x, y: c.y, w: c.w, h: c.h })
        : await invoke<ClipState>("set_crop");
      const before = crop();
      setCrop(cs.crop);
      setZooms(cs.zooms);
      if (cs.out_width && cs.out_height) setOutSize({ w: cs.out_width, h: cs.out_height });
      if (!sameCrop(before, cs.crop)) {
        await refresh();
        adoptDepths(cs);
      }
      await pushSeek(playhead());
      setStatus(c ? t("Crop applied. Annotations stayed on what they point at.") : t("Crop reset to full frame."));
    } catch (e) {
      fail(t("Crop failed"), e);
    }
  };

  // ── visual crop editing ─────────────────────────────────────────────────────────
  // While editing, the stage shows the whole uncropped, unframed recording (`pushSeek` asks
  // for it) and the crop editor draws the draft on top. The clip itself only changes when the
  // crop is applied.
  const FULL_CROP: CropRect = { x: 0, y: 0, w: 1, h: 1 };
  const [cropEdit, setCropEdit] = createSignal(false);
  const [cropDraft, setCropDraft] = createSignal<CropRect>(FULL_CROP);
  const beginCropEdit = async () => {
    if (!hasClip() || cropEdit()) return;
    setPlaying(false);
    setTool("select");
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    setCropDraft(crop() ?? FULL_CROP);
    setCropEdit(true);
    await pushSeek(playhead(), true);
  };
  const finishCropEdit = async (apply: boolean) => {
    if (!cropEdit()) return;
    setCropEdit(false);
    const r = cropDraft();
    const whole = r.x <= 1e-5 && r.y <= 1e-5 && r.w >= 1 - 1e-5 && r.h >= 1 - 1e-5;
    const target = whole ? null : r;
    if (apply && !sameCrop(crop(), target)) await applyCrop(target);
    else await pushSeek(playhead(), true);
  };

  // Centered crop presets: shrink the LONGER side to match the target ratio.
  const centeredCrop = (ratio: number): CropRect => {
    // Of the recording itself: a crop is measured on that, whatever is cropped or framed now.
    const src = sourceSize();
    const srcAspect = src ? src.w / src.h : frameAspect();
    let w = 1.0;
    let h = 1.0;
    if (srcAspect > ratio) {
      w = ratio / srcAspect;
    } else {
      h = srcAspect / ratio;
    }
    return { x: (1 - w) / 2, y: (1 - h) / 2, w, h };
  };

  // ── zoom re-planning ────────────────────────────────────────────────────────────
  const [zoomStrength, setZoomStrength] = createSignal(1.8);
  const planZoomAuto = async () => {
    if (!hasClip()) return;
    try {
      const list = await invoke<ZoomSeg[]>("plan_zoom_auto", { amount: zoomStrength() });
      setZooms(list);
      setDirty(true);
      setSelZoom(null);
      setStatus(
        list.length > 0
          ? list.length === 1
            ? t("Auto-planned 1 zoom at {strength}×. Ctrl+Z restores your manual zooms.", { strength: zoomStrength() })
            : t("Auto-planned {n} zooms at {strength}×. Ctrl+Z restores your manual zooms.", { n: list.length, strength: zoomStrength() })
          : t("No click activity found to plan zooms from"),
      );
      toast(list.length === 1 ? t("Auto-planned 1 zoom") : t("Auto-planned {n} zooms", { n: list.length }), "success");
      await pushSeek(playhead());
    } catch (e) {
      fail(t("Auto zoom failed"), e);
    }
  };

  // ── click ripples ──────────────────────────────────────────────────────────────
  // ── manual speed regions ───────────────────────────────────────────────────────
  const selectedSpeed = () => {
    const i = selSpeed();
    return i === null ? undefined : speed()[i];
  };
  const addSpeedAtPlayhead = async () => {
    if (!hasClip()) return;
    try {
      const start = Math.min(playhead(), Math.max(0, duration() - 0.5));
      const end = Math.min(start + 2, duration());
      const before = speed();
      const list = await invoke<SpeedRegion[]>("add_speed", {
        start,
        end,
        factor: skimFactor(),
      });
      setSpeed(list);
      setDirty(true);
      setSelected(null);
      setSelZoom(null);
      setSelCut(null);
      setSelSpeed(addedSegment(before, list));
      setStatus(t("Speed region added. Drag it to retime."));
    } catch (e) {
      fail(t("Could not add speed region"), e);
    }
  };
  const applySpeedEdit = async (index: number, start: number, end: number, factor: number) => {
    const key = `speed:${index}`;
    pushEdit(
      key,
      () => setSpeed(speed().map((r, i) => (i === index ? { ...r, start: Math.min(start, end), end: Math.max(start, end), factor } : r))),
      async () => {
        const list = await invoke<SpeedRegion[]>("update_speed", { index, start, end, factor });
        if (editQueues.has(key)) return;
        setSpeed(list);
        // Re-find the edited region (the list re-sorts by start).
        const idx = segmentAt(list, start, end);
        if (idx !== null && selSpeed() !== null) setSelSpeed(idx);
      },
      refreshClip, // the drag already moved the local band; restore engine truth
    );
  };
  const deleteSelectedSpeed = async () => {
    const i = selSpeed();
    if (i === null) return;
    setSelSpeed(null);
    try {
      await flushEdits();
      setSpeed(await invoke<SpeedRegion[]>("delete_speed", { index: i }));
      setDirty(true);
    } catch (e) {
      fail(t("Speed delete failed"), e);
    }
  };

  // ── cuts (sections removed from the output) ────────────────────────────────────
  const selectedCut = () => {
    const i = selCut();
    return i === null ? undefined : cuts()[i];
  };
  const addCutAtPlayhead = async () => {
    if (!hasClip()) return;
    try {
      const start = Math.min(playhead(), Math.max(0, duration() - 0.2));
      const end = Math.min(start + 1, duration());
      const before = cuts();
      const list = await invoke<Trim[]>("add_cut", { start, end });
      setCuts(list);
      setDirty(true);
      setSelected(null);
      setSelZoom(null);
      setSelSpeed(null);
      setSelCut(addedSegment(before, list) ?? segmentAt(list, start, end));
      setStatus(t("Section cut. Drag the band to adjust."));
    } catch (e) {
      fail(t("Could not cut"), e);
    }
  };
  const applyCutEdit = async (index: number, start: number, end: number) => {
    try {
      const list = await invoke<Trim[]>("update_cut", { index, start, end });
      setCuts(list);
      setDirty(true);
      // Re-find the edited cut (the list re-sorts by start).
      const idx = segmentAt(list, start, end);
      if (idx !== null) setSelCut(idx);
    } catch (e) {
      await refreshClip(); // the drag already moved the local band; restore engine truth
      toast(t("Cut edit failed: {why}", { why: friendlyError(e) }), "error");
    }
  };
  const deleteSelectedCut = async () => {
    const i = selCut();
    if (i === null) return;
    setSelCut(null);
    try {
      setCuts(await invoke<Trim[]>("delete_cut", { index: i }));
      setDirty(true);
      setStatus(t("Section restored"));
    } catch (e) {
      fail(t("Restore failed"), e);
    }
  };

  // ── frame preset (padding + rounded corners + shadow around the recording) ──────
  // Latest-wins optimistic sync: the UI flips immediately, the newest desired value is
  // what persists, and an older failure rolls back only when no newer click superseded it.
  const frameSync = createSyncSlot<{ preset: string; prevBg: string }>();
  const applyFramePreset = (preset: string) => {
    if (!hasClip()) return;
    const prev = framePreset();
    const prevBg = bgPreset();
    setFramePreset(preset);
    // The backend seeds a graphite backdrop the first time a frame is enabled on the
    // still-default black one; mirror that so the swatch picker reflects it immediately.
    if (preset !== "none" && !bgPreset()) setBgPreset("graphite");
    setDirty(true);
    frameSync.push({ preset, prevBg }, async (val, superseded) => {
      try {
        await invoke("set_frame_preset", { preset: val.preset });
        await refreshFrame();
        await pushSeek(playhead());
        setStatus(
          val.preset === "none"
            ? t("Frame removed. Edge to edge export.")
            : val.preset === "studio"
              ? t("Frame: studio")
              : t("Frame: subtle"),
        );
      } catch (e) {
        if (!superseded()) {
          setFramePreset(prev);
          setBgPreset(val.prevBg);
          toast(t("Frame failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  // ── background backdrop (gradient/solid behind a framed recording) ───────────────
  // Swatch CSS mirrors the Rust presets in vuoom-project/frame.rs (135 = top-left light).
  const BG_SWATCHES = (): { name: string; label: string; css: string }[] => [
    { name: "graphite", label: t("Graphite"), css: "linear-gradient(135deg,#29292b,#0a0a0d)" },
    { name: "slate", label: t("Slate"), css: "linear-gradient(135deg,#333d4d,#12171f)" },
    { name: "teal", label: t("Teal"), css: "linear-gradient(135deg,#0f3335,#051417)" },
    { name: "dusk", label: t("Dusk"), css: "linear-gradient(135deg,#2b3043,#0f0f1a)" },
    { name: "paper", label: t("Paper"), css: "linear-gradient(135deg,#f5f2eb,#d9d4c7)" },
    { name: "midnight", label: t("Midnight"), css: "linear-gradient(135deg,#0f121a,#030305)" },
    { name: "ocean", label: t("Ocean"), css: "linear-gradient(135deg,#216bb8,#081a3d)" },
    { name: "forest", label: t("Forest"), css: "linear-gradient(135deg,#29704d,#082117)" },
    { name: "sunset", label: t("Sunset"), css: "linear-gradient(135deg,#fa9952,#a82933)" },
    { name: "sand", label: t("Sand"), css: "linear-gradient(135deg,#f2e0c2,#c7a37a)" },
    { name: "solid", label: t("Solid"), css: "#17171a" },
  ];
  // The picture formats the engine reads on a Mac. Windows brings decoders for many more.
  const MAC_PICTURES = ["png", "jpg", "jpeg"];
  // Pick a picture file for the backdrop. The engine reads it first, so a file that isn't a
  // picture is refused with a clear message.
  const chooseBackdropPicture = async () => {
    if (!hasClip()) return;
    const path = await oneDialog(() =>
      open({
        title: t("Choose a backdrop picture"),
        filters: [
          {
            name: t("Pictures"),
            extensions: isMac ? MAC_PICTURES : ["png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff"],
          },
        ],
      }),
    );
    if (!path) return;
    setStatus(t("Reading the picture…"), "busy");
    try {
      await invoke("set_background_image", { path });
      setDirty(true);
      await refreshFrame();
      await pushSeek(playhead());
      setStatus(t("Backdrop: your picture"));
    } catch (e) {
      fail(t("Couldn't use that picture"), e);
    }
  };
  const bgSync = createSyncSlot<string>();
  const applyBackground = (name: string) => {
    if (!hasClip()) return;
    const prev = bgPreset();
    setBgPreset(name);
    setDirty(true);
    bgSync.push(name, async (val, superseded) => {
      try {
        await invoke("set_background_preset", { name: val });
        await refreshFrame();
        await pushSeek(playhead());
        setStatus(t("Backdrop: {label}", { label: BG_SWATCHES().find((s) => s.name === val)?.label ?? val }));
      } catch (e) {
        if (!superseded()) {
          setBgPreset(prev);
          toast(t("Backdrop failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  // ── fine frame + backdrop controls ─────────────────────────────────────────────
  const refreshFrame = async () => {
    try {
      const cs = await invoke<ClipState>("clip_state");
      setFrameInfo(cs.frame ?? null);
      setFramePreset(cs.frame_preset);
      setBgPreset(cs.background_preset);
      if (cs.out_width && cs.out_height) setOutSize({ w: cs.out_width, h: cs.out_height });
      // A wider mat moves the recording, and the annotations with it.
      await refresh();
    } catch {
      /* no clip */
    }
  };
  // Slider drags: the value lands locally this frame, the engine gets the latest value.
  const frameStyleSync = createSyncSlot<{ padding: number; radius: number; shadow: number }>();
  const applyFrameStyle = (patch: { padding?: number; radius?: number; shadow?: number }) => {
    const cur = frameInfo();
    if (!hasClip() || !cur) return;
    const next = {
      padding: patch.padding ?? cur.padding,
      radius: patch.radius ?? cur.corner_radius,
      shadow: patch.shadow ?? cur.shadow,
    };
    setFrameInfo({ ...cur, padding: next.padding, corner_radius: next.radius, shadow: next.shadow });
    setDirty(true);
    frameStyleSync.push(next, async (val, superseded) => {
      try {
        await invoke("set_frame_style", { padding: val.padding, cornerRadius: val.radius, shadow: val.shadow });
        if (!superseded()) await refreshFrame();
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          await refreshFrame();
          toast(t("Frame change failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };
  const bgCustomSync = createSyncSlot<{ from: number[]; to: number[] | null; angle: number }>();
  /** Custom backdrop: `to` null = solid color. Colors are "#rrggbb". */
  const applyBackgroundCustom = (from: string, to: string | null, angle: number) => {
    const cur = frameInfo();
    if (!hasClip() || !cur) return;
    const rgb = (hex: string) => {
      const c = hexRgb(hex);
      return [c.r, c.g, c.b] as [number, number, number];
    };
    const f = rgb(from);
    const toRgb = to ? rgb(to) : null;
    setFrameInfo({ ...cur, bg_kind: toRgb ? "gradient" : "solid", bg_from: f, bg_to: toRgb ?? f, bg_angle: angle });
    setBgPreset("");
    setDirty(true);
    bgCustomSync.push({ from: f, to: toRgb, angle }, async (val, superseded) => {
      try {
        await invoke("set_background_custom", val.to ? { from: val.from, to: val.to, angle: val.angle } : { from: val.from, angle: val.angle });
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          await refreshFrame();
          toast(t("Backdrop failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  const blurSync = createSyncSlot<boolean>();
  const toggleMotionBlur = () => {
    if (!hasClip()) return;
    const on = !motionBlur();
    setMotionBlur(on);
    setDirty(true);
    blurSync.push(on, async (val, superseded) => {
      try {
        await invoke("set_motion_blur", { on: val });
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          setMotionBlur(!val);
          toast(t("Motion blur change failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  const clicksSync = createSyncSlot<boolean>();
  const toggleClicks = () => {
    if (!hasClip()) return;
    const on = !showClicks();
    setShowClicks(on);
    setDirty(true);
    clicksSync.push(on, async (val, superseded) => {
      try {
        await invoke("set_show_clicks", { on: val });
        await pushSeek(playhead());
        setStatus(val ? t("Mouse clicks will show in the export") : t("Click ripples off"));
      } catch (e) {
        if (!superseded()) {
          setShowClicks(!val);
          toast(t("Click ripples failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  // How clicks are shown (the animation, its color, size and speed). The last choice is
  // remembered and given to new takes.
  const DEFAULT_CLICK: ClickStyle = { effect: "ripple", color: null, size: 1, duration: 0.45, opacity: 0.9 };
  const [clickStyle, setClickStyle] = createSignal<ClickStyle>(DEFAULT_CLICK);
  const clickStyleSync = createSyncSlot<ClickStyle>();
  const updateClickStyle = (patch: Partial<ClickStyle>) => {
    if (!hasClip()) return;
    const next = { ...clickStyle(), ...patch };
    setClickStyle(next);
    prefs.clickStyle.set(next);
    setDirty(true);
    clickStyleSync.push(next, async (val, superseded) => {
      try {
        await invoke("set_click_style", { style: val });
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          await refreshClip();
          toast(t("Click style change failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };
  /** The click effect's color as "#rrggbb", or null for white. */
  const setClickColor = (hex: string | null) => {
    const c = hex ? hexRgb(hex) : null;
    updateClickStyle({ color: c ? [c.r, c.g, c.b] : null });
  };

  // ── re-drawn pointer ────────────────────────────────────────────────────────────
  const DEFAULT_CURSOR: CursorStyle = { size: 1.5, smoothing: 0.05, hide_idle: false };
  const [cursorStyle, setCursorStyle] = createSignal<CursorStyle | null>(null);
  const [pointerCaptured, setPointerCaptured] = createSignal(true);
  // Remembered while the pointer is off, so switching it back on restores the last look
  // (the one last chosen in any take, when this take has none of its own yet).
  let lastCursor: CursorStyle = prefs.pointerLook() ?? DEFAULT_CURSOR;
  const pointerSettings = () => cursorStyle() ?? lastCursor;
  // ── webcam bubble ──────────────────────────────────────────────────────────────
  const [cameraOverlay, setCameraOverlay] = createSignal<CameraOverlay | null>(null);
  const cameraSync = createSyncSlot<CameraOverlay>();
  /** Change the webcam bubble (shown, corner, size, shape, mirror). Slider drags coalesce. */
  const updateCamera = (patch: Partial<CameraOverlay>) => {
    const cur = cameraOverlay();
    if (!hasClip() || !cur) return;
    const next = { ...cur, ...patch };
    setCameraOverlay(next);
    setDirty(true);
    cameraSync.push(next, async (val, superseded) => {
      try {
        await invoke("set_camera_overlay", { overlay: val });
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          await refreshClip();
          toast(t("Camera change failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  const cursorSync = createSyncSlot<{ style: CursorStyle | null }>();
  const applyCursor = (style: CursorStyle | null) => {
    if (!hasClip()) return;
    if (style) {
      lastCursor = style;
      // New takes start with the look last chosen here.
      prefs.pointerLook.set(style);
    }
    setCursorStyle(style);
    setDirty(true);
    cursorSync.push({ style }, async (val, superseded) => {
      try {
        await invoke("set_cursor_style", { style: val.style });
        await pushSeek(playhead());
      } catch (e) {
        if (!superseded()) {
          await refreshClip();
          toast(t("Pointer change failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };
  const toggleCursor = () => {
    const cur = cursorStyle();
    // Kept, so switching it back on finds the same look.
    if (cur) lastCursor = cur;
    applyCursor(cur ? null : lastCursor);
  };
  const setCursorSize = (size: number) => applyCursor({ ...pointerSettings(), size });
  const setCursorSmoothing = (smoothing: number) => applyCursor({ ...pointerSettings(), smoothing });
  const setCursorHideIdle = (hide_idle: boolean) => applyCursor({ ...pointerSettings(), hide_idle });
  /** The pointer's color as "#rrggbb", or null for the classic white pointer. */
  const setCursorColor = (hex: string | null) => {
    const c = hex ? hexRgb(hex) : null;
    applyCursor({ ...pointerSettings(), color: c ? [c.r, c.g, c.b] : null });
  };
  const setCursorHalo = (halo: boolean) => applyCursor({ ...pointerSettings(), halo });
  const setCursorOpacity = (opacity: number) => applyCursor({ ...pointerSettings(), opacity });
  const setCursorShadow = (shadow: boolean) => applyCursor({ ...pointerSettings(), shadow });

  // The pointer picture as the inspector shows it (a small preview and its size), read
  // again whenever the picture's file changes. Null while there is none or it can't be read.
  const [pointerPicture, setPointerPicture] = createSignal<PointerPicture | null>(null);
  const pointerPicturePath = () => cursorStyle()?.image?.path ?? null;
  let shownPicturePath: string | null = null;
  createEffect(() => {
    const path = pointerPicturePath();
    // Keep the existing thumbnail while disabled without reading a file on startup.
    if (path === shownPicturePath || (!path && pointerSettings().image?.path === shownPicturePath)) return;
    shownPicturePath = path;
    setPointerPicture(null);
    if (!path) return;
    invoke<PointerPicture>("pointer_picture", { path })
      .then((pic) => {
        if (shownPicturePath === path) setPointerPicture(pic);
      })
      .catch(() => undefined);
  });
  /** Pick a picture file to use as the pointer. Its tip starts at the top-left corner. */
  const chooseCursorPicture = async () => {
    if (!hasClip()) return;
    const path = await oneDialog(() =>
      open({
        title: t("Choose a pointer picture"),
        filters: [
          {
            name: t("Pictures"),
            extensions: isMac ? MAC_PICTURES : ["png", "webp", "gif", "ico", "bmp", "jpg", "jpeg"],
          },
        ],
      }),
    );
    if (!path) return;
    try {
      // Read it first: a file that isn't a picture is refused before anything changes.
      const pic = await invoke<PointerPicture>("pointer_picture", { path });
      if (!hasClip() || !cursorStyle()) return;
      shownPicturePath = path;
      setPointerPicture(pic);
      applyCursor({ ...pointerSettings(), look: "image", image: { path, hotspot: [0, 0] } });
      setStatus(t("Pointer: your picture. Click it in the Pointer panel to set where it points."));
    } catch (e) {
      toast(t("Couldn't use that picture: {why}", { why: friendlyError(e) }), "error");
    }
  };
  /** Vuoom's pointer, a dot, or your picture (asked for when there is none yet). */
  const setCursorLook = (look: PointerLook) => {
    const cur = pointerSettings();
    if (look === "image" && !cur.image) {
      void chooseCursorPicture();
      return;
    }
    applyCursor({ ...cur, look });
  };
  /** Where the picture points, as fractions of its width and height. */
  const setCursorHotspot = (x: number, y: number) => {
    const cur = pointerSettings();
    if (!cur.image) return;
    applyCursor({ ...cur, image: { ...cur.image, hotspot: [clamp01(x), clamp01(y)] } });
  };

  // ── keystroke overlay ──────────────────────────────────────────────────────────
  const keysSync = createSyncSlot<boolean>();
  const toggleKeys = () => {
    if (!hasClip()) return;
    const on = !showKeys();
    setShowKeys(on);
    setDirty(true);
    keysSync.push(on, async (val, superseded) => {
      try {
        await invoke("set_show_keys", { on: val });
        await pushSeek(playhead());
        setStatus(
          val
            ? t("Shortcuts you pressed will show as chips (plain typing never does)")
            : t("Keystroke overlay off"),
        );
      } catch (e) {
        if (!superseded()) {
          setShowKeys(!val);
          toast(t("Keystroke overlay failed: {why}", { why: friendlyError(e) }), "error");
        }
      }
    });
  };

  // ── timeline (ruler + tracks + drag-to-scrub) ─────────────────────────────────────
  let tlEl: HTMLDivElement | undefined; // outer viewport box (.tl)
  let tlScrollEl: HTMLDivElement | undefined; // horizontal-scroll wrapper (.tl-scroll)
  let tlTrackEl: HTMLDivElement | undefined; // inner track (.tl-track-inner), the scaled surface
  let tlDrag = false;
  // Single source of truth for clientX → time. It measures the *inner track*, whose
  // getBoundingClientRect already reflects scrollLeft (its left edge slides negative as the
  // wrapper scrolls) and whose width is the scaled track width, so this one formula works
  // in both fit mode and zoomed-and-scrolled mode with no scroll math of its own.
  // The track's client rect, cached per gesture and invalidated on scroll/resize/scale.
  // getBoundingClientRect on every pointermove is the single hottest timeline cost.
  let tlRect: DOMRect | null = null;
  const [tlScrollLeft, setTlScrollLeft] = createSignal(0);
  const refreshTlRect = () => {
    tlRect = (tlTrackEl ?? tlEl)?.getBoundingClientRect() ?? null;
  };
  const invalidateTlRect = () => {
    tlRect = null;
    if (tlScrollEl) setTlScrollLeft(tlScrollEl.scrollLeft);
  };
  const timeFromClientX = (clientX: number) => {
    if (!tlRect) refreshTlRect();
    const r = tlRect;
    if (!r || r.width === 0) return 0;
    return clamp01((clientX - r.left) / r.width) * duration();
  };
  const tlTime = (e: PointerEvent) => timeFromClientX(e.clientX);
  const tlSeekFromEvent = (e: PointerEvent) => {
    if (!tlEl || !hasClip() || duration() <= 0) return;
    scrub(tlTime(e));
  };

  // A press becomes a drag after a few pixels: a hand that isn't quite still picks a block
  // instead of nudging it (on a long clip one pixel is a quarter of a second).
  const DRAG_PX = 3;
  const dragged = (d: { moved: boolean; downX: number }, e: PointerEvent) =>
    d.moved || Math.abs(e.clientX - d.downX) >= DRAG_PX;

  // Trim handle dragging (local preview while dragging, committed on release).
  let trimDrag: "start" | "end" | null = null;
  let trimOrig: Trim | null = null;
  let trimPress = { downX: 0, moved: false };
  const onTrimDown = (which: "start" | "end") => (e: PointerEvent) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    frameTrim.cancel();
    try { (e.currentTarget as Element).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    trimDrag = which;
    trimOrig = trim();
    trimPress = { downX: e.clientX, moved: false };
    beginSnapGesture(which === "start" ? "tS" : "tE");
    refreshTlRect();
  };
  const onTrimMove = (e: PointerEvent) => {
    if (!trimDrag || !tlEl || !dragged(trimPress, e)) return;
    trimPress.moved = true;
    const cur = trim() ?? { start: 0, end: duration() };
    let t = tlTime(e);
    const snap = snapProbes([t], trimDrag === "start" ? "tS" : "tE", e.altKey);
    if (snap) {
      t += snap.off;
      setSnapLine(snap.line);
    } else {
      setSnapLine(null);
    }
    const next =
      trimDrag === "start"
        ? { start: Math.min(t, cur.end - 0.2), end: cur.end }
        : { start: cur.start, end: Math.max(t, cur.start + 0.2) };
    next.start = Math.max(0, next.start);
    next.end = Math.min(duration(), next.end);
    setTrimState(next);
  };
  const onTrimUp = async (e?: PointerEvent) => {
    if (!trimDrag) {
      frameTrim.cancel();
      return;
    }
    if (e) {
      if (frameTrim.pending() || e.clientX !== trimPress.downX) frameTrim.flush(e, onTrimMove);
      else frameTrim.cancel();
    } else {
      frameTrim.flush();
    }
    trimDrag = null;
    trimOrig = null;
    setSnapLine(null);
    endSnapGesture();
    const span = trim();
    if (!span || !trimPress.moved) return;
    try {
      await invoke("set_trim", { start: span.start, end: span.end });
      await refreshClip(); // backend may normalize a full-range trim to null
      if (playhead() < tStart() || playhead() > tEnd()) scrub(tStart());
    } catch (e) {
      await refreshClip(); // the handle already moved locally; restore engine truth
      toast(t("Trim failed: {why}", { why: friendlyError(e) }), "error");
    }
  };
  const onTrimCancel = () => {
    frameTrim.cancel();
    if (!trimDrag) return;
    trimDrag = null;
    setTrimState(trimOrig);
    trimOrig = null;
    setSnapLine(null);
    endSnapGesture();
  };

  // Set the trim window directly (context menu, I / O keys). A full-range window clears it.
  const commitTrim = async (start: number, end: number) => {
    if (!hasClip()) return;
    const s0 = Math.max(0, Math.min(start, end - 0.2));
    const e0 = Math.min(duration(), Math.max(end, s0 + 0.2));
    setTrimState({ start: s0, end: e0 });
    setDirty(true);
    try {
      await invoke("set_trim", { start: s0, end: e0 });
      await refreshClip();
      if (playhead() < tStart() || playhead() > tEnd()) scrub(tStart());
    } catch (e) {
      await refreshClip();
      toast(t("Trim failed: {why}", { why: friendlyError(e) }), "error");
    }
  };

  // Zoom block dragging: grab the middle to move, the edges (8px) to resize.
  const [zoomDrag, setZoomDrag] = createSignal<{
    idx: number;
    mode: "move" | "l" | "r";
    grabT: number;
    orig: ZoomSeg;
    cur: { start: number; end: number };
    moved: boolean;
    downX: number;
  } | null>(null);
  const zoomGeom = (idx: number, z: ZoomSeg) => {
    const d = zoomDrag();
    return d && d.idx === idx ? d.cur : { start: z.start, end: z.end };
  };
  // `force` is set by the explicit edge handles ("l"/"r") and the body ("move").
  const onZoomDown = (idx: number, z: ZoomSeg, force: "l" | "r" | "move") => (e: PointerEvent) => {
    if (e.button !== 0) return; // the right one opens the menu
    e.stopPropagation();
    frameZoom.cancel();
    try { (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    beginSnapGesture(`z${idx}`);
    refreshTlRect();
    setZoomDrag({
      idx,
      mode: force,
      grabT: tlTime(e),
      orig: { ...z },
      cur: { start: z.start, end: z.end },
      moved: false,
      downX: e.clientX,
    });
  };
  // Clamp a dragged segment against its same-type neighbours so the timeline never shows
  // an overlap. `prevEnd` / `nextStart` are the facing edges of the adjacent segments
  // (folded together with the [0, duration] bounds by the callers).
  const clampSegDrag = (
    mode: "move" | "l" | "r",
    orig: { start: number; end: number },
    dt: number,
    minLen: number,
    prevEnd: number,
    nextStart: number,
  ) => {
    let { start, end } = orig;
    if (mode === "move") {
      const len = end - start;
      start = Math.min(Math.max(prevEnd, start + dt), nextStart - len);
      end = start + len;
    } else if (mode === "l") {
      start = Math.min(Math.max(prevEnd, start + dt), end - minLen);
    } else {
      end = Math.max(Math.min(nextStart, end + dt), start + minLen);
    }
    return { start, end };
  };

  // ── magnetic snapping ─────────────────────────────────────────────────────────────
  // Ported from palmier's SnapEngine: an 8px catch radius, the playhead gets a 1.5× radius
  // and wins ties, and a snap is "sticky", once engaged it takes 1.5× the radius to break
  // away. Alt bypasses. `snapHold` is the per-drag sticky target (seconds); `snapLine`
  // drives the guide that flashes across the timeline while a snap is engaged.
  const SNAP_PX = 8;
  const SNAP_STICKY = 1.5;
  const SNAP_PLAYHEAD = 1.5;
  let snapHold: number | null = null;
  const [snapLine, setSnapLine] = createSignal<number | null>(null);

  // Grid step: the smallest of these that renders ≥8px wide at the *effective* scale, so we
  // snap to whole seconds on a long clip and finer marks as the timeline is zoomed in.
  const snapGrid = () => {
    const pps = pxPerSec();
    if (pps <= 0) return 1;
    return [0.25, 0.5, 1, 5].find((s) => s * pps >= SNAP_PX) ?? 5;
  };

  // Fixed snap targets: clip bounds, the trim in/out, and every segment edge on every track
  // (cross-track alignment is free and useful). `excludeTag` drops the segment being dragged
  // so an edge never snaps to its own original position. Playhead and grid are added by
  // snapProbes so they can carry their own catch radius.
  const snapTargets = (excludeTag?: string): number[] => {
    const out: number[] = [0, duration()];
    const tr = trim();
    if (tr) {
      if (excludeTag !== "tS") out.push(tr.start);
      if (excludeTag !== "tE") out.push(tr.end);
    }
    const seg = (tag: string, s: number, e: number) => {
      if (tag !== excludeTag) out.push(s, e);
    };
    zooms().forEach((z, i) => {
      seg(`z${i}`, z.start, z.end);
    });
    speed().forEach((r, i) => {
      seg(`s${i}`, r.start, r.end);
    });
    cuts().forEach((c, i) => {
      seg(`c${i}`, c.start, c.end);
    });
    annBars().forEach((b) => {
      seg(`a${b.kind}${b.id}`, b.start, b.end);
    });
    return out;
  };

  // Snap the given probe time(s) to the nearest target. Returns the time offset to apply to
  // every probe (so a two-edge segment move shifts as one unit) plus the guide position, or
  // null when nothing is in reach. Playhead considered first + strict-less keeps its tie
  // priority; while a snap is held it takes 1.5× the radius for any probe to break away.
  // Fixed targets for the ACTIVE gesture, snapshotted once at pointer-down (snapTargets
  // sorts every edge on every track; rebuilding that on every pointermove is waste).
  // The playhead stays dynamic inside snapProbes.
  let activeSnapBase: number[] | null = null;
  const beginSnapGesture = (excludeTag: string) => {
    activeSnapBase = snapTargets(excludeTag);
    snapHold = null;
  };
  const endSnapGesture = () => {
    activeSnapBase = null;
    snapHold = null;
  };
  const snapProbes = (
    probes: number[],
    _excludeTag: string | undefined,
    alt: boolean,
  ): { off: number; line: number } | null => {
    const pps = pxPerSec();
    if (alt || !prefs.snapping() || pps <= 0) {
      snapHold = null;
      return null;
    }
    const base = SNAP_PX / pps; // 8px, in seconds
    if (snapHold !== null) {
      const hold = base * SNAP_STICKY;
      let bp: number | null = null;
      let bd = Number.POSITIVE_INFINITY;
      for (const p of probes) {
        const d = Math.abs(p - snapHold);
        if (d <= hold && d < bd) {
          bd = d;
          bp = p;
        }
      }
      if (bp !== null) return { off: snapHold - bp, line: snapHold };
      snapHold = null;
    }
    const targets = activeSnapBase ?? snapTargets(_excludeTag);
    const ph = playhead();
    const grid = snapGrid();
    // Collect every in-reach (probe, target) pair, then take the closest. Playhead is pushed
    // first (and compared with strict-less below) so it wins ties, its priority.
    const cands: { off: number; line: number; dist: number }[] = [];
    const consider = (p: number, target: number, thr: number) => {
      const d = Math.abs(p - target);
      if (d <= thr) cands.push({ off: target - p, line: target, dist: d });
    };
    for (const p of probes) {
      consider(p, ph, base * SNAP_PLAYHEAD); // playhead: wider radius, considered first
      for (const t of targets) consider(p, t, base);
      const g = Math.round(p / grid) * grid; // nearest grid line
      if (g >= 0 && g <= duration()) consider(p, g, base);
    }
    let best: { off: number; line: number; dist: number } | null = null;
    for (const c of cands) if (!best || c.dist < best.dist) best = c;
    if (!best) return null;
    snapHold = best.line;
    return { off: best.off, line: best.line };
  };

  // Snap a clamped segment drag: re-clamp with the snap offset folded into dt, and keep the
  // guide only if the intended edge actually reached the target (a neighbour may block it).
  const snapSegDrag = (
    mode: "move" | "l" | "r",
    orig: { start: number; end: number },
    dt: number,
    minLen: number,
    prevEnd: number,
    nextStart: number,
    excludeTag: string,
    alt: boolean,
  ) => {
    const c = clampSegDrag(mode, orig, dt, minLen, prevEnd, nextStart);
    const probes = mode === "move" ? [c.start, c.end] : mode === "l" ? [c.start] : [c.end];
    const snap = snapProbes(probes, excludeTag, alt);
    if (!snap) {
      setSnapLine(null);
      return c;
    }
    const c2 = clampSegDrag(mode, orig, dt + snap.off, minLen, prevEnd, nextStart);
    const landed =
      mode === "move"
        ? Math.abs(c2.start - snap.line) < 1e-4 || Math.abs(c2.end - snap.line) < 1e-4
        : mode === "l"
          ? Math.abs(c2.start - snap.line) < 1e-4
          : Math.abs(c2.end - snap.line) < 1e-4;
    if (landed) {
      setSnapLine(snap.line);
      return c2;
    }
    snapHold = null;
    setSnapLine(null);
    return c;
  };

  const onZoomMove = (e: PointerEvent) => {
    const d = zoomDrag();
    if (!d || !dragged(d, e)) return;
    const dt = tlTime(e) - d.grabT;
    const arr = zooms();
    const prevEnd = Math.max(0, arr[d.idx - 1]?.end ?? 0);
    const nextStart = Math.min(duration(), arr[d.idx + 1]?.start ?? duration());
    const { start, end } = snapSegDrag(d.mode, d.orig, dt, 0.2, prevEnd, nextStart, `z${d.idx}`, e.altKey);
    setZoomDrag({ ...d, cur: { start, end }, moved: true });
  };
  const onZoomUp = async (e?: PointerEvent) => {
    let d = zoomDrag();
    if (!d) {
      frameZoom.cancel();
      return;
    }
    if (e) {
      if (frameZoom.pending() || Math.abs(tlTime(e) - d.grabT) > 1e-6) frameZoom.flush(e, onZoomMove);
      else frameZoom.cancel();
    } else {
      frameZoom.flush();
    }
    d = zoomDrag();
    if (!d) return;
    setSnapLine(null);
    endSnapGesture();
    setSelected(null);
    setSelSpeed(null);
    setSelCut(null);
    if (d.moved) {
      // Commit the dragged geometry into the LOCAL model before clearing the drag
      // override, so the block never flashes back to its pre-drag position during the
      // engine round-trip. A rejected commit re-syncs from the engine (applyZoomEdit).
      setZooms(zooms().map((z, i) => (i === d.idx ? { ...z, start: d.cur.start, end: d.cur.end } : z)));
      setSelZoom(d.idx);
      setDirty(true);
      setZoomDrag(null);
      await applyZoomEdit(d.idx, d.cur.start, d.cur.end, zooms()[d.idx]?.amount ?? 1.8);
    } else {
      setZoomDrag(null);
      // A plain click: select the block and jump to it.
      setSelZoom(d.idx);
      scrub(d.orig.start);
    }
  };
  const onZoomCancel = () => {
    frameZoom.cancel();
    setZoomDrag(null);
    setSnapLine(null);
    endSnapGesture();
  };
  // Speed-band dragging: grab the chip to move the region, its edges (8px) to resize.
  const [speedDrag, setSpeedDrag] = createSignal<{
    idx: number;
    mode: "move" | "l" | "r";
    grabT: number;
    orig: SpeedRegion;
    cur: { start: number; end: number };
    moved: boolean;
    downX: number;
  } | null>(null);
  const speedGeom = (idx: number, r: SpeedRegion) => {
    const d = speedDrag();
    return d && d.idx === idx ? d.cur : { start: r.start, end: r.end };
  };
  const onSpeedDown = (idx: number, r: SpeedRegion, force: "l" | "r" | "move") => (e: PointerEvent) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    frameSpeed.cancel();
    try { (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    beginSnapGesture(`s${idx}`);
    refreshTlRect();
    setSpeedDrag({
      idx,
      mode: force,
      grabT: tlTime(e),
      orig: { ...r },
      cur: { start: r.start, end: r.end },
      moved: false,
      downX: e.clientX,
    });
  };
  const onSpeedMove = (e: PointerEvent) => {
    const d = speedDrag();
    if (!d || !dragged(d, e)) return;
    const dt = tlTime(e) - d.grabT;
    const arr = speed();
    const prevEnd = Math.max(0, arr[d.idx - 1]?.end ?? 0);
    const nextStart = Math.min(duration(), arr[d.idx + 1]?.start ?? duration());
    const { start, end } = snapSegDrag(d.mode, d.orig, dt, 0.2, prevEnd, nextStart, `s${d.idx}`, e.altKey);
    setSpeedDrag({ ...d, cur: { start, end }, moved: true });
  };
  const onSpeedUp = async (e?: PointerEvent) => {
    let d = speedDrag();
    if (!d) {
      frameSpeed.cancel();
      return;
    }
    if (e) {
      if (frameSpeed.pending() || Math.abs(tlTime(e) - d.grabT) > 1e-6) frameSpeed.flush(e, onSpeedMove);
      else frameSpeed.cancel();
    } else {
      frameSpeed.flush();
    }
    d = speedDrag();
    if (!d) return;
    setSnapLine(null);
    endSnapGesture();
    setSelected(null);
    setSelZoom(null);
    setSelCut(null);
    if (d.moved) {
      // Local-first commit (see onZoomUp): the band holds its dragged span until the
      // engine acknowledges, and refreshClip() reverts it if the commit is rejected.
      setSpeed(speed().map((r, i) => (i === d.idx ? { ...r, start: d.cur.start, end: d.cur.end } : r)));
      setSelSpeed(d.idx);
      setDirty(true);
      setSpeedDrag(null);
      await applySpeedEdit(d.idx, d.cur.start, d.cur.end, speed()[d.idx]?.factor ?? skimFactor());
    } else {
      setSpeedDrag(null);
      // A plain click: select the region and jump to it.
      setSelSpeed(d.idx);
      scrub(d.orig.start);
    }
  };
  const onSpeedCancel = () => {
    frameSpeed.cancel();
    setSpeedDrag(null);
    setSnapLine(null);
    endSnapGesture();
  };

  // Cut-band dragging: grab the chip to move the cut, its edges (8px) to resize.
  const [cutDrag, setCutDrag] = createSignal<{
    idx: number;
    mode: "move" | "l" | "r";
    grabT: number;
    orig: Trim;
    cur: { start: number; end: number };
    moved: boolean;
    downX: number;
  } | null>(null);
  const cutGeom = (idx: number, c: Trim) => {
    const d = cutDrag();
    return d && d.idx === idx ? d.cur : { start: c.start, end: c.end };
  };
  const onCutDown = (idx: number, c: Trim, force: "l" | "r" | "move") => (e: PointerEvent) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    frameCut.cancel();
    try { (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
    beginSnapGesture(`c${idx}`);
    refreshTlRect();
    setCutDrag({
      idx,
      mode: force,
      grabT: tlTime(e),
      orig: { ...c },
      cur: { start: c.start, end: c.end },
      moved: false,
      downX: e.clientX,
    });
  };
  const onCutMove = (e: PointerEvent) => {
    const d = cutDrag();
    if (!d || !dragged(d, e)) return;
    const dt = tlTime(e) - d.grabT;
    const arr = cuts();
    const prevEnd = Math.max(0, arr[d.idx - 1]?.end ?? 0);
    const nextStart = Math.min(duration(), arr[d.idx + 1]?.start ?? duration());
    const { start, end } = snapSegDrag(d.mode, d.orig, dt, 0.1, prevEnd, nextStart, `c${d.idx}`, e.altKey);
    setCutDrag({ ...d, cur: { start, end }, moved: true });
  };
  const onCutUp = async (e?: PointerEvent) => {
    let d = cutDrag();
    if (!d) {
      frameCut.cancel();
      return;
    }
    if (e) {
      if (frameCut.pending() || Math.abs(tlTime(e) - d.grabT) > 1e-6) frameCut.flush(e, onCutMove);
      else frameCut.cancel();
    } else {
      frameCut.flush();
    }
    d = cutDrag();
    if (!d) return;
    setSnapLine(null);
    endSnapGesture();
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    if (d.moved) {
      // Local-first commit (see onZoomUp).
      setCuts(cuts().map((c, i) => (i === d.idx ? { ...c, start: d.cur.start, end: d.cur.end } : c)));
      setDirty(true);
      setCutDrag(null);
      await applyCutEdit(d.idx, d.cur.start, d.cur.end);
    } else {
      setCutDrag(null);
      // A plain click: select the cut and jump to it.
      setSelCut(d.idx);
      scrub(d.orig.start);
    }
  };
  const onCutCancel = () => {
    frameCut.cancel();
    setCutDrag(null);
    setSnapLine(null);
    endSnapGesture();
  };

  const pct = (t: number) => (duration() > 0 ? (t / duration()) * 100 : 0);
  // Adaptive ruler: pick a "nice" major interval targeting ~90px between labels, then a
  // minor subdivision that keeps minor ticks ≥11px apart. The midpoint minor is drawn
  // taller. Mirrors the spacing logic in pro editors instead of a fixed tick count.
  const NICE_STEPS = [0.25, 0.5, 1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 1200, 1800, 3600];
  // Fit scale = the px-per-second at which the track exactly fills the viewport.
  const fitPps = () => (duration() > 0 ? tlWidth() / duration() : 0);
  // Effective px-per-second: the current zoom scale, or the fit scale in fit mode. EVERYTHING
  // downstream (ruler ticks, and, crucially, the snap catch radius which is SNAP_PX/pxPerSec)
  // reads this, so snap tolerances and grid stay constant in *screen pixels* at any zoom.
  const pxPerSec = () => tlScale() ?? fitPps();
  createEffect(() => {
    // Timeline zoom changes the track's rendered geometry: the cached rect goes stale.
    void tlScale();
    void duration();
    invalidateTlRect();
  });
  // The ceiling: ~200 px/s, or for a clip so short that it fills the view at more than that,
  // eight times what fits. fitPps() is the floor.
  const maxPps = () => Math.max(200, fitPps() * 8);
  const tlZoomedIn = () => tlScale() !== null && tlScale()! >= maxPps() - 0.001;
  // CSS width for the inner track: 100% in fit mode (exact old layout), else duration*scale
  // (never below the viewport, so a barely-zoomed track can't leave a gap).
  const trackWidth = () => {
    const s = tlScale();
    if (s == null || duration() <= 0) return "100%";
    return `${Math.max(duration() * s, tlWidth())}px`;
  };
  // Apply a new scale while keeping `tAnchor` (seconds) pinned under viewport pixel `keepX`.
  // Any target at or below fit snaps back to fit mode (null) so fit renders byte-identical.
  let scaleScrollRaf = 0;
  let wheelZoomRaf = 0;
  let wheelZoomDelta = 0;
  let wheelZoomClientX = 0;
  onCleanup(() => {
    if (scaleScrollRaf) cancelAnimationFrame(scaleScrollRaf);
    if (wheelZoomRaf) cancelAnimationFrame(wheelZoomRaf);
  });
  const applyScaleAnchored = (next: number, tAnchor: number, keepX: number) => {
    if (next <= fitPps() + 0.001 || duration() <= 0) {
      setTlScale(null);
      return;
    }
    const n = Math.min(maxPps(), next);
    setTlScale(n);
    // Width updates reactively; set scrollLeft after the DOM reflows.
    if (scaleScrollRaf) cancelAnimationFrame(scaleScrollRaf);
    scaleScrollRaf = requestAnimationFrame(() => {
      scaleScrollRaf = 0;
      if (!tlScrollEl) return;
      const w = duration() * n;
      const max = Math.max(0, w - tlScrollEl.clientWidth);
      const nextScroll = Math.max(0, Math.min(tAnchor * n - keepX, max));
      if (Math.abs(nextScroll - tlScrollEl.scrollLeft) >= 0.5) {
        tlScrollEl.scrollLeft = nextScroll;
      }
      if (Math.abs(nextScroll - untrack(tlScrollLeft)) >= 0.5) {
        setTlScrollLeft(nextScroll);
      }
    });
  };
  // +/− buttons: zoom around the centre of the current view.
  const zoomTimeline = (dir: 1 | -1) => {
    if (duration() <= 0) return;
    const cur = tlScale() ?? fitPps();
    if (cur <= 0) return;
    const w = tlScrollEl?.clientWidth ?? tlWidth();
    const centerX = (tlScrollEl?.scrollLeft ?? 0) + w / 2;
    applyScaleAnchored(cur * (dir > 0 ? 1.6 : 1 / 1.6), centerX / cur, w / 2);
  };
  // Ctrl+wheel zooms around the cursor (rAF-coalesced so trackpad pinch/high-Hz wheels
  // never trigger multiple layout reads or redraws per frame); plain wheel scrolls
  // horizontally when zoomed. On a Mac, Command+wheel and trackpad pinch zoom too.
  const onTlWheel = (e: WheelEvent) => {
    if (!hasClip() || duration() <= 0) return;
    if (mod(e) || e.ctrlKey) {
      e.preventDefault();
      wheelZoomDelta += e.deltaY;
      wheelZoomClientX = e.clientX;
      if (wheelZoomRaf) return;
      wheelZoomRaf = requestAnimationFrame(() => {
        wheelZoomRaf = 0;
        const dy = wheelZoomDelta;
        const cx = wheelZoomClientX;
        wheelZoomDelta = 0;
        if (!hasClip() || duration() <= 0) return;
        const cur = tlScale() ?? fitPps();
        if (cur <= 0) return;
        const box = (tlScrollEl ?? tlEl)?.getBoundingClientRect();
        if (!box) return;
        const keepX = cx - box.left;
        applyScaleAnchored(cur * Math.exp(-dy * 0.0015), timeFromClientX(cx), keepX);
      });
    } else if (tlScale() != null && tlScrollEl) {
      const delta = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.deltaY;
      if (delta !== 0) {
        e.preventDefault();
        tlScrollEl.scrollLeft += delta;
      }
    }
  };
  // Re-fit if the viewport grew past the current scale (window resize / smaller clip): the
  // fit floor rose above the zoom, so drop back to fit mode rather than show a sub-fit track.
  createEffect(() => {
    const s = tlScale();
    if (s != null && s < fitPps()) setTlScale(null);
  });
  // While zoomed, keep the playhead on screen: when it leaves the visible span, jump the
  // wrapper so the head sits ~40% from the left. Uses cached tlScrollLeft/tlWidth instead of
  // forcing synchronous DOM layout reads on every playback tick.
  createEffect(() => {
    const s = tlScale();
    const ph = playhead();
    if (s == null || !tlScrollEl) return;
    const x = ph * s;
    const view = untrack(tlScrollLeft);
    const w = untrack(tlWidth);
    if (w <= 0) return;
    if (x < view + 24 || x > view + w - 24) {
      const max = Math.max(0, duration() * s - w);
      const nextScroll = Math.max(0, Math.min(x - w * 0.4, max));
      if (Math.abs(nextScroll - view) >= 0.5) {
        tlScrollEl.scrollLeft = nextScroll;
        setTlScrollLeft(nextScroll);
      }
    }
  });
  const tickStep = () => {
    const target = pxPerSec() > 0 ? 90 / pxPerSec() : duration();
    return NICE_STEPS.find((s) => s >= target) ?? NICE_STEPS[NICE_STEPS.length - 1];
  };
  const minorStep = (major: number) => {
    for (const div of [5, 4, 2]) {
      const s = major / div;
      if (s * pxPerSec() >= 11) return s;
    }
    return major;
  };
  // Virtualized ruler ticks: render only the visible viewport window + overscan so a 1-hour
  // recording zoomed to 200 px/s renders ~150 ticks instead of 36,001 DOM nodes, and cache
  // the rendered index window so micro-scrolls inside the overscan reuse the same array.
  type TickMark = { t: number; label: string; mid: boolean };
  const EMPTY_TICKS: TickMark[] = [];
  let tickCache: { d: number; major: number; minor: number; iStart: number; iEnd: number; list: TickMark[] } | null =
    null;
  const tickMarks = createMemo<TickMark[]>(() => {
    const d = duration();
    if (d <= 0) {
      tickCache = null;
      return EMPTY_TICKS;
    }
    const major = tickStep();
    const minor = minorStep(major);
    const pps = pxPerSec();
    const totalCount = Math.floor(d / minor + 1e-9);
    const zoomed = tlScale() != null && pps > 0 && tlWidth() > 0;
    const scroll = zoomed ? tlScrollLeft() : 0;
    const width = zoomed ? tlWidth() : 0;
    const visStart = zoomed ? Math.max(0, Math.floor(Math.max(0, scroll) / pps / minor)) : 0;
    const visEnd = zoomed ? Math.min(totalCount, Math.ceil(Math.min(d, (scroll + width) / pps) / minor)) : totalCount;
    if (
      tickCache &&
      tickCache.d === d &&
      tickCache.major === major &&
      tickCache.minor === minor &&
      visStart >= tickCache.iStart &&
      visEnd <= tickCache.iEnd
    ) {
      return tickCache.list;
    }
    let iStart = 0;
    let iEnd = totalCount;
    if (zoomed) {
      const overscanPx = 240;
      const tMin = Math.max(0, (scroll - overscanPx) / pps);
      const tMax = Math.min(d, (scroll + width + overscanPx) / pps);
      iStart = Math.max(0, Math.floor(tMin / minor));
      iEnd = Math.min(totalCount, Math.ceil(tMax / minor));
    }
    if (
      tickCache &&
      tickCache.d === d &&
      tickCache.major === major &&
      tickCache.minor === minor &&
      tickCache.iStart === iStart &&
      tickCache.iEnd === iEnd
    ) {
      return tickCache.list;
    }
    const out: TickMark[] = [];
    const decimals = major === 0.25 ? 2 : major === 0.5 ? 1 : 0;
    for (let i = iStart; i <= iEnd; i++) {
      const t = i * minor;
      const ratio = t / major;
      const isMajor = Math.abs(ratio - Math.round(ratio)) < 1e-6;
      const frac = ((t % major) + major) % major;
      const isMid = !isMajor && Math.abs(frac - major / 2) < minor / 8;
      // Derive labels from the exact major interval, avoiding float drift at minute boundaries.
      const time = Math.round(ratio) * major;
      const label = isMajor ? fmt(time) + (decimals ? (time % 1).toFixed(decimals).slice(1) : "") : "";
      out.push({ t, label, mid: isMid });
    }
    tickCache = { d, major, minor, iStart, iEnd, list: out };
    return out;
  });

  // Annotation bar dragging: grab the middle to move it in time, the edges to resize
  // how long it stays on screen.
  const [annDrag, setAnnDrag] = createSignal<{
    kind: Kind;
    id: number;
    mode: "move" | "l" | "r";
    grabT: number;
    orig: { start: number; end: number };
    cur: { start: number; end: number };
    moved: boolean;
    downX: number;
    // A Shift/Ctrl-click on the bar toggles multi-selection instead of selecting/retiming.
    additive: boolean;
  } | null>(null);
  const annGeom = (b: { kind: Kind; id: number; start: number; end: number }) => {
    const d = annDrag();
    return d && d.kind === b.kind && d.id === b.id ? d.cur : { start: b.start, end: b.end };
  };
  const onAnnDown =
    (b: { kind: Kind; id: number; start: number; end: number }, force: "l" | "r" | "move") =>
    (e: PointerEvent) => {
      if (e.button !== 0) return;
      e.stopPropagation();
      frameAnn.cancel();
      try { (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId); } catch { /* synthetic/inactive pointer: drag still tracks via bubbling */ }
      beginSnapGesture(`a${b.kind}${b.id}`);
      refreshTlRect();
      setAnnDrag({
        kind: b.kind,
        id: b.id,
        mode: force,
        grabT: tlTime(e),
        orig: { start: b.start, end: b.end },
        cur: { start: b.start, end: b.end },
        moved: false,
        downX: e.clientX,
        additive: force === "move" && (e.shiftKey || e.ctrlKey || e.metaKey),
      });
    };
  const onAnnMove = (e: PointerEvent) => {
    const d = annDrag();
    if (!d || !dragged(d, e)) return;
    const dt = tlTime(e) - d.grabT;
    const { start, end } = snapSegDrag(d.mode, d.orig, dt, 0.2, 0, duration(), `a${d.kind}${d.id}`, e.altKey);
    setAnnDrag({ ...d, cur: { start, end }, moved: true });
  };
  const onAnnUp = async (e?: PointerEvent) => {
    let d = annDrag();
    if (!d) {
      frameAnn.cancel();
      return;
    }
    if (e) {
      if (frameAnn.pending() || Math.abs(tlTime(e) - d.grabT) > 1e-6) frameAnn.flush(e, onAnnMove);
      else frameAnn.cancel();
    } else {
      frameAnn.flush();
    }
    d = annDrag();
    if (!d) return;
    setAnnDrag(null);
    setSnapLine(null);
    endSnapGesture();
    // A Shift/Ctrl-click (no drag) toggles the bar in/out of the multi-selection.
    if (d.additive && !d.moved) {
      toggleSelect(d.kind, d.id);
      scrub(d.orig.start);
      return;
    }
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    clearExtra();
    setSelected({ kind: d.kind, id: d.id });
    if (d.moved) {
      // Local-first commit: the lane bar holds its dragged span until the engine answers.
      patchAnn(d.kind, d.id, (a) => {
        const r = (a as TextAnn).range;
        (a as TextAnn).range = { ...r, start: d.cur.start, end: d.cur.end };
      });
      setDirty(true);
      try {
        await invoke("update_annotation_range", { id: d.id, start: d.cur.start, end: d.cur.end });
        await refresh();
        await pushSeek(playhead());
      } catch (e) {
        await refresh(); // rejected: engine truth restores the old span
        toast(t("Retime failed: {why}", { why: friendlyError(e) }), "error");
      }
    } else {
      scrub(d.orig.start);
    }
  };
  const onAnnCancel = () => {
    frameAnn.cancel();
    setAnnDrag(null);
    setSnapLine(null);
    endSnapGesture();
  };

  // All annotations as flat timeline bars, sorted by start time. Memoized on the anns()
  // reference AND reusing bar objects per kind:id, so Solid's <For> keeps DOM rows across
  // refreshes (new objects every call would recreate every lane on every edit).
  let barsCacheSrc: AnnotationSet | null = null;
  let barsCacheLang = locale();
  let barsCache: { kind: Kind; id: number; start: number; end: number; label: string }[] = [];
  const annBars = () => {

    const a = anns();
    // The labels are in the interface language, so a language change rebuilds them too.
    if (a !== barsCacheSrc || locale() !== barsCacheLang) {
      const prev = new Map(barsCache.map((b) => [`${b.kind}:${b.id}`, b]));
      const next: typeof barsCache = [];
      for (const tx of a.texts)
        next.push({ kind: "text", id: tx.id, start: tx.range.start, end: tx.range.end, label: tx.text || t("Text") });
      for (const ar of a.arrows)
        next.push({
          kind: "arrow",
          id: ar.id,
          start: ar.range.start,
          end: ar.range.end,
          label: ar.style === "Line" ? t("Line") : t("Arrow"),
        });
      for (const b of a.highlights)
        next.push({
          kind: "box",
          id: b.id,
          start: b.range.start,
          end: b.range.end,
          label: boxLabel(b),
        });
      for (const st of a.strokes)
        next.push({
          kind: "stroke",
          id: st.id,
          start: st.range.start,
          end: st.range.end,
          label: isMarker(st) ? t("Marker") : t("Pen"),
        });
      // Reuse the previous object for an unchanged id+span so row identity survives.
      for (let i = 0; i < next.length; i++) {
        const bar = next[i];
        const old = prev.get(`${bar.kind}:${bar.id}`);
        if (old && old.start === bar.start && old.end === bar.end && old.label === bar.label) {
          next[i] = old;
        }
      }
      barsCache = next.sort((x, y) => x.start - y.start);
      barsCacheSrc = a;
      barsCacheLang = locale();
    }
    return barsCache;
  };

  const somethingSelected = () =>
    !!selected() ||
    selZoom() !== null ||
    selSpeed() !== null ||
    selCut() !== null ||
    selectedCaption() !== null;
  // One selection at a time: picking anything else lets go of the caption.
  createEffect(() => {
    if (selected() || selZoom() !== null || selSpeed() !== null || selCut() !== null) {
      setSelCaption(null);
    }
  });
  const selectedCaption = () => {
    const id = selCaption();
    return id === null ? null : (captions.list().find((c) => c.id === id) ?? null);
  };
  /** Select one timeline segment (the keyboard path; a pointer selects on release). */
  const selectSegment = (kind: "zoom" | "speed" | "cut", index: number) => {
    setSelected(null);
    setSelZoom(kind === "zoom" ? index : null);
    setSelSpeed(kind === "speed" ? index : null);
    setSelCut(kind === "cut" ? index : null);
  };
  /** Select one annotation, dropping any other selection. */
  const selectAnnotation = (kind: Kind, id: number) => {
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    clearExtra();
    setSelected({ kind, id });
  };
  const selectCaption = (id: number | null) => {
    setSelected(null);
    setSelZoom(null);
    setSelSpeed(null);
    setSelCut(null);
    setSelCaption(id);
  };
  const deleteSelectedCaption = async () => {
    const id = selCaption();
    if (id === null) return;
    setSelCaption(null);
    if (await captions.remove(id)) setStatus(t("Caption deleted"));
  };
  /** Add a caption at the playhead and select it, ready to type into. */
  const addCaptionAtPlayhead = async () => {
    if (!hasClip()) return;
    const id = await captions.add(addMoment(), "");
    if (id !== null) selectCaption(id);
  };

  // ── caption bars: drag to move, edges to retime, click to select ───────────────
  const [captionDrag, setCaptionDrag] = createSignal<{
    id: number;
    mode: "move" | "l" | "r";
    grabT: number;
    orig: { start: number; end: number };
    cur: { start: number; end: number };
    moved: boolean;
    downX: number;
  } | null>(null);
  // Memoize the ID so the selector only scans its keys when a drag starts or ends.
  // Only the active bar subscribes to the changing range on each pointer frame.
  const isCaptionDragging = createSelector(createMemo(() => captionDrag()?.id));
  const captionGeom = (c: Caption) => {
    const d = isCaptionDragging(c.id) ? captionDrag() : null;
    return d && d.id === c.id ? d.cur : { start: c.range.start, end: c.range.end };
  };
  const onCaptionDown = (c: Caption, force: "l" | "r" | "move") => (e: PointerEvent) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    frameCaption.cancel();
    try { (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId); } catch { /* synthetic pointer */ }
    beginSnapGesture(`cap${c.id}`);
    refreshTlRect();
    const orig = { start: c.range.start, end: c.range.end };
    setCaptionDrag({ id: c.id, mode: force, grabT: tlTime(e), orig, cur: { ...orig }, moved: false, downX: e.clientX });
  };
  const onCaptionMove = (e: PointerEvent) => {
    const d = captionDrag();
    if (!d || !dragged(d, e)) return;
    const dt = tlTime(e) - d.grabT;
    const all = captions.list();
    const i = all.findIndex((c) => c.id === d.id);
    const prevEnd = Math.max(0, all[i - 1]?.range.end ?? 0);
    const nextStart = Math.min(duration(), all[i + 1]?.range.start ?? duration());
    const { start, end } = snapSegDrag(d.mode, d.orig, dt, 0.2, prevEnd, nextStart, `cap${d.id}`, e.altKey);
    setCaptionDrag({ ...d, cur: { start, end }, moved: true });
  };
  const onCaptionUp = async (e?: PointerEvent) => {
    let d = captionDrag();
    if (!d) {
      frameCaption.cancel();
      return;
    }
    if (e) {
      if (frameCaption.pending() || Math.abs(tlTime(e) - d.grabT) > 1e-6) frameCaption.flush(e, onCaptionMove);
      else frameCaption.cancel();
    } else {
      frameCaption.flush();
    }
    d = captionDrag();
    if (!d) return;
    setSnapLine(null);
    endSnapGesture();
    selectCaption(d.id);
    setCaptionDrag(null);
    if (d.moved) {
      await captions.setRange(d.id, d.cur.start, d.cur.end);
    } else {
      // A plain click: select the caption and show its moment.
      scrub(d.orig.start + 0.01);
    }
  };
  const onCaptionCancel = () => {
    frameCaption.cancel();
    setCaptionDrag(null);
    setSnapLine(null);
    endSnapGesture();
  };
  // A drawing tool is armed (not Select). Used to swap the inspector into a tool-context card.
  const drawingToolActive = () => hasClip() && tool() !== "select";

  const safeName = () => fileStem(projectName());

  const [saving, setSaving] = createSignal(false);
  /** Resolves once no save is running. */
  let saveDone: Promise<void> = Promise.resolve();
  const saveProjectTo = async (dir: string, named = false) => {
    if (!saving()) saveDone = writeProject(dir, named);
    await saveDone;
  };
  /** Write the project to `dir`. `named`: the user typed that folder's name, so it is the
   *  project's name now too. */
  const writeProject = async (dir: string, named: boolean) => {
    const rename = (name: string) => {
      setProjectName(name);
      // Part of saving, not an edit to undo.
      return invoke("set_project_name", { name, quiet: true }).catch(() => undefined);
    };
    let undoRename = () => {};
    setSaving(true);
    setStatus(t("Saving project…"), "busy");
    try {
      await renameChain;
      await flushEdits();
      const savedVersion = editVersion;
      const savedClip = clipId();
      const clip = { duration: duration(), size: outSize() };
      const thumb = captureThumb();
      const folderStem = baseName(dir).replace(/\.vuoom$/i, "") || t("Untitled");
      const currentName = projectName().trim();
      const effectiveName = named || !currentName || currentName === t("Untitled") ? folderStem : currentName;
      if (effectiveName !== currentName) {
        const before = projectName();
        // Not over another clip opened meanwhile, or another name given to this one.
        undoRename = () => {
          if (clipId() === savedClip && projectName() === effectiveName) void rename(before);
        };
        await rename(effectiveName);
      }
      await invoke("save_project_bundle", { dir });
      undoRename = () => {};
      // Another clip may have been opened while this one was being written: that one keeps
      // its own folder and unsaved edits.
      if (clipId() === savedClip) {
        if (editVersion === savedVersion) setDirty(false);
        setProjectDir(dir);
      }
      rememberRecent(dir, thumb, effectiveName, clip);
      setStatus(t("Saved {dir}", { dir }));
      toast(t("Project saved"), "success");
    } catch (e) {
      // Nothing was saved under the new name, so the project still has its old one.
      undoRename();
      fail(t("Save failed"), e);
    } finally {
      setSaving(false);
    }
  };
  /** Save as: a new project is always named by hand, in the save folder. */
  const onSaveProjectAs = async () => {
    if (!hasClip() || saving()) return;
    const offered = safeName();
    const dir = await oneDialog(() =>
      pickSavePath(offered, "vuoom", { name: t("Vuoom project"), extensions: ["vuoom"] }, true),
    );
    if (dir) await saveProjectTo(dir, baseName(dir).replace(/\.vuoom$/i, "") !== offered);
  };
  /** Save: straight back into the project's folder; a take never saved asks where first. */
  const onSaveProject = async () => {
    if (!hasClip() || saving()) return;
    const dir = projectDir();
    if (dir) await saveProjectTo(dir);
    else await onSaveProjectAs();
  };

  const onRecover = async () => {
    const ok = await confirmDiscard(
      t("Recover your last take? Unsaved edits to the current clip will be discarded."),
      t("Discard & recover"),
    );
    if (!ok || busy()) return;
    stopPlayback();
    setStatus(t("Recovering your last session…"), "busy");
    setBusy(t("Recovering your last session…"));
    try {
      const summary = await invoke<RecordingSummary>("recover_session");
      setProjectName(t("Recovered take")); // its own name, if it has one, comes with the clip
      await loadFinishedClip(summary);
      void refreshRecoverable();
      setStatus(t("Recovered {duration}s. Don't forget to export.", { duration: summary.duration.toFixed(1) }));
      if (summary.warning) warnAboutTake(summary);
      else toast(t("Last session recovered"), "success");
    } catch (e) {
      setRecoverable(null);
      fail(t("Recovery failed"), e);
    } finally {
      setBusy(null);
    }
  };

  // Probe the recovery store's disk usage for the shortcuts-panel storage line.
  const refreshStorage = async () => {
    try {
      const s = await invoke<{ bytes: number; sessions: number }>("recovery_storage");
      setRecoveryBytes(s.bytes);
    } catch {
      setRecoveryBytes(null);
    }
  };
  // Load the size lazily whenever the shortcuts panel opens, so it's current without polling.
  createEffect(() => {
    if (showShortcuts()) void refreshStorage();
  });

  // Delete recovery data from previous sessions. Settings asks first, in place; the
  // currently-loaded clip's store is always kept by the backend.
  const clearStorage = async () => {
    setClearingStorage(true);
    try {
      const freed = await invoke<number>("clear_recovery_storage");
      await refreshStorage();
      await refreshRecoverable();
      setStatus(t("Cleared {freed} of recovery data", { freed: fmtBytes(freed) }));
    } catch (e) {
      fail(t("Couldn't clear storage"), e);
    } finally {
      setClearingStorage(false);
    }
  };

  const onOpenProject = async () => {
    if (busy() !== null || !(await confirmDiscard(openDiscard(), t("Discard & open")))) return;
    const dir = await oneDialog(() => open({ directory: true, title: t("Open a .vuoom project folder") }));
    if (!dir || Array.isArray(dir)) return;
    await openProjectAt(dir);
  };


  // ── timeline surface gestures ───────────────────────────────────────────────────
  // Press anywhere on the timeline scrubs; a plain click (not a drag) on the empty zoom
  // lane adds a zoom at that moment.
  const onTlDown = (e: PointerEvent) => {
    if (!hasClip() || e.button !== 0) return;
    frameTl.cancel();
    try {
      (e.currentTarget as Element).setPointerCapture(e.pointerId);
    } catch {
      /* synthetic/inactive pointer: drag still tracks via bubbling */
    }
    tlDrag = true;
    tlMoved = false;
    refreshTlRect();
    tlDownX = e.clientX;
    tlDownY = e.clientY;
    const target = e.target as Element;
    tlDownInZoomLane = !!target.closest(".tl-zoomlane") && !target.closest(".tl-seg, .tl-handle");
    setHoverT(null);
    setGhostT(null);
    tlSeekFromEvent(e);
  };
  const onTlUp = (e: PointerEvent) => {
    const hadPending = frameTl.pending();
    frameTl.cancel();
    if (tlDrag) {
      const isZoomClick =
        tlDownInZoomLane &&
        Math.abs(e.clientX - tlDownX) <= 5 &&
        Math.abs(e.clientY - tlDownY) <= 5;
      if (isZoomClick) {
        void addZoomAt(timeFromClientX(e.clientX));
      } else if (hadPending || tlMoved || e.clientX !== tlDownX) {
        tlSeekFromEvent(e);
      }
    }
    tlDownInZoomLane = false;
    tlDrag = false;
    tlMoved = false;
    if (interactiveScrub) scheduleScrubSettle(SCRUB_SETTLE_MS);
  };
  const onTlCancel = () => {
    frameTl.cancel();
    tlDrag = false;
    tlMoved = false;
    tlDownInZoomLane = false;
    if (interactiveScrub) scheduleScrubSettle(SCRUB_SETTLE_MS);
    endSnapGesture();
    setSnapLine(null);
    setHoverT(null);
    setGhostT(null);
  };

  // ── autosave for crash recovery ────────────────────────────────────────────────
  // Every few seconds, if anything changed, the engine writes the edited project next to
  // the take's frames. Recovery after a crash then restores the edits, not just the raw
  // recording. Cheap (a JSON write) and skipped while recording.
  const AUTOSAVE_MS = 8000;
  let autosaveInFlight = false;
  /** An autosave failed and the user has been told; said again only after one works. */
  let autosaveWarned = false;
  const autosave = window.setInterval(() => {
    if (autosaveInFlight || !hasClip() || ownsScreen(recordFlow()) || editVersion === persistedVersion) return;
    const v = editVersion;
    autosaveInFlight = true;
    invoke("persist_edits")
      .then(() => {
        persistedVersion = v;
        autosaveWarned = false;
      })
      .catch((e) => {
        if (autosaveWarned) return;
        autosaveWarned = true;
        toast(t("Your edits aren't being backed up ({why}). Save the project to keep them.", { why: friendlyError(e) }), "error", 12000);
      })
      .finally(() => {
        autosaveInFlight = false;
      });
  }, AUTOSAVE_MS);
  onCleanup(() => clearInterval(autosave));

  // ── leaving ──────────────────────────────────────────────────────────────────────
  /** Vuoom is about to end (the window closes, an update or a restart). A take keeps its edits
   *  in its own folder and is offered again next time; a project's would be gone, so ask.
   *  Resolves false when the user would rather stay. */
  let leaving = false;
  /** Ask about anything that would be lost, once at a time: `false` also while already asking. */
  const readyToLeave = async (): Promise<boolean> => {
    if (leaving) return false;
    leaving = true;
    try {
      return await settleBeforeLeaving();
    } finally {
      leaving = false;
    }
  };
  const settleBeforeLeaving = async (): Promise<boolean> => {
    if (exporting()) {
      const go = await ask(t("An export is still running. Leaving now stops it."), {
        title: t("Stop the export?"),
        kind: "warning",
        okLabel: t("Stop and leave"),
        cancelLabel: t("Keep exporting"),
      });
      if (!go) return false;
    }
    // A project half written is no project: let a save that is running finish.
    await saveDone;
    if (hasClip() && !(await keepOrDropEdits())) return false;
    // Only now is it certain: the question about the edits can still be answered with Cancel.
    if (exporting()) await invoke("cancel_export").catch(() => undefined);
    return true;
  };
  const keepOrDropEdits = async (): Promise<boolean> => {
    await flushEdits();
    if (dirty() && projectDir()) {
      const answer = await askToSave(t('Save your changes to "{name}"?', { name: projectName() }), {
        title: t("Unsaved changes"),
        save: t("Save"),
        discard: t("Don't save"),
        cancel: t("Cancel"),
      });
      if (answer === "cancel") return false;
      if (answer === "save") {
        await onSaveProject();
        // A failed save has said why; the edits are still here.
        if (dirty()) return false;
      } else {
        // They were backed up as they were made, and would be offered at the next start.
        await invoke("forget_edits").catch(() => undefined);
      }
    } else if (editVersion !== persistedVersion) {
      await invoke("persist_edits").catch(() => undefined);
    }
    return true;
  };
  if (!isMock) {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    onCleanup(() => {
      disposed = true;
      unlisten?.();
    });
    void getCurrentWindow()
      .onCloseRequested(async (event) => {
        // The record flow has its own way out (Stop, or Esc), and a second click on Close
        // while the question is up changes nothing.
        if (ownsScreen(recordFlow())) {
          event.preventDefault();
          return;
        }
        try {
          if (!(await readyToLeave())) event.preventDefault();
        } catch (e) {
          // Whatever went wrong here must never keep the window from closing.
          console.error("close check failed:", e);
        }
      })
      .then((un) => {
        if (disposed) un();
        else unlisten = un;
      })
      .catch(() => undefined);
  }

  // ── DOM refs ─────────────────────────────────────────────────────────────────────
  // Components register the elements they own; size-tracking elements get a
  // ResizeObserver that is swapped out when the element is re-created (e.g. a panel
  // collapsing and re-opening).
  const observers = new Map<string, ResizeObserver>();
  const observe = (
    key: string,
    el: Element,
    cb: (entries?: ResizeObserverEntry[]) => void,
    devicePixels = false,
  ) => {
    observers.get(key)?.disconnect();
    const ro = new ResizeObserver((entries) => cb(entries));
    if (devicePixels) {
      try {
        ro.observe(el, { box: "device-pixel-content-box" });
      } catch {
        ro.observe(el);
      }
    } else {
      ro.observe(el);
    }
    observers.set(key, ro);
    cb();
  };
  onCleanup(() => {
    for (const ro of observers.values()) ro.disconnect();
    observers.clear();
  });
  /** The timeline's body went away (collapsed): let go of it, or its whole subtree stays. */
  const detachTimeline = (el: HTMLElement) => {
    if (tlEl !== el) return;
    onTlCancel();
    tlEl.removeEventListener("wheel", onTlWheel);
    observers.get("timeline")?.disconnect();
    observers.delete("timeline");
    tlEl = undefined;
    tlScrollEl = undefined;
    tlTrackEl = undefined;
    invalidateTlRect();
  };
  const detachCanvas = () => {
    preview.detach?.();
    canvasEl = undefined;
  };
  const refs = {
    canvas: (el: HTMLCanvasElement) => {
      canvasEl = el;
      preview.attach(el);
      // Repaint into the fresh canvas (the engine only pushes frames on seek/edit).
      if (hasClip()) queueMicrotask(() => void pushSeek(playhead(), !playing()));
    },
    stage: (el: HTMLDivElement) => {
      stageEl = el;
      const syncStage = (entries?: ResizeObserverEntry[]) => {
        clearStageRect();
        const rect = el.getBoundingClientRect();
        const w = rect.width || el.clientWidth || 1;
        const h = rect.height || el.clientHeight || 1;
        setStage({ w, h });
        const dpBox = entries?.[0]?.devicePixelContentBoxSize?.[0]?.inlineSize;
        const phys = dpBox
          ? Math.max(64, Math.round(dpBox))
          : Math.max(64, Math.round(w * (window.devicePixelRatio || 1)));
        setStagePhysWidth(phys);
      };
      observe("stage", el, syncStage, true);
    },
    timeline: (el: HTMLDivElement) => {
      if (tlEl && tlEl !== el) tlEl.removeEventListener("wheel", onTlWheel);
      tlEl = el;
      el.addEventListener("wheel", onTlWheel, { passive: false });
      observe("timeline", el, () => {
        setTlWidth(el.clientWidth || 800);
        invalidateTlRect();
      });
    },
    tlScroll: (el: HTMLDivElement) => {
      tlScrollEl = el;
    },
    tlTrack: (el: HTMLDivElement) => {
      tlTrackEl = el;
    },
    contentInput: (el: HTMLTextAreaElement) => {
      contentInput = el;
      // The field mounts after the selection changed, so seed it now.
      el.value = selectedText()?.text ?? "";
    },
  };

  return {
    thumbs,
    playbackMap,
    frameInfo,
    applyFrameStyle,
    applyBackgroundCustom,
    editFades,
    cropEdit,
    cropDraft,
    setCropDraft,
    beginCropEdit,
    finishCropEdit,
    commitTrim,
    settingsTab,
    setSettingsTab,
    showPalette,
    setShowPalette,
    isModal,
    recordMode,
    sourceTab,
    setSourceTab,
    refs,
    onTlDown,
    onTlUp,
    onTlCancel,
    tool,
    setTool,
    toolLock,
    setToolLock,
    pickTool,
    lockTool,
    status,
    statusKind,
    setStatus,
    canUndo,
    canRedo,
    projectName,
    setProjectName,
    editingText,
    isEditingText,
    isZoomSelected,
    isSpeedSelected,
    isCutSelected,
    isCaptionSelected,
    captureStageRect,
    clearStageRect,
    detachCanvas,
    detachTimeline,
    keysTaken,
    recordStep,
    engineError,
    updateProgress,
    exportRevision,
    setExporting,
    exporting,
    flushEdits,
    theme,
    resolvedTheme,
    setTheme,
    hasClip,
    clipId,
    outSize,
    sourceSize,
    sourceFps,
    tlScrollLeft,
    dirty,
    markExported,
    duration,
    playhead,
    playing,
    audio,
    captions,
    selCaption,
    selectedCaption,
    selectCaption,
    selectSegment,
    selectAnnotation,
    deleteSelectedCaption,
    addCaptionAtPlayhead,
    captionGeom,
    onCaptionDown,
    onCaptionMove,
    onCaptionUp,
    onCaptionCancel,
    frameCaption,
    cursorStyle,
    pointerSettings,
    cameraOverlay,
    updateCamera,
    pointerCaptured,
    toggleCursor,
    setCursorSize,
    setCursorSmoothing,
    setCursorHideIdle,
    setCursorColor,
    setCursorHalo,
    setCursorOpacity,
    setCursorShadow,
    setCursorLook,
    setCursorHotspot,
    chooseCursorPicture,
    pointerPicture,
    clickStyle,
    updateClickStyle,
    setClickColor,
    looping,
    setLooping,
    anns,
    zooms,
    trim,
    speed,
    cuts,
    selZoom,
    setSelZoom,
    selSpeed,
    setSelSpeed,
    selCut,
    setSelCut,
    skimFactor,
    setSkimFactor,
    showClicks,
    motionBlur,
    showKeys,
    crop,
    setCrop,
    framePreset,
    setFramePreset,
    bgPreset,
    recoverable,
    selected,
    setSelected,
    clearExtra,
    isSelected,
    toggleSelect,
    selCount,
    selectedAnns,
    setColorMulti,
    setOpacityMulti,
    editRangeMulti,
    moveMultiToPlayhead,
    placeDefaultForTool,
    drag,
    setDrag,
    stage,
    frameAspect,
    tlWidth,
    tlScale,
    tlZoomedIn,
    setTlScale,
    snapX,
    setSnapX,
    snapY,
    setSnapY,
    showExport,
    setShowExport,
    recordFlow,
    zoomAmount,
    setZoomAmount,
    update,
    updating,
    updateNote,
    checkingUpdate,
    gpuLost,
    setGpuLost,
    showWelcome,
    recoveryBytes,
    clearingStorage,
    recents,
    removeRecent,
    recentSearch,
    setRecentSearch,
    openRecent,
    fmtAgo,
    hoverT,
    ghostT,
    setGhostT,
    onTlHoverLeave,
    onTlPointerMove,
    frameTl,
    frameZoom,
    frameSpeed,
    frameCut,
    frameAnn,
    frameTrim,
    frameCanvas,
    frameFocus,
    checkForUpdate,
    runUpdate,
    copyDiagnostics,
    openLogsFolder,
    dismissWelcome,
    scrub,
    tStart,
    tEnd,
    togglePlay,
    restart,
    norm,
    px,
    inView,
    isGhost,
    annOpacity,
    liveGeom,
    boxGeom,
    liveFont,
    hitTest,
    onPointerDown,
    onPointerMove,
    onPointerUp,
    onCanvasCancel,
    selectedText,
    selectedBox,
    selectedArrow,
    editStyle,
    setShape,
    setArrowStyle,
    addTake,
    trySample,
    busy,
    setMaskPixelate,
    arrowLook,
    setArrowLook,
    shapeEllipse,
    setShapeEllipse,
    setOpacity,
    isMask,
    isSpotlight,
    inspTitle,
    selectedColor,
    setColor,
    editText,
    editFontSize,
    editTextStyle,
    selectedRange,
    editRange,
    deleteSelection,
    doUndo,
    doRedo,
    duplicateSelected,
    reorderSelected,
    clipboard,
    copySelected,
    pasteClipboard,
    editingTextAnn,
    editTextLive,
    finishTextEdit,
    showSource,
    closeSourcePicker,
    sources,
    startRecord,
    beginRecordWith,
    onRecordFinished,
    pickWindow,
    listWindowsInstead,
    cancelWindowPick,
    onRecordCancel,
    onRecordFailed,
    selectedZoom,
    addZoomAt,
    applyZoomEdit,
    deleteSelectedZoom,
    selZoomFocus,
    applyZoomFocus,
    applyZoomStyle,
    focusDrag,
    onFocusDown,
    onFocusMove,
    onFocusUp,
    onFocusCancel,
    toggleSkim,
    applyCrop,
    centeredCrop,
    zoomStrength,
    setZoomStrength,
    planZoomAuto,
    selectedSpeed,
    addSpeedAtPlayhead,
    applySpeedEdit,
    deleteSelectedSpeed,
    selectedCut,
    addCutAtPlayhead,
    applyCutEdit,
    deleteSelectedCut,
    applyFramePreset,
    BG_SWATCHES,
    chooseBackdropPicture,
    applyBackground,
    toggleClicks,
    toggleMotionBlur,
    toggleKeys,
    invalidateTlRect,
    timeFromClientX,
    onTrimDown,
    onTrimMove,
    onTrimUp,
    onTrimCancel,
    zoomDrag,
    zoomGeom,
    onZoomDown,
    snapLine,
    onZoomMove,
    onZoomUp,
    onZoomCancel,
    speedDrag,
    speedGeom,
    onSpeedDown,
    onSpeedMove,
    onSpeedUp,
    onSpeedCancel,
    cutDrag,
    cutGeom,
    onCutDown,
    onCutMove,
    onCutUp,
    onCutCancel,
    pct,
    trackWidth,
    zoomTimeline,
    tickMarks,
    annGeom,
    onAnnDown,
    onAnnMove,
    onAnnUp,
    onAnnCancel,
    annBars,
    somethingSelected,
    drawingToolActive,
    selectedStroke,
    setStrokeLook,
    penLook,
    setPenLook,
    trackStroke,
    onSaveProject,
    onSaveProjectAs,
    projectDir,
    renamingProject,
    setRenamingProject,
    requestRenameProject,
    commitProjectName,
    renameRecentProject,
    stagePhysWidth,
    stageZoom,
    setStageZoom,
    onRecover,
    clearStorage,
    onOpenProject,
  };
}

export type Editor = ReturnType<typeof createEditor>;
