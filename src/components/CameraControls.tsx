// Webcam controls shared by Home, the record HUD and Settings: the camera list, the choice
// pushed to the engine, the menu that picks a camera, and the live bubble shown while the
// user frames the shot (the same camera then records without reopening).
import { createEffect, createMemo, createSignal, onCleanup, onMount, Show, type JSX } from "solid-js";
import { invoke } from "../bridge";
import { deviceBlocked, friendlyError } from "../format";
import { t } from "../i18n";
import { Icon } from "../icons";
import { prefs } from "../prefs";
import type { CameraDevice } from "../types";
import { Menu, type MenuItem, toast } from "../ui";

/** How often the live bubble asks for a new frame (ms). */
const FRAME_POLL_MS = 66;
/** A new bubble's height and margin as fractions of the recorded area's height (the
 *  engine's CameraOverlay defaults), so the preview sits where the recording will. */
export const BUBBLE_SIZE = 0.28;
export const BUBBLE_MARGIN = 0.035;

const [cameras, setCameras] = createSignal<CameraDevice[]>([]);
let camerasGen = 0;
let camerasCache: Promise<CameraDevice[]> | null = null;
const [cameraLoadError, setCameraLoadError] = createSignal(false);
export { cameraLoadError };

/** Connected cameras (cached; `refresh` re-reads the system). */
export function loadCameras(refresh = false): Promise<CameraDevice[]> {
  if (!camerasCache || refresh) {
    const gen = ++camerasGen;
    setCameraLoadError(false);
    camerasCache = invoke<CameraDevice[]>("list_cameras")
      .then((res) => {
        if (gen === camerasGen) setCameras(res);
        return res;
      })
      .catch(() => {
        if (gen === camerasGen) {
          setCameraLoadError(true);
          setCameras([]);
        }
        return [];
      });
  }
  return camerasCache;
}

export const retryCameras = (): Promise<CameraDevice[]> => loadCameras(true);

/** A signal holding the shared camera list, refreshed on mount. */
export function createCameras() {
  onMount(() => {
    void loadCameras(true);
  });
  return cameras;
}

let cameraChoicePending: Promise<void> = Promise.resolve();

/** The camera to open: the chosen one, or while that isn't plugged in the first one (`null`),
 *  which is also what the menu shows then. */
const wantedCamera = (): string | null => {
  const id = prefs.cameraDevice();
  const known = cameras();
  return known.length > 0 && !known.some((c) => c.id === id) ? null : id;
};

/** Hand the camera preference to the engine for the next recording. */
export function pushCameraChoice(): Promise<void> {
  const p = invoke("set_capture_camera", {
    on: prefs.recordCamera(),
    device: wantedCamera(),
  })
    .then(() => undefined)
    .catch(() => undefined);
  cameraChoicePending = p;
  return p;
}

/** Resolves once the latest camera preference update has landed in the engine. */
export function waitForCameraChoice(): Promise<void> {
  return cameraChoicePending;
}

/** The chosen camera's name, or a generic one. */
export function cameraName(cameras: CameraDevice[]): string {
  const id = prefs.cameraDevice();
  return (cameras.find((c) => c.id === id) ?? cameras[0])?.name ?? t("Camera");
}

/** Menu entries: camera off, then each camera. */
export function cameraMenuItems(cameras: CameraDevice[]): MenuItem[] {
  const pick = (on: boolean, id: string | null) => {
    prefs.recordCamera.set(on);
    if (on) prefs.cameraDevice.set(id);
    pushCameraChoice();
  };
  const current = prefs.cameraDevice();
  const knownCurrent = cameras.some((c) => c.id === current);
  const items: MenuItem[] = [
    { heading: t("Camera") },
    { label: t("Off"), icon: "cameraOff", checked: !prefs.recordCamera(), onSelect: () => pick(false, null) },
  ];
  if (cameras.length === 0) {
    items.push({ label: t("No camera found"), icon: "camera", disabled: true, onSelect: () => undefined });
  }
  cameras.forEach((c, i) => {
    const chosen = prefs.recordCamera() && (current === c.id || (!knownCurrent && i === 0));
    items.push({ label: c.name, icon: "camera", checked: chosen, onSelect: () => pick(true, c.id) });
  });
  return items;
}

/** Max wait for the first non-empty preview frame before treating the camera as unavailable. */
const CAMERA_FIRST_FRAME_TIMEOUT_MS = 4000;

/**
 * Keep the chosen camera open while `on()` is true and poll its latest frame. Returns the
 * frame as an object URL (`null` until the camera sends one) and whether it's starting.
 */
export function useCameraPreview(on: () => boolean) {
  const [url, setUrl] = createSignal<string | null>(null);
  const [starting, setStarting] = createSignal(false);
  const [attempt, setAttempt] = createSignal(0);
  let timer: number | undefined;
  let startTimer: number | undefined;
  let gen = 0;
  let polling = false;
  const show = (next: string | null) => {
    const prev = url();
    setUrl(next);
    if (prev) URL.revokeObjectURL(prev);
  };
  const clearPoll = () => {
    if (timer !== undefined) window.clearTimeout(timer);
    timer = undefined;
  };
  const schedule = (g: number) => {
    clearPoll();
    if (g !== gen || !polling || document.hidden) return;
    timer = window.setTimeout(() => void poll(g), FRAME_POLL_MS);
  };
  const poll = async (g: number) => {
    timer = undefined;
    if (g !== gen || !polling || document.hidden) return;
    try {
      const bytes = await invoke<ArrayBuffer>("camera_preview_frame");
      if (g !== gen) return;
      if (bytes.byteLength > 0) {
        if (startTimer !== undefined) window.clearTimeout(startTimer);
        show(URL.createObjectURL(new Blob([bytes], { type: "image/jpeg" })));
        setStarting(false);
      }
    } catch {
      /* no frame yet */
    } finally {
      schedule(g);
    }
  };
  const onVisibility = () => {
    if (document.hidden) clearPoll();
    else if (polling) schedule(gen);
  };
  document.addEventListener("visibilitychange", onVisibility);
  // Only another camera is a reason to open one again, not a list that was read afresh.
  const device = createMemo(wantedCamera);
  createEffect(() => {
    const active = on();
    const choice = { on: prefs.recordCamera(), device: device() };
    void attempt();
    const g = ++gen;
    polling = false;
    clearPoll();
    if (startTimer !== undefined) window.clearTimeout(startTimer);
    startTimer = undefined;
    if (!active) {
      setStarting(false);
      show(null);
      void invoke("set_camera_preview", { on: false }).catch(() => undefined);
      return;
    }
    setStarting(true);
    // The choice goes first, so a device just picked is the one that opens.
    void invoke("set_capture_camera", choice)
      .then(() => invoke("set_camera_preview", { on: true }))
      .then(() => {
        if (g !== gen) return;
        polling = true;
        schedule(g);
        startTimer = window.setTimeout(() => {
          if (g === gen && !url()) {
            polling = false;
            clearPoll();
            setStarting(false);
            void invoke("set_camera_preview", { on: false }).catch(() => undefined);
          }
        }, CAMERA_FIRST_FRAME_TIMEOUT_MS);
      })
      .catch((e) => {
        if (g !== gen) return;
        setStarting(false);
        // The overlay says that there is no camera; Windows' privacy setting is worth naming.
        if (deviceBlocked(e)) toast(friendlyError(`camera: ${String(e)}`), "error", 9000);
      });
  });
  onCleanup(() => {
    gen++;
    polling = false;
    document.removeEventListener("visibilitychange", onVisibility);
    clearPoll();
    if (startTimer !== undefined) window.clearTimeout(startTimer);
    show(null);
    void invoke("set_camera_preview", { on: false }).catch(() => undefined);
  });
  const retry = () => setAttempt((n) => n + 1);
  return { url, starting, retry };
}

/** The live webcam bubble: the frame mirrored in a circle, or a quiet placeholder while
 *  the camera starts. Purely a preview, so it's hidden from assistive technology. */
export function CameraBubble(props: { url: string | null; starting: boolean; style?: JSX.CSSProperties }) {
  return (
    <div class="cam-bubble" classList={{ empty: !props.url }} style={props.style} aria-hidden="true">
      <Show when={props.url} fallback={<Icon name={props.starting ? "camera" : "cameraOff"} size={22} />}>
        {(u) => <img src={u()} alt="" draggable={false} />}
      </Show>
    </div>
  );
}

/** A compact button that opens the camera menu, showing whether the next take records it. */
export function CameraPicker(props: { class?: string }): JSX.Element {
  const cameras = createCameras();
  return (
    <Menu
      items={() => cameraMenuItems(cameras())}
      trigger={(m) => (
        <button
          type="button"
          class={`audio-picker ${props.class ?? ""}`}
          classList={{ on: m.open, off: !prefs.recordCamera() }}
          ref={m.ref}
          data-tip={prefs.recordCamera() ? cameraName(cameras()) : t("Add your webcam as a bubble over the recording")}
          onClick={() => {
            if (!m.open) void loadCameras(true);
            m.toggle();
          }}
        >
          <Icon name={prefs.recordCamera() ? "camera" : "cameraOff"} size={14} />
          <span>{prefs.recordCamera() ? t("Camera") : t("No camera")}</span>
          <Icon name="chevronDown" size={12} />
        </button>
      )}
    />
  );
}
