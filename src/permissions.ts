// macOS permissions: what Vuoom may do, and the steps to get there. Shared by the setup
// card on Home and by Record, which sends the user through the same steps instead of
// failing. Windows asks for nothing, so everything here is a no-op there.
//
// Vuoom asks for two switches: Screen Recording (any take) and Accessibility (auto zoom
// and the hotkeys; it covers Input Monitoring too). Asking repairs a switch that is on in
// System Settings but belongs to an older build, and the engine reports the moment a
// switch is turned on (`permissions-changed`), so the card never needs a manual refresh.
import { createSignal } from "solid-js";
import { ask, invoke, listen, relaunch } from "./bridge";
import { t } from "./i18n";
import { isMac } from "./platform";
import { prefs } from "./prefs";
import { toast } from "./ui";

export interface Permissions {
  screen: boolean;
  /** On in System Settings, but this run started without it: a restart finishes it. */
  screen_needs_restart: boolean;
  accessibility: boolean;
  input: boolean;
}

export type PermKind = "screen" | "accessibility";
/** `off`: not asked yet. `waiting`: System Settings is open, the switch is still off.
 *  `restart`: switched on, needs a restart (Screen Recording only). `on`: working. */
export type PermState = "off" | "waiting" | "restart" | "on";

const [perms, setPerms] = createSignal<Permissions | null>(null);
const [checkFailed, setCheckFailed] = createSignal(false);
const [asked, setAsked] = createSignal<Record<PermKind, boolean>>({ screen: false, accessibility: false });
const [opening, setOpening] = createSignal<PermKind | null>(null);
const [askFailed, setAskFailed] = createSignal<PermKind | null>(null);

export { perms, checkFailed, opening, askFailed };

const ready = (p: Permissions) => p.screen && p.accessibility;

/** Where one permission stands. */
export function permState(kind: PermKind): PermState {
  const p = perms();
  if (!p) return "off";
  if (kind === "screen") {
    if (p.screen) return "on";
    if (p.screen_needs_restart) return "restart";
  } else if (p.accessibility) {
    return "on";
  }
  return asked()[kind] ? "waiting" : "off";
}

/** True once both switches work in this run. */
export const permsReady = () => {
  const p = perms();
  return p !== null && ready(p);
};

let inFlight: Promise<Permissions | null> | null = null;
/** A switch changed while an answer was on its way: that answer may be out of date. */
let askAgain = false;
let listening = false;

/** Ask the engine what Vuoom may do now. Calls made while one is running share its answer. */
export function checkPermissions(): Promise<Permissions | null> {
  if (!isMac) return Promise.resolve(null);
  if (!listening) {
    // The engine watches System Settings after a request and says when a switch is turned
    // on. Subscribed on first use: at import time the bridge isn't ready yet.
    listening = true;
    void listen("permissions-changed", () => {
      askAgain = inFlight !== null;
      void checkPermissions();
    });
  }
  inFlight ??= invoke<Permissions>("permissions")
    .then((next) => {
      const before = perms();
      setPerms(next);
      setCheckFailed(false);
      if (ready(next)) {
        if (before && !ready(before)) toast(t("All set. Vuoom can record and zoom now."), "success", 5000);
        if (!prefs.macPermsGranted()) prefs.macPermsGranted.set(true);
      }
      return next;
    })
    .catch(() => {
      setCheckFailed(true);
      return null;
    })
    .finally(() => {
      inFlight = null;
      if (!askAgain) return;
      askAgain = false;
      void checkPermissions();
    });
  return inFlight;
}

/** Start one permission's steps: clear a stale switch, show macOS's prompt, open the pane. */
export async function requestPermission(kind: PermKind): Promise<void> {
  if (opening()) return;
  setOpening(kind);
  setAskFailed(null);
  try {
    await invoke("request_permission", { kind });
    setAsked((a) => ({ ...a, [kind]: true }));
  } catch {
    setAskFailed(kind);
  } finally {
    setOpening(null);
    void checkPermissions();
  }
}

/** Restart Vuoom so a Screen Recording switch that is already on takes effect. */
export async function restartForPermissions(): Promise<void> {
  await relaunch();
}

/**
 * Whether a recording may start. When Screen Recording is missing this takes the user
 * through getting it (or the restart that finishes it) and answers `false`.
 */
export async function ensureScreenAccess(): Promise<boolean> {
  if (!isMac) return true;
  const p = await checkPermissions();
  // Couldn't tell: let the engine try, its own error is clear enough.
  if (!p || p.screen) return true;
  if (p.screen_needs_restart) {
    const go = await ask(t("Screen Recording is switched on. macOS applies it the next time Vuoom starts."), {
      title: t("Restart Vuoom to finish?"),
      kind: "info",
      okLabel: t("Restart Vuoom"),
      cancelLabel: t("Later"),
    });
    if (go) await restartForPermissions();
    return false;
  }
  await requestPermission("screen");
  if (askFailed() === "screen") {
    toast(t("Couldn't open System Settings. Open it yourself, then Privacy & Security > Screen Recording."), "error", 9000);
    return false;
  }
  toast(t("Switch Vuoom on under Screen Recording in System Settings. Vuoom notices by itself."), "info", 9000);
  return false;
}
