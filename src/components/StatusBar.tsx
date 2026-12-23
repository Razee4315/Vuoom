// The status bar: semantic status indicator on the left, stage magnification and next-take
// capture defaults on the right.
import { Show } from "solid-js";
import { jobLabel } from "../editor/captions";
import { useEditor } from "../editor/context";
import { t } from "../i18n";
import { Icon } from "../icons";
import { prefs } from "../prefs";
import { FPS_CHOICES } from "../recordOptions";
import { Menu, Seg } from "../ui";

export default function StatusBar() {
  const ed = useEditor();
  // Effective Fit scale as a percentage of native output pixels (so Frame On vs None is clear).
  const fitPercent = () => {
    const out = ed.outSize();
    const phys = ed.stagePhysWidth();
    if (!out || out.w <= 0 || phys <= 0) return null;
    const pct = Math.round((phys / out.w) * 100);
    return pct > 0 && pct < 100 ? pct : null;
  };

  const capJob = () => ed.captions.job();
  const isError = () => !capJob() && ed.statusKind() === "error";
  // Busy means real work in flight; playback is not work, so it gets a calm static dot.
  const isBusy = () => !!capJob() || ed.statusKind() === "busy";
  const isPlaying = () => !isBusy() && ed.playing();
  const statusText = () => {
    const j = capJob();
    return j ? jobLabel(j) : ed.status();
  };
  return (
    <footer class="statusbar">
      <span class="sb-status" classList={{ error: isError() }} role="status" aria-live="polite">
        <Show
          when={isError()}
          fallback={
            <span class="sb-dot" classList={{ busy: isBusy(), playing: isPlaying() }} aria-hidden="true" />
          }
        >
          <Icon name="warning" size={12} class="sb-err-icon" />
        </Show>
        <span>{statusText()}</span>
      </span>
      <Show when={capJob()}>
        <button
          type="button"
          class="sb-item sb-btn sb-cancel"
          disabled={ed.captions.cancelling()}
          onClick={ed.captions.cancel}
        >
          {ed.captions.cancelling() ? t("Cancelling…") : t("Cancel")}
        </button>
      </Show>
      <span class="grow" />
      <Show when={ed.hasClip() && !ed.cropEdit()}>
        <Seg
          class="sb-zoom tabular"
          label={t("Stage zoom")}
          value={ed.stageZoom()}
          onChange={ed.setStageZoom}
          disabled={!ed.outSize()}
          options={[
            { value: "fit", label: <span>{fitPercent() ? `${t("Fit")} · ${fitPercent()}%` : t("Fit")}</span> },
            { value: "100%", label: "100%" },
          ]}
        />
      </Show>
      <Menu
        align="end"
        items={() => [
          { heading: t("Frame rate for the next recording") },
          ...FPS_CHOICES().map((c) => ({
            label: `${c.label}: ${c.tip}`,
            checked: prefs.captureFps() === c.value,
            onSelect: () => prefs.captureFps.set(c.value),
          })),
        ]}
        trigger={(m) => (
          <button
            type="button"
            class="sb-item sb-btn tabular"
            classList={{ on: m.open }}
            ref={m.ref}
            data-tip={t("Frame rate for the next recording")}
            onClick={m.toggle}
          >
            <Icon name="monitor" size={12} /> {prefs.captureFps()} fps
          </button>
        )}
      />
      <button
        type="button"
        class="sb-item sb-btn"
        data-tip={t("Keyboard shortcuts")}
        data-kbd="?"
        onClick={() => ed.setSettingsTab("shortcuts")}
      >
        <Icon name="keyboard" size={12} /> {t("Shortcuts")}
      </button>
    </footer>
  );
}
