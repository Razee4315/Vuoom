// Lightweight navigation request into Inspector's Video pages so callers like
// CommandPalette can open a page without statically importing the lazy Inspector chunk.
import { createSignal } from "solid-js";

export type InspectorPage =
  | "frame"
  | "crop"
  | "zoom"
  | "pacing"
  | "audio"
  | "captions"
  | "pointer"
  | "overlays"
  | "camera"
  | "info";

const [pendingInspectorPage, setPendingInspectorPage] = createSignal<InspectorPage | null>(null);

export { pendingInspectorPage };

export function requestInspectorPage(page: InspectorPage): void {
  setPendingInspectorPage(page);
}

export function clearInspectorPage(): void {
  setPendingInspectorPage(null);
}
