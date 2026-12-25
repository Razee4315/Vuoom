// Backend bridge. The app code imports invoke/listen/dialog helpers from here instead of
// from the Tauri packages directly; the bridge dispatches to the real Tauri runtime when
// present and to the browser mock otherwise. This keeps every screen developable, testable
// and screenshot-able in a plain browser without the native backend.
//
// The mock itself (mock/) is not imported here: index.tsx loads it on demand and hands it
// over with `installMock`, so the packaged app never downloads or parses it.

import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen as tauriListen } from "@tauri-apps/api/event";
import { save as tauriSave, open as tauriOpen, ask as tauriAsk, message as tauriMessage } from "@tauri-apps/plugin-dialog";
import { check as tauriCheck, type Update } from "@tauri-apps/plugin-updater";
import { relaunch as tauriRelaunch } from "@tauri-apps/plugin-process";
import { openUrl as tauriOpenUrl, revealItemInDir as tauriReveal } from "@tauri-apps/plugin-opener";

export type { Update };

/** The Microsoft Store edition: the Store installs its updates, Vuoom doesn't look for any. */
export const storeBuild = __STORE_BUILD__;

export const isMock =
  new URLSearchParams(window.location.search).has("mock") || !("__TAURI_INTERNALS__" in window);

export interface SaveOptions {
  defaultPath?: string;
  filters?: { name: string; extensions: string[] }[];
}
export interface OpenOptions {
  directory?: boolean;
  title?: string;
  multiple?: boolean;
  filters?: { name: string; extensions: string[] }[];
}

/** What the browser mock provides in place of the Tauri runtime (see mock/backend.ts). */
export interface MockBackend {
  handle(cmd: string, args: Record<string, unknown>): unknown;
  listen(event: string, cb: (payload: unknown) => void): () => void;
  save(opts?: SaveOptions): string;
  open(opts?: OpenOptions): string;
}

let mock: MockBackend | null = null;
/** Hand the bridge its mock backend. Called once, before the app renders (index.tsx). */
export function installMock(backend: MockBackend): void {
  mock = backend;
}
function theMock(): MockBackend {
  if (!mock) throw new Error("the mock backend was used before it was installed");
  return mock;
}

export function invoke<T = unknown>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!isMock) return tauriInvoke<T>(cmd, args);
  // Clone like real IPC would: the mock keeps and mutates its own objects, and handing
  // those references to the UI would defeat Solid's reference-based list diffing.
  return Promise.resolve()
    .then(() => theMock().handle(cmd, args ?? {}))
    .then((r) => structuredClone(r) as T);
}

export function listen<T>(event: string, cb: (payload: T) => void): Promise<() => void> {
  if (!isMock) return tauriListen<T>(event, (ev) => cb(ev.payload));
  return Promise.resolve(theMock().listen(event, cb as (payload: unknown) => void));
}

// Dialogs resolve instantly in mock mode so automated flows stay deterministic.
export function save(opts?: SaveOptions): Promise<string | null> {
  if (!isMock) return tauriSave(opts) as Promise<string | null>;
  return Promise.resolve(theMock().save(opts));
}
export function open(opts?: OpenOptions): Promise<string | null> {
  if (!isMock) return tauriOpen(opts) as Promise<string | null>;
  return Promise.resolve(theMock().open(opts));
}
export function ask(
  message: string,
  options?: { title?: string; kind?: "info" | "warning"; okLabel?: string; cancelLabel?: string },
): Promise<boolean> {
  if (!isMock) return tauriAsk(message, options);
  return Promise.resolve(true);
}
/** Save, don't save, or stay: the question before unsaved edits would go. The mock saves. */
export async function askToSave(
  text: string,
  labels: { title: string; save: string; discard: string; cancel: string },
): Promise<"save" | "discard" | "cancel"> {
  if (isMock) return "save";
  const answer = await tauriMessage(text, {
    title: labels.title,
    kind: "warning",
    buttons: { yes: labels.save, no: labels.discard, cancel: labels.cancel },
  });
  // Custom buttons answer with their label, the plain ones with their name.
  if (answer === labels.save || answer === "Yes") return "save";
  return answer === labels.discard || answer === "No" ? "discard" : "cancel";
}
export function check(): Promise<Update | null> {
  if (__STORE_BUILD__) return Promise.resolve(null);
  if (!isMock) return tauriCheck();
  // `&update=1` offers a fake release (its install "succeeds" and the mock relaunch does
  // nothing); `&update=fail` offers one whose download fails; `&update=slow` takes three
  // seconds, to do something else meanwhile. Without it: up to date.
  const want = new URLSearchParams(window.location.search).get("update");
  if (want === null) return Promise.resolve(null);
  const fake = {
    version: "9.9.9",
    body: "A mock release.",
    download: async (cb?: (ev: { event: string; data: Record<string, number> }) => void) => {
      cb?.({ event: "Started", data: { contentLength: 100 } });
      await new Promise((r) => setTimeout(r, want === "slow" ? 3000 : 300));
      if (want === "fail") throw new Error("mock: download failed");
      cb?.({ event: "Progress", data: { chunkLength: 100 } });
      cb?.({ event: "Finished", data: {} });
    },
    install: async () => undefined,
  };
  return Promise.resolve(fake as unknown as Update);
}
/** Say this run is ending on purpose. An update's installer and a relaunch both end the
 *  process without the normal exit, and the next launch would take that for a crash. */
export async function markCleanExit(): Promise<void> {
  if (isMock) return;
  await tauriInvoke("mark_clean_exit").catch(() => undefined);
}
export async function relaunch(): Promise<void> {
  if (isMock) return;
  await markCleanExit();
  return tauriRelaunch();
}
export function openUrl(url: string): Promise<void> {
  if (!isMock) return tauriOpenUrl(url);
  window.open(url, "_blank", "noopener");
  return Promise.resolve();
}
export function revealItemInDir(path: string): Promise<void> {
  if (!isMock) return tauriReveal(path);
  return Promise.resolve();
}
