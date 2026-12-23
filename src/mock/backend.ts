// The mock backend: every engine command, event and dialog the app uses, answered in the
// browser by mock/engine.ts. Loaded only in mock mode (see mock/install.ts), never by the
// packaged app.
import type { MockBackend, OpenOptions, SaveOptions } from "../bridge";
import type {
  AnnotationSet,
  AudioDevices,
  AudioKind,
  CameraOverlay,
  CaptionStyle,
  ClickStyle,
  CursorStyle,
  SpeedRegion,
  Trim,
  ZoomSeg,
  ZoomStyle,
} from "../types";
import { mockLevel, mockTrackWav } from "./audio";
import { MOCK_CAMERAS, mockCameraJpeg } from "./camera";
import { mockEngine, mockPointerPicture, paintDesktop } from "./engine";

const params = new URLSearchParams(window.location.search);

const DEMO_DIR = "C:\\Users\\demo\\Videos\\Demo Take.vuoom";
const VIDEOS = "C:\\Users\\demo\\Videos";

function listen(event: string, cb: (payload: unknown) => void): () => void {
  if (event === "captions-progress") {
    return mockEngine.onCaptionsProgress(cb as Parameters<typeof mockEngine.onCaptionsProgress>[0]);
  }
  if (event === "export-progress") {
    return mockEngine.onProgress(cb as (p: { done: number; total: number }) => void);
  }
  if (event === "stop-hotkey") {
    // No global hotkeys in a browser: wire Ctrl+Shift+X so the stop path stays testable.
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey && e.shiftKey && e.code === "KeyX") cb(undefined);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }
  return () => undefined;
}

// Dialogs resolve instantly in mock mode so automated flows stay deterministic.
function save(opts?: SaveOptions): string {
  const wanted = opts?.defaultPath ?? "untitled.gif";
  // The app passes a full path once it knows the save folder: keep it as it is.
  return /[\\/]/.test(wanted) ? wanted : `${VIDEOS}\\${wanted}`;
}
function open(opts?: OpenOptions): string {
  // A file pick (with filters) gets a demo picture; a folder pick the demo project.
  if (/pointer|指针/.test(opts?.title ?? "")) return "C:\\Users\\demo\\Pictures\\Gold star.png";
  return opts?.filters ? "C:\\Users\\demo\\Pictures\\Mountains at dawn.jpg" : DEMO_DIR;
}

function handleMock(cmd: string, a: Record<string, unknown>): unknown {
  const m = mockEngine;
  switch (cmd) {
    case "preview_port":
      return { port: 0, token: "mock" };
    case "engine_health":
      return { gpu: true };
    case "diagnostics":
      return [
        "Vuoom 2.0.1 (mock)",
        "Windows 11 (10.0.26100.4061), x86_64",
        "GPU: Mock GPU (Dx12, DiscreteGpu, driver 1.0)",
        "Display 1: 1920x1080, primary",
        "Recovery storage: 412 MB in 2 takes",
        "",
        "Last 200 log lines (vuoom.log.2026-09-27):",
        "INFO vuoom_lib: Vuoom starting version=2.0.1",
      ].join("\n");
    case "log_folder":
      return "%LOCALAPPDATA%\\dev.vuoom.desktop\\logs";
    case "last_run_cut_short":
      return params.has("cutshort");
    case "mark_clean_exit":
      return null;
    case "get_pref":
      return localStorage.getItem(`vuoom-mock-pref-${a.key as string}`);
    case "set_pref":
      localStorage.setItem(`vuoom-mock-pref-${a.key as string}`, a.value as string);
      return null;
    case "check_recovery":
      return m.hasClip ? null : 8.4;
    case "take_at_risk":
      return params.has("atrisk") ? 754 : null;
    case "recovery_storage":
      return { bytes: 412_589_056, sessions: 2 };
    case "clear_recovery_storage":
      return 412_589_056;
    case "recover_session":
    case "load_sample":
      return m.recoverSession();
    case "open_project_bundle":
      return m.openProject();
    case "save_project_bundle":
      return null;
    case "set_project_name":
      return m.setProjectName(String(a.name ?? ""));
    case "rename_project_bundle": {
      const trimmed = String(a.name ?? "").trim();
      return trimmed.length > 0 ? trimmed : null;
    }
    case "seek":
      m.seek(a.t as number);
      return m.maskView(!!a.uncropped);
    case "clip_state":
      return m.clipState();
    case "list_annotations":
      // Deep clone: Solid signals skip same-reference updates, and the mock mutates
      // its arrays in place (the real backend always serializes fresh objects).
      return structuredClone(m.anns) as AnnotationSet;
    case "add_text":
      return m.addText(a as unknown as { text: string; x: number; y: number; t: number });
    case "add_arrow":
      return m.addArrow(a as unknown as { fx: number; fy: number; tx: number; ty: number; t: number });
    case "set_append_take":
      return null;
    case "add_step":
      return m.addStep(a as unknown as { x: number; y: number; t: number });
    case "set_mask_pixelate": {
      const box = m.anns.highlights.find((h) => h.id === (a.id as number));
      if (box) box.pixelate = a.pixelate as boolean;
      return null;
    }
    case "add_stroke":
      return m.addStroke(a as unknown as Parameters<typeof m.addStroke>[0]);
    case "add_box":
      return m.addBox({ ...(a as unknown as { x: number; y: number; w: number; h: number; t: number }) });
    case "add_ellipse":
      return m.addBox({
        ...(a as unknown as { x: number; y: number; w: number; h: number; t: number }),
        ellipse: true,
      });
    case "add_highlighter":
      return m.addBox({
        ...(a as unknown as { x: number; y: number; w: number; h: number; t: number }),
        highlight: true,
      });
    case "add_spotlight":
      return m.addBox({
        ...(a as unknown as { x: number; y: number; w: number; h: number; t: number }),
        spotlight: true,
      });
    case "add_mask":
      return m.addBox({
        ...(a as unknown as { x: number; y: number; w: number; h: number; t: number }),
        mask: true,
      });
    case "set_crop":
      m.setCrop(
        a.x !== undefined
          ? { x: a.x as number, y: a.y as number, w: a.w as number, h: a.h as number }
          : null,
      );
      return m.clipState();
    case "plan_zoom_auto":
      return m.planZoomAuto(a.amount as number);
    case "list_displays":
      // `&onedisplay` skips the display picker (screenshots of the region HUD).
      if (params.has("onedisplay"))
        return [{ name: "\\.DISPLAY1", index: 1, x: 0, y: 0, w: 1920, h: 1080, primary: true }];
      return [
        { name: "\\.DISPLAY1", index: 1, x: 0, y: 0, w: 1920, h: 1080, primary: true },
        { name: "\\.DISPLAY2", index: 2, x: 1920, y: 0, w: 2560, h: 1440, primary: false },
      ];
    case "list_windows":
      return [
        { hwnd: 1001, title: "Demo Editor - Visual Studio Code", x: 60, y: 60, w: 1280, h: 800 },
        { hwnd: 1002, title: "Vuoom Docs - Google Chrome", x: 420, y: 140, w: 1440, h: 900 },
        { hwnd: 1003, title: "Terminal - pwsh", x: 2100, y: 200, w: 1100, h: 700 },
      ];
    case "update_text":
      return mockUpdateText(m, a);
    case "update_box":
      m.updateBox(a.id as number, {
        x: a.x as number,
        y: a.y as number,
        w: a.w as number,
        h: a.h as number,
      });
      return null;
    case "update_arrow":
      m.updateArrow(a.id as number, a.fx as number, a.fy as number, a.tx as number, a.ty as number);
      return null;
    case "update_stroke":
      m.updateStroke(a.id as number, a.points as [number, number][]);
      return null;
    case "set_annotation_color":
      m.setAnnColor(a.id as number, a.r as number, a.g as number, a.b as number);
      return null;
    case "set_annotation_opacity":
      m.setAnnOpacity(a.id as number, a.a as number);
      return null;
    case "set_annotation_style":
      m.setAnnStyle(a.id as number, {
        thickness: a.thickness as number | undefined,
        filled: a.filled as boolean | undefined,
        radius: a.radius as number | undefined,
        curve: a.curve as number | undefined,
      });
      return null;
    case "set_highlight_shape":
      m.setHighlightShape(a.id as number, a.ellipse as boolean);
      return null;
    case "set_arrow_style":
      m.setArrowStyle(a.id as number, a.style as "arrow" | "line" | "double");
      return null;
    case "update_annotation_range":
      m.updateAnnRange(a.id as number, a.start as number, a.end as number);
      return null;
    case "thumbnails": {
      const n = (a.count as number) || 1;
      const c = document.createElement("canvas");
      c.width = 160;
      c.height = 90;
      const ctx = c.getContext("2d")!;
      return Array.from({ length: n }, (_, k) => {
        paintDesktop(ctx, 160, 90, ((k + 0.5) / n) * (m.duration || 1));
        return c.toDataURL("image/jpeg", 0.7);
      });
    }
    case "persist_edits":
    case "forget_edits":
      return null;
    case "set_annotation_fades":
      m.setAnnFades(a.id as number, a.fadeIn as number, a.fadeOut as number);
      return null;
    case "paste_annotations":
      return m.pasteAnns(a.items as unknown as Parameters<typeof m.pasteAnns>[0], a.at as number);
    case "reorder_annotation":
      m.reorderAnn(a.id as number, a.dir as "forward" | "backward" | "front" | "back");
      return null;
    case "delete_annotation":
      m.deleteAnn(a.id as number, a.tag as string | undefined);
      return null;
    case "undo":
      return m.undo();
    case "redo":
      return m.redo();
    case "add_zoom":
      return m.addZoom(a.t as number) as ZoomSeg[];
    case "add_zoom_aimed":
      return m.addZoomAimed(a.t as number, a.x as number, a.y as number, a.amount as number);
    case "update_zoom":
      return m.updateZoom(a.index as number, a.start as number, a.end as number, a.amount as number);
    case "set_zoom_focus":
      return m.setZoomFocus(
        a.index as number,
        a.x !== undefined ? { x: a.x as number, y: a.y as number } : undefined,
      );
    case "set_zoom_style":
      return m.setZoomStyle(a.index as number, a.style as ZoomStyle);
    case "delete_zoom":
      return m.deleteZoom(a.index as number);
    case "clear_zooms":
      return m.clearZooms();
    case "set_capture_cursor":
      m.captureShow = a.show as boolean;
      m.captureSmooth = (a.smooth as boolean | undefined) ?? false;
      return null;
    case "set_cursor_style":
      m.setCursorStyle(a.style as CursorStyle | null);
      return null;
    case "pointer_picture": {
      // Any path "reads" as the demo star, except one named like a file that isn't a picture.
      if (/\.(txt|pdf)$/i.test(a.path as string)) throw new Error("That file isn't a picture Vuoom can read.");
      const pic = mockPointerPicture();
      return { width: pic.width, height: pic.height, preview: pic.toDataURL("image/png") };
    }
    case "set_click_style":
      m.setClickStyle(a.style as ClickStyle);
      return null;
    case "set_capture_fps":
    case "set_live_preview":
    case "set_hotkeys":
    case "open_folder":
      return null;
    case "default_save_dir":
      return `${VIDEOS}\\Vuoom`;
    case "next_save_path":
      return `${a.dir as string}\\${a.name as string}.${a.ext as string}`;
    case "list_audio_devices":
      return {
        inputs: [
          { id: "mock-mic-1", name: "Microphone (USB Audio)", is_default: true },
          { id: "mock-mic-2", name: "Headset Microphone", is_default: false },
        ],
        has_output: true,
      } satisfies AudioDevices;
    case "set_capture_audio":
      m.audioChoice = { mic: a.mic as boolean, system: a.system as boolean };
      return null;
    case "set_mic_check":
      m.micCheck = a.on as boolean;
      return null;
    case "list_cameras":
      return MOCK_CAMERAS;
    case "set_capture_camera":
      m.cameraChoice = { on: a.on as boolean, device: (a.device as string | null) ?? null };
      return null;
    case "set_camera_preview":
      m.cameraPreview = a.on as boolean;
      // A real camera takes a moment to open.
      return new Promise((done) => setTimeout(() => done(null), a.on ? 600 : 0));
    case "camera_preview_frame":
      return m.cameraPreview ? mockCameraJpeg() : new ArrayBuffer(0);
    case "captions_status":
      return m.captionsStatus();
    case "generate_captions":
      return m.generateCaptions();
    case "cancel_captions":
      m.cancelCaptions();
      return null;
    case "add_caption":
      return m.addCaption(a.t as number, a.text as string);
    case "set_caption_text":
      m.setCaptionText(a.id as number, a.text as string);
      return null;
    case "set_caption_range":
      m.setCaptionRange(a.id as number, a.start as number, a.end as number);
      return null;
    case "delete_caption":
      m.deleteCaption(a.id as number);
      return null;
    case "clear_captions":
      m.clearCaptions();
      return null;
    case "set_caption_style":
      m.setCaptionStyle(a.style as CaptionStyle);
      return null;
    case "export_srt":
      return null;
    case "set_camera_overlay":
      m.setCameraOverlay(a.overlay as CameraOverlay);
      return null;
    case "audio_levels":
      return {
        mic: m.live ? (m.audioChoice.mic ? mockLevel("mic") : 0) : m.micCheck ? mockLevel("mic") : 0,
        system: m.live && m.audioChoice.system ? mockLevel("system") : 0,
      };
    case "audio_track": {
      const track = m.audio.find((t) => t.kind === a.kind);
      const wav = mockTrackWav(track, a.kind as AudioKind, m.duration || 1);
      // Clean-up takes the engine a moment; the mock pauses so its progress note shows.
      const busy = track?.denoise || track?.level ? 700 : 0;
      return new Promise((done) => setTimeout(() => done(wav), busy));
    }
    case "set_audio_track":
      m.setAudioTrack(a.kind as AudioKind, a.gain as number, a.muted as boolean);
      return null;
    case "set_audio_cleanup":
      m.setAudioCleanup(a.kind as AudioKind, a.denoise as boolean, a.level as boolean);
      return null;
    case "set_zoom_amount":
      m.zoomAmount = a.amount as number;
      return null;
    case "add_speed":
      return m.addSpeed(a.start as number, a.end as number, a.factor as number) as SpeedRegion[];
    case "update_speed":
      return m.updateSpeed(a.index as number, a.start as number, a.end as number, a.factor as number);
    case "delete_speed":
      return m.deleteSpeed(a.index as number);
    case "auto_speed":
      return m.autoSpeed(a.factor as number) as SpeedRegion[];
    case "clear_speed":
      m.clearSpeed();
      return null;
    case "add_cut":
      return m.addCut(a.start as number, a.end as number) as Trim[];
    case "update_cut":
      return m.updateCut(a.index as number, a.start as number, a.end as number);
    case "delete_cut":
      return m.deleteCut(a.index as number);
    case "set_trim":
      m.setTrim(a.start as number, a.end as number);
      return null;
    case "set_take_defaults":
      m.takeDefaults = a.defaults as typeof m.takeDefaults;
      return null;
    case "set_motion_blur":
      m.setMotionBlur(a.on as boolean);
      return null;
    case "set_show_clicks":
      m.showClicks = a.on as boolean;
      return null;
    case "set_show_keys":
      m.showKeys = a.on as boolean;
      return null;
    case "set_frame_preset":
      m.setFramePreset(a.preset as string);
      return null;
    case "set_background_preset":
      m.setBackgroundPreset(a.name as string);
      return null;
    case "set_frame_style":
      m.setFrameStyle(a.padding as number, a.cornerRadius as number, a.shadow as number);
      return null;
    case "set_background_image":
      m.setBackgroundImage(a.path as string);
      return null;
    case "set_background_custom":
      m.setBackgroundCustom(
        a.from as [number, number, number],
        (a.to as [number, number, number] | undefined) ?? null,
        a.angle as number,
      );
      return null;
    case "estimate_gif":
      return m.estimateGif(a.fps as number, a.width as number, a.quality as number);
    case "estimate_webp":
      return m.estimateWebp(a.fps as number, a.width as number, a.quality as number, !!a.lossless);
    case "export_gif":
    case "export_webp":
    case "export_mp4":
      return m.runExport(a.path as string, a.fps as number, a.width as number, a.quality as number);
    case "cancel_export":
      m.cancelExport();
      return null;
    case "copy_export_to_clipboard":
      return null;
    case "enter_overlay":
      return m.enterOverlay();
    case "permissions": {
      // `?noscreen` / `?noax` show the macOS setup card in the mock; `?screenrestart` shows
      // Screen Recording switched on but waiting for a restart.
      const q = new URLSearchParams(window.location.search);
      const restart = q.has("screenrestart");
      return {
        screen: !q.has("noscreen") && !restart,
        screen_needs_restart: restart,
        accessibility: !q.has("noax"),
        input: true,
      };
    }
    case "request_permission":
      return null;
    case "set_region":
      return null;
    case "show_region_border":
    case "enter_stopbar":
    case "set_panel_size":
      return null;
    case "start_recording":
      m.startRecording();
      return null;
    case "set_record_paused":
      m.setRecordPaused(a.paused as boolean);
      return null;
    case "finish_recording":
      return m.finishRecording();
    case "cancel_record_flow":
      m.live = false;
      return null;
    default:
      console.warn(`[mock] unknown command: ${cmd}`, a);
      throw new Error(`mock: unknown command ${cmd}`);
  }
}

function mockUpdateText(m: typeof mockEngine, a: Record<string, unknown>) {
  const id = a.id as number;
  const patch: Record<string, unknown> = {};
  if (a.text !== undefined) patch.text = a.text;
  if (a.x !== undefined) {
    patch.pos = [a.x as number, a.y as number];
  }
  if (a.fontSize !== undefined) patch.font_size = a.fontSize;
  if (a.bold !== undefined) patch.bold = a.bold;
  if (a.italic !== undefined) patch.italic = a.italic;
  if (a.background !== undefined) patch.background = a.background;
  if (a.font !== undefined) patch.font = a.font;
  m.updateText(id, patch);
  return null;
}

// Test hooks, for automated runs and agents driving the mock:
//  - `&slow=cmd:ms,cmd2:ms` delays those commands, to reproduce races with a slow engine
//    (e.g. `&slow=set_region:800` holds the record overlay in "Preparing…").
//  - `&fail=cmd:message,cmd2` makes those commands fail with that message (or "mock failure"),
//    to see what the interface says. `window.__vuoomMockFail` is the same map, to change later.
//  - `window.__vuoomMockLog` lists every command called, in order, for a run to assert on, and
//    `window.__vuoomMockCalls` the last few hundred with what they were called with.
const SLOW = new Map(
  (params.get("slow") ?? "")
    .split(",")
    .map((pair) => pair.split(":"))
    .filter(([cmd, ms]) => cmd && Number(ms) > 0)
    .map(([cmd, ms]) => [cmd, Number(ms)] as const),
);
const FAIL = new Map(
  (params.get("fail") ?? "")
    .split(",")
    .filter(Boolean)
    .map((pair) => {
      const at = pair.indexOf(":");
      return at < 0 ? ([pair, "mock failure"] as const) : ([pair.slice(0, at), pair.slice(at + 1)] as const);
    }),
);
(window as unknown as { __vuoomMockFail: Map<string, string> }).__vuoomMockFail = FAIL;
const CALLS: [string, Record<string, unknown>][] = [];
(window as unknown as { __vuoomMockCalls: typeof CALLS }).__vuoomMockCalls = CALLS;
const LOG: string[] = [];
(window as unknown as { __vuoomMockLog: string[] }).__vuoomMockLog = LOG;
function handleLogged(cmd: string, a: Record<string, unknown>): unknown {
  LOG.push(cmd);
  CALLS.push([cmd, a]);
  if (CALLS.length > 300) CALLS.shift();
  // The engine rejects with a plain string, not an Error.
  const run = () => {
    if (FAIL.has(cmd)) return Promise.reject(FAIL.get(cmd));
    mockEngine.tagOverride = typeof a.tag === "string" ? a.tag : undefined;
    return handleMock(cmd, a);
  };
  const ms = SLOW.get(cmd);
  return ms ? new Promise((done) => setTimeout(done, ms)).then(run) : run();
}

export const mockBackend: MockBackend = { handle: handleLogged, listen, save, open };
