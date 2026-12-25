// Right-click menus for the stage and the timeline. Each builder selects what was
// clicked (so the menu always acts on what you see highlighted) and returns its items.
import type { Editor } from "../editor/createEditor";
import { t } from "../i18n";
import { TOOLS } from "../shortcuts";
import type { Kind } from "../types";
import { type MenuItem, openContextMenu } from "../ui";

const selectionTitle = (ed: Editor) =>
  ed.selCount() > 1 ? t("{count} selected", { count: ed.selCount() }) : ed.inspTitle();

/** What can be done to the selection. For several at once: only what works on all of them. */
function annotationItems(ed: Editor): MenuItem[] {
  const several = ed.selCount() > 1;
  const stacking: MenuItem[] = [
    { separator: true },
    { label: t("Bring forward"), icon: "bringForward", kbd: "Ctrl+]", onSelect: () => void ed.reorderSelected("forward") },
    { label: t("Send backward"), icon: "sendBackward", kbd: "Ctrl+[", onSelect: () => void ed.reorderSelected("backward") },
    { label: t("Bring to front"), onSelect: () => void ed.reorderSelected("front") },
    { label: t("Send to back"), onSelect: () => void ed.reorderSelected("back") },
  ];
  return [
    { label: t("Duplicate"), icon: "duplicate", kbd: "Ctrl+D", onSelect: () => void ed.duplicateSelected() },
    { label: t("Copy"), icon: "copy", kbd: "Ctrl+C", onSelect: () => void ed.copySelected() },
    ...(several ? [] : stacking),
    { separator: true },
    { label: t("Show from playhead"), icon: "timer", onSelect: () => {
      if (several) return ed.moveMultiToPlayhead();
      const r = ed.selectedRange();
      if (r) ed.editRange(ed.playhead(), Math.min(ed.duration(), ed.playhead() + (r.end - r.start)));
    } },
    { separator: true },
    { label: t("Delete"), icon: "trash", kbd: "Del", danger: true, onSelect: () => void ed.deleteSelection() },
  ];
}

function insertItems(ed: Editor): MenuItem[] {
  return [
    { label: t("Zoom here"), icon: "zoomIn", onSelect: () => void ed.addZoomAt() },
    { label: t("Speed up here"), icon: "speed", kbd: "X", onSelect: () => void ed.addSpeedAtPlayhead() },
    { label: t("Cut here"), icon: "cut", kbd: "C", onSelect: () => void ed.addCutAtPlayhead() },
  ];
}

/** Right-click on the stage overlay. */
export function stageMenu(ed: Editor, e: MouseEvent): void {
  if (!ed.hasClip()) return;
  const hit = ed.hitTest(ed.norm(e as PointerEvent));
  if (hit) {
    if (!ed.isSelected(hit.kind, hit.id)) {
      ed.setSelZoom(null);
      ed.setSelSpeed(null);
      ed.setSelCut(null);
      ed.clearExtra();
      ed.setSelected(hit);
    }
    openContextMenu(e, [{ heading: selectionTitle(ed) }, ...annotationItems(ed)]);
    return;
  }
  openContextMenu(e, [
    {
      label: t("Paste at playhead"),
      icon: "copy",
      kbd: "Ctrl+V",
      disabled: ed.clipboard().length === 0,
      onSelect: () => void ed.pasteClipboard(),
    },
    { separator: true },
    { heading: t("Draw") },
    ...TOOLS().filter((t) => t.id !== "select").map(
      (t): MenuItem => ({ label: t.label, kbd: t.key, onSelect: () => ed.setTool(t.id) }),
    ),
    { separator: true },
    { heading: t("At the playhead") },
    ...insertItems(ed),
  ]);
}

/** Right-click on a timeline zoom block. */
export function zoomMenu(ed: Editor, e: MouseEvent, index: number): void {
  ed.setSelected(null);
  ed.setSelSpeed(null);
  ed.setSelCut(null);
  ed.setSelZoom(index);
  const z = ed.zooms()[index];
  if (!z) return;
  openContextMenu(e, [
    { heading: t("Zoom {amount}×", { amount: z.amount.toFixed(1) }) },
    ...[1.5, 1.8, 2, 2.5, 3].map(
      (a): MenuItem => ({
        label: `${a}×`,
        checked: Math.abs(z.amount - a) < 0.05,
        onSelect: () => void ed.applyZoomEdit(index, z.start, z.end, a),
      }),
    ),
    { separator: true },
    { label: t("Follow pointer"), checked: typeof z.mode !== "object", onSelect: () => void ed.applyZoomFocus(null) },
    {
      label: t("Fixed point"),
      checked: typeof z.mode === "object",
      onSelect: () => void ed.applyZoomFocus(ed.selZoomFocus() ?? { x: 0.5, y: 0.5 }),
    },
    { separator: true },
    { label: t("Jump to start"), onSelect: () => ed.scrub(z.start) },
    { label: t("Delete zoom"), icon: "trash", kbd: "Del", danger: true, onSelect: () => void ed.deleteSelectedZoom() },
  ]);
}

/** Right-click on a timeline speed band. */
export function speedMenu(ed: Editor, e: MouseEvent, index: number): void {
  ed.setSelected(null);
  ed.setSelZoom(null);
  ed.setSelCut(null);
  ed.setSelSpeed(index);
  const r = ed.speed()[index];
  if (!r) return;
  openContextMenu(e, [
    { heading: t("Speed {factor}×", { factor: r.factor }) },
    ...[1.5, 2, 3, 4, 6, 8].map(
      (f): MenuItem => ({
        label: `${f}×`,
        checked: r.factor === f,
        onSelect: () => void ed.applySpeedEdit(index, r.start, r.end, f),
      }),
    ),
    { separator: true },
    { label: t("Delete speed-up"), icon: "trash", kbd: "Del", danger: true, onSelect: () => void ed.deleteSelectedSpeed() },
  ]);
}

/** Right-click on a timeline cut band. */
export function cutMenu(ed: Editor, e: MouseEvent, index: number): void {
  ed.setSelected(null);
  ed.setSelZoom(null);
  ed.setSelSpeed(null);
  ed.setSelCut(index);
  openContextMenu(e, [
    { heading: t("Cut") },
    { label: t("Restore this section"), icon: "reset", kbd: "Del", onSelect: () => void ed.deleteSelectedCut() },
  ]);
}

/** Right-click on an annotation's timeline bar. */
export function annBarMenu(ed: Editor, e: MouseEvent, kind: Kind, id: number): void {
  if (!ed.isSelected(kind, id)) {
    ed.setSelZoom(null);
    ed.setSelSpeed(null);
    ed.setSelCut(null);
    ed.clearExtra();
    ed.setSelected({ kind, id });
  }
  openContextMenu(e, [{ heading: selectionTitle(ed) }, ...annotationItems(ed)]);
}

/** Right-click on a caption cue bar. */
export function captionMenu(ed: Editor, e: MouseEvent, id: number): void {
  ed.selectCaption(id);
  const c = ed.captions.list().find((x) => x.id === id);
  if (!c) return;
  openContextMenu(e, [
    { heading: c.text.trim() || t("Empty caption") },
    { label: t("Jump to start"), onSelect: () => ed.scrub(c.range.start + 0.01) },
    { separator: true },
    { label: t("Delete caption"), icon: "trash", kbd: "Del", danger: true, onSelect: () => void ed.deleteSelectedCaption() },
  ]);
}

/** Right-click on empty timeline space: seek there, then offer inserts. */
export function timelineMenu(ed: Editor, e: MouseEvent): void {
  if (!ed.hasClip()) return;
  ed.scrub(ed.timeFromClientX(e.clientX));
  openContextMenu(e, [
    { heading: t("At this moment") },
    ...insertItems(ed),
    { separator: true },
    { label: t("Set trim start here"), onSelect: () => void setTrim(ed, "start") },
    { label: t("Set trim end here"), onSelect: () => void setTrim(ed, "end") },
    { label: t("Clear trim"), disabled: !ed.trim(), onSelect: () => void clearTrim(ed) },
  ]);
}

async function setTrim(ed: Editor, which: "start" | "end") {
  const t = ed.playhead();
  const start = which === "start" ? Math.min(t, ed.tEnd() - 0.2) : ed.tStart();
  const end = which === "end" ? Math.max(t, ed.tStart() + 0.2) : ed.tEnd();
  await ed.commitTrim(start, end);
}

async function clearTrim(ed: Editor) {
  await ed.commitTrim(0, ed.duration());
}
