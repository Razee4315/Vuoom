// Vuoom's root: creates the editor store, lays out the workspace, and mounts the dialogs.
// All state and behavior lives in editor/createEditor.ts; every piece of UI lives in
// components/ and reads the store through EditorContext.
import { createEffect, lazy, Match, onCleanup, onMount, Show, Suspense, Switch } from "solid-js";
import Home from "./components/Home";
import StatusBar from "./components/StatusBar";
import Titlebar from "./components/Titlebar";
import Welcome from "./components/Welcome";
import { lockAppInert } from "./dialog";
import { EditorContext } from "./editor/context";
import { createEditor } from "./editor/createEditor";
import { gpuFailedMsg } from "./format";
import { t } from "./i18n";
import { Icon } from "./icons";
import { layout, prefs, resetLayout } from "./prefs";
import { ContextMenuHost, IconButton, ToastHost, TooltipLayer } from "./ui";
import "./styles/tokens.css";
import "./styles/base.css";
import "./styles/shell.css";
import "./styles/home.css";
import "./styles/stage.css";
import "./styles/inspector.css";
import "./styles/timeline.css";
import "./styles/dialogs.css";
import "./styles/motion.css";
import { shortcutCode } from "./keys";
import { mod } from "./platform";

// Heavy non-home views and modal dialogs stay split out of the initial Home bundle so
// cold-start JS parse and splash-to-usable stay lean.
const CommandPalette = lazy(() => import("./components/CommandPalette"));
const Inspector = lazy(() => import("./components/Inspector"));
const Settings = lazy(() => import("./components/Settings"));
const SourcePicker = lazy(() => import("./components/SourcePicker"));
const Stage = lazy(() => import("./components/Stage"));
const Timeline = lazy(() => import("./components/Timeline"));
const ToolRail = lazy(() => import("./components/ToolRail"));
const WindowPicker = lazy(() => import("./components/WindowPicker"));
const ExportDialog = lazy(() => import("./ExportDialog"));
const RecordOverlay = lazy(() => import("./RecordOverlay"));

function Workspace() {
  return (
    <Suspense>
      <div class="workspace">
        <ToolRail />
        <div class="center">
          <Stage />
          <Timeline />
        </div>
        <Show when={layout.inspectorOpen()}>
          <Inspector />
        </Show>
      </div>
    </Suspense>
  );
}

export default function App() {
  const ed = createEditor();
  const pointingStep = () => {
    const f = ed.recordFlow();
    return f.step === "pointing" ? f : undefined;
  };
  const framingStep = () => {
    const f = ed.recordFlow();
    return f.step === "framing" ? f : undefined;
  };

  createEffect(() => {
    document.documentElement.dataset.motion = prefs.reduceMotion() ? "reduced" : "";
  });
  createEffect(() => {
    if (!ed.busy()) return;
    const unlock = lockAppInert();
    onCleanup(unlock);
  });

  // Workspace-level shortcuts: the palette, settings, and panel toggles.
  const onKey = (e: KeyboardEvent) => {
    if (!mod(e) || e.altKey) return;
    // A hotkey being typed in Settings takes every chord, these included.
    if ("hotkeyCapture" in document.documentElement.dataset) return;
    // Each opens over the editor and closes itself, never on top of another dialog, a
    // recording being set up or a loading veil.
    const code = shortcutCode(e);
    if (code === "KeyK" && !e.shiftKey) {
      e.preventDefault();
      if (ed.showPalette() || !ed.keysTaken()) ed.setShowPalette(!ed.showPalette());
      return;
    }
    if (code === "Comma" && !e.shiftKey) {
      e.preventDefault();
      if (ed.settingsTab() !== null || !ed.keysTaken()) ed.setSettingsTab(ed.settingsTab() ? null : "general");
      return;
    }
    if (ed.keysTaken() || e.shiftKey) return;
    const toggles: Record<string, () => void> = {
      Digit2: () => layout.inspectorOpen.set(!layout.inspectorOpen()),
      Digit3: () => layout.timelineOpen.set(!layout.timelineOpen()),
      Digit0: resetLayout,
    };
    const fn = toggles[code];
    if (fn) {
      e.preventDefault();
      fn();
    }
  };
  onMount(() => window.addEventListener("keydown", onKey, true));
  onCleanup(() => window.removeEventListener("keydown", onKey, true));

  return (
    <EditorContext.Provider value={ed}>
      {/* data-record-step names the record flow's step, for tests and agents driving the UI. */}
      <div class="app" data-record-step={ed.recordFlow().step}>
        <Titlebar />
        <Show when={ed.gpuLost()}>
          <div class="banner" role="alert">
            <Icon name="warning" size={14} />
            <span>{gpuFailedMsg()}</span>
            <IconButton icon="close" size={12} class="sm" tip={t("Dismiss")} onClick={() => ed.setGpuLost(false)} />
          </div>
        </Show>
        <Show when={ed.hasClip()} fallback={<Home />}>
          <Workspace />
        </Show>
        <StatusBar />
      </div>

      <Show when={ed.showExport()}>
        <Suspense>
          <ExportDialog
            name={ed.projectName()}
            duration={ed.duration()}
            aspect={ed.frameAspect()}
            outSize={ed.outSize()}
            sourceFps={ed.sourceFps()}
            trim={ed.trim()}
            speed={ed.speed()}
            cuts={ed.cuts()}
            hasAudio={ed.audio.tracks().some((t) => !t.muted)}
            hasCaptions={ed.captions.list().length > 0}
            onClose={() => ed.setShowExport(false)}
            onStatus={ed.setStatus}
            onExported={ed.markExported}
            revision={ed.exportRevision}
            onExporting={ed.setExporting}
            settle={ed.flushEdits}
          />
        </Suspense>
      </Show>

      {/* The record flow's overlays (editor/recordFlow.ts). Not keyed: the backdrop
          landing updates the mounted overlay instead of remounting it. */}
      <Suspense>
        <Switch>
          <Match when={pointingStep()}>
            {(flow) => (
              <WindowPicker
                backdrop={flow().backdrop}
                windows={flow().pick.windows}
                origin={flow().pick.origin}
                onPick={(w) => void ed.pickWindow(w)}
                onList={() => void ed.listWindowsInstead()}
                onCancel={() => void ed.cancelWindowPick()}
              />
            )}
          </Match>
          <Match when={framingStep()}>
            {(flow) => (
              <RecordOverlay
                backdrop={flow().backdrop}
                zoom={ed.zoomAmount()}
                target={flow().target}
                initialMode={ed.recordMode() === "full" ? "full" : "region"}
                onZoomChange={ed.setZoomAmount}
                onFinished={(s) => void ed.onRecordFinished(s)}
                onCancel={ed.onRecordCancel}
                onFailed={ed.onRecordFailed}
              />
            )}
          </Match>
        </Switch>
      </Suspense>

      <Show when={ed.busy()}>
        {(message) => (
          <div class="busy-veil" role="status" aria-live="polite">
            <div class="busy-card">
              <span class="spinner" aria-hidden="true" />
              <span>{message()}</span>
            </div>
          </div>
        )}
      </Show>

      <Show when={ed.showSource()}>
        <Suspense>
          <SourcePicker />
        </Suspense>
      </Show>
      <Show when={ed.settingsTab() !== null}>
        <Suspense>
          <Settings />
        </Suspense>
      </Show>
      <Show when={ed.showPalette()}>
        <Suspense>
          <CommandPalette />
        </Suspense>
      </Show>
      <Welcome />
      <ContextMenuHost />
      <TooltipLayer />
      <ToastHost />
    </EditorContext.Provider>
  );
}
