// Home: flagship 2-column studio launcher with compact capture console, full-width device
// rows, at-a-glance capture presets, featured sample stage, and inline-renamable recents.
import { createMemo, createSignal, For, Show } from "solid-js";
import { cursorSummary, CURSOR_MODES, pushCursorMode } from "../cursorMode";
import { useEditor } from "../editor/context";
import { RECORD_KEYS, stopKeys, zoomKeys } from "../hotkeys";
import { t } from "../i18n";
import { Icon, type IconName } from "../icons";
import { prefs } from "../prefs";
import { type Choice, COUNTDOWN_CHOICES, FPS_CHOICES, ZOOM_CHOICES } from "../recordOptions";
import { pushTakeDefaults } from "../takeDefaults";
import { Banner, IconButton, Kbd, Menu, type MenuItem, Seg } from "../ui";
import {
  audioLoadError,
  audioMenuItems,
  audioSummary,
  createAudioDevices,
  micName,
  retryAudioDevices,
} from "./AudioControls";
import {
  cameraLoadError,
  cameraMenuItems,
  cameraName,
  createCameras,
  retryCameras,
} from "./CameraControls";
import PermissionsCard from "./Permissions";
import { SamplePreviewArt } from "./StudioArt";

const SOURCES = (): { mode: "region" | "full" | "window"; icon: IconName; title: string; sub: string }[] => [
  { mode: "region", icon: "region", title: t("Record region"), sub: t("Any area you drag out") },
  { mode: "full", icon: "fullscreen", title: t("Full screen"), sub: t("Everything on one display") },
  { mode: "window", icon: "window", title: t("Window"), sub: t("One app, wherever it goes") },
];

type StudioPreset = {
  id: string;
  label: string;
  meta: string;
  fps: number;
  autoZoom: boolean;
  frame: "none" | "subtle" | "studio";
  clicks: boolean;
  keys: boolean;
  cursor: ReturnType<typeof prefs.cursorMode>;
};

const STUDIO_PRESETS = (): StudioPreset[] => [
  {
    id: "demo",
    label: t("Product demo"),
    meta: t("60 fps · Auto zoom · Subtle"),
    fps: 60,
    autoZoom: true,
    frame: "subtle",
    clicks: true,
    keys: false,
    cursor: "smooth",
  },
  {
    id: "bug",
    label: t("Bug report"),
    meta: t("30 fps · Clicks · No frame"),
    fps: 30,
    autoZoom: false,
    frame: "none",
    clicks: true,
    keys: true,
    cursor: "smooth",
  },
  {
    id: "walkthrough",
    label: t("Walkthrough"),
    meta: t("60 fps · Keys · Studio"),
    fps: 60,
    autoZoom: true,
    frame: "studio",
    clicks: true,
    keys: true,
    cursor: "smooth",
  },
];

const labelOf = (choices: Choice[], v: number) => choices.find((c) => c.value === v)?.label ?? String(v);

const fmtDuration = (secs: number) => {
  const s = Math.max(0, Math.round(secs));
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${m}:${String(rem).padStart(2, "0")}`;
};

export default function Home() {
  const ed = useEditor();
  const [more, setMore] = createSignal(false);
  const [renamingDir, setRenamingDir] = createSignal<string | null>(null);
  const [renameDraft, setRenameDraft] = createSignal("");
  let searchEl: HTMLInputElement | undefined;
  let renameInputEl: HTMLInputElement | undefined;
  let finishingRecentRename = false;

  const audioDevices = createAudioDevices();
  const cameras = createCameras();

  const filtered = createMemo(() => {
    const q = ed.recentSearch().trim().toLowerCase();
    return q ? ed.recents().filter((r) => r.name.toLowerCase().includes(q)) : ed.recents();
  });

  const frameLabel = () => {
    const f = prefs.newFrame();
    return f === "studio" ? t("Studio") : f === "subtle" ? t("Subtle") : t("None");
  };

  const optionsSummary = () => `${labelOf(FPS_CHOICES(), prefs.captureFps())} · ${frameLabel()}`;

  const activePresetId = () =>
    STUDIO_PRESETS().find(
      (p) =>
        prefs.captureFps() === p.fps &&
        prefs.recordAutoZoom() === p.autoZoom &&
        prefs.newFrame() === p.frame &&
        prefs.newClicks() === p.clicks &&
        prefs.newKeys() === p.keys,
    )?.id ?? null;

  const applyStudioPreset = (p: StudioPreset) => {
    prefs.captureFps.set(p.fps);
    prefs.recordAutoZoom.set(p.autoZoom);
    prefs.newFrame.set(p.frame);
    prefs.newClicks.set(p.clicks);
    prefs.newKeys.set(p.keys);
    prefs.cursorMode.set(p.cursor);
    pushCursorMode(p.cursor);
    pushTakeDefaults();
  };

  const startRecentRename = (dir: string, currentName: string) => {
    finishingRecentRename = false;
    setRenamingDir(dir);
    setRenameDraft(currentName);
    queueMicrotask(() => {
      renameInputEl?.focus();
      renameInputEl?.select();
    });
  };

  const endRecentRename = (dir: string, commit: boolean) => {
    if (finishingRecentRename) return;
    finishingRecentRename = true;
    const raw = renameDraft();
    setRenamingDir(null);
    if (commit) void ed.renameRecentProject(dir, raw);
  };

  const audioStateText = () => {
    if (!prefs.recordMic() && !prefs.recordSystem()) return t("Off");
    if (prefs.recordMic() && !prefs.recordSystem()) return micName(audioDevices());
    return audioSummary();
  };

  const cameraStateText = () => (prefs.recordCamera() ? cameraName(cameras()) : t("Off"));

  return (
    <main class="home">
      <div class="home-grid">
        <section class="home-capture" aria-label={t("New recording")}>
          <header class="home-col-head">
            <h1 class="home-title">{t("New recording")}</h1>
          </header>

          <div class="home-modes">
            <For each={SOURCES()}>
              {(s) => (
                <button
                  type="button"
                  class="home-mode"
                  classList={{ primary: s.mode === ed.recordMode() }}
                  onClick={() => void ed.startRecord(s.mode)}
                >
                  <span class="home-mode-icon">
                    <Icon name={s.icon} size={18} />
                  </span>
                  <span class="home-mode-text">
                    <strong>{s.title}</strong>
                    <small>{s.sub}</small>
                  </span>
                  <span class="home-mode-go" aria-hidden="true">
                    <span class="rec-dot" />
                  </span>
                </button>
              )}
            </For>
          </div>

          <div class="home-devices">
            <Menu
              items={() => audioMenuItems(audioDevices())}
              trigger={(m) => (
                <button
                  type="button"
                  class="home-device-row"
                  classList={{ on: m.open, off: !prefs.recordMic() && !prefs.recordSystem() }}
                  ref={m.ref}
                  onClick={m.toggle}
                >
                  <Icon
                    name={prefs.recordMic() ? "mic" : prefs.recordSystem() ? "volume" : "micOff"}
                    size={15}
                    class="home-device-icon"
                  />
                  <span class="home-device-label">{t("Audio")}</span>
                  <span class="home-device-val">{audioStateText()}</span>
                  <Icon name="chevronDown" size={12} class="home-device-chev" />
                </button>
              )}
            />
            <Menu
              items={() => cameraMenuItems(cameras())}
              trigger={(m) => (
                <button
                  type="button"
                  class="home-device-row"
                  classList={{ on: m.open, off: !prefs.recordCamera() }}
                  ref={m.ref}
                  onClick={m.toggle}
                >
                  <Icon
                    name={prefs.recordCamera() ? "camera" : "cameraOff"}
                    size={15}
                    class="home-device-icon"
                  />
                  <span class="home-device-label">{t("Camera")}</span>
                  <span class="home-device-val">{cameraStateText()}</span>
                  <Icon name="chevronDown" size={12} class="home-device-chev" />
                </button>
              )}
            />
            <button
              type="button"
              class="home-more"
              classList={{ on: more() }}
              aria-expanded={more()}
              onClick={() => setMore(!more())}
            >
              <Icon name="sliders" size={14} class="home-device-icon" />
              <span class="home-device-label">{t("Recording options")}</span>
              <span class="home-device-val tabular">{optionsSummary()}</span>
              <Icon name="chevronDown" size={12} class="home-more-chev" />
            </button>
          </div>

          <Show when={more()}>
            <div class="home-opts">
              <div class="home-opt">
                <span>{t("Frame rate")}</span>
                <Seg
                  full
                  label={t("Frame rate")}
                  value={prefs.captureFps()}
                  onChange={(v) => prefs.captureFps.set(v)}
                  options={FPS_CHOICES()}
                />
              </div>
              <div class="home-opt">
                <span>{t("Frame")}</span>
                <Seg
                  full
                  label={t("Frame")}
                  value={prefs.newFrame()}
                  onChange={(v) => {
                    prefs.newFrame.set(v);
                    pushTakeDefaults();
                  }}
                  options={[
                    { value: "none", label: t("None") },
                    { value: "subtle", label: t("Subtle") },
                    { value: "studio", label: t("Studio") },
                  ]}
                />
              </div>
              <div class="home-opt">
                <span>{t("Mouse pointer")}</span>
                <Seg
                  full
                  label={t("Mouse pointer")}
                  value={prefs.cursorMode()}
                  onChange={(v) => {
                    prefs.cursorMode.set(v);
                    pushCursorMode(v);
                  }}
                  options={CURSOR_MODES().map((c) => ({ value: c.value, label: c.label }))}
                />
              </div>
              <div class="home-opt">
                <span>{t("Zooms")}</span>
                <Seg
                  full
                  label={t("How zooms are made")}
                  value={prefs.recordAutoZoom() ? "auto" : "hotkey"}
                  onChange={(v) => {
                    prefs.recordAutoZoom.set(v === "auto");
                    pushTakeDefaults();
                  }}
                  options={[
                    { value: "auto", label: t("Auto"), tip: t("Calm zooms where you click, unless you use the hotkey") },
                    { value: "hotkey", label: t("Hotkey only"), tip: t("Zoom only when you press {keys}", { keys: zoomKeys() }) },
                  ]}
                />
              </div>
              <div class="home-opt">
                <span>{t("Zoom strength")}</span>
                <Seg
                  full
                  label={t("Zoom strength")}
                  value={prefs.recordZoom()}
                  onChange={(v) => prefs.recordZoom.set(v)}
                  options={ZOOM_CHOICES()}
                />
              </div>
              <div class="home-opt">
                <span>{t("Countdown")}</span>
                <Seg
                  full
                  label={t("Countdown")}
                  value={prefs.countdown()}
                  onChange={(v) => prefs.countdown.set(v)}
                  options={COUNTDOWN_CHOICES()}
                />
              </div>
            </div>
          </Show>

          <Show when={audioLoadError() || cameraLoadError()}>
            <Banner
              kind="error"
              action={
                <button
                  type="button"
                  class="btn sm"
                  onClick={() => {
                    void retryAudioDevices();
                    void retryCameras();
                  }}
                >
                  {t("Try again")}
                </button>
              }
            >
              {t("Couldn't read audio or camera devices.")}
            </Banner>
          </Show>

          <footer class="home-keys">
            <span class="home-key-pair">
              <Kbd keys={RECORD_KEYS} /> {t("record")}
            </span>
            <span class="home-key-pair">
              <Kbd keys={stopKeys()} /> {t("stop")}
            </span>
          </footer>
        </section>

        <section class="home-library" aria-label={ed.recents().length > 0 ? t("Recent projects") : t("Studio")}>
          <header class="home-col-head home-recents-head">
            <h2 class="home-h2">{ed.recents().length > 0 ? t("Recent projects") : t("Studio")}</h2>
            <Show when={ed.recents().length > 2 || ed.recentSearch().trim().length > 0}>
              <div class="input-wrap home-search">
                <Icon name="search" size={14} />
                <input
                  ref={searchEl}
                  class="input"
                  type="search"
                  placeholder={t("Search")}
                  aria-label={t("Search recent projects")}
                  value={ed.recentSearch()}
                  onInput={(e) => ed.setRecentSearch(e.currentTarget.value)}
                />
                <Show when={ed.recentSearch().trim().length > 0}>
                  <IconButton
                    icon="close"
                    size={12}
                    class="sm home-search-clear"
                    tip={t("Clear search")}
                    onClick={() => {
                      ed.setRecentSearch("");
                      queueMicrotask(() => searchEl?.focus());
                    }}
                  />
                </Show>
              </div>
            </Show>
            <button type="button" class="btn sm" onClick={() => void ed.onOpenProject()}>
              <Icon name="folder" size={14} /> {t("Open project…")}
            </button>
            <Show when={ed.recents().length > 0}>
              <button type="button" class="btn sm ghost" onClick={() => void ed.trySample()}>
                <Icon name="wand" size={14} /> {t("Sample clip")}
              </button>
            </Show>
          </header>

          <PermissionsCard />

          <Show when={ed.recoverable() !== null}>
            <button type="button" class="recover-card" onClick={() => void ed.onRecover()}>
              <span class="recover-icon">
                <Icon name="history" size={16} />
              </span>
              <span class="recover-text">
                <strong>{t("Recover unsaved take")}</strong>
                <small class="tabular">{t("{seconds}s with the edits you made.", { seconds: ed.recoverable()!.toFixed(1) })}</small>
              </span>
              <span class="btn sm">{t("Recover")}</span>
            </button>
          </Show>

          <Show
            when={ed.recents().length > 0}
            fallback={
              <div class="home-studio-empty">
                <button type="button" class="home-sample-card" onClick={() => void ed.trySample()}>
                  <div class="home-sample-stage">
                    <SamplePreviewArt class="home-sample-art" />
                  </div>
                  <div class="home-sample-foot">
                    <div class="home-sample-meta">
                      <strong>{t("Sample clip")}</strong>
                      <small class="tabular">0:10 · 1600 × 900 · 30 fps · {cursorSummary()}</small>
                    </div>
                    <span class="btn sm primary">{t("Open sample")}</span>
                  </div>
                </button>

                <div class="home-presets-block">
                  <span class="home-presets-label">{t("Quick capture presets")}</span>
                  <div class="home-presets">
                    <For each={STUDIO_PRESETS()}>
                      {(p) => (
                        <button
                          type="button"
                          class="home-preset"
                          classList={{ on: activePresetId() === p.id }}
                          aria-pressed={activePresetId() === p.id}
                          onClick={() => applyStudioPreset(p)}
                        >
                          <strong>{p.label}</strong>
                          <small class="tabular">{p.meta}</small>
                        </button>
                      )}
                    </For>
                  </div>
                </div>
              </div>
            }
          >
            <div class="recents-grid">
              <For
                each={filtered()}
                fallback={
                  <div class="recents-empty">
                    <span>{t('No projects match "{query}".', { query: ed.recentSearch() })}</span>
                    <button
                      type="button"
                      class="btn sm"
                      onClick={() => {
                        ed.setRecentSearch("");
                        queueMicrotask(() => searchEl?.focus());
                      }}
                    >
                      {t("Clear search")}
                    </button>
                  </div>
                }
              >
                {(r) => {
                  const displayName = () => r.name.replace(/\.vuoom$/i, "");
                  const metaLine = () => {
                    const parts: string[] = [];
                    if (typeof r.duration === "number" && r.duration > 0) parts.push(fmtDuration(r.duration));
                    if (r.width && r.height) parts.push(`${r.width}×${r.height}`);
                    parts.push(ed.fmtAgo(r.ts));
                    return parts.join(" · ");
                  };
                  const cardMenuItems = (): MenuItem[] => [
                    { label: t("Open"), icon: "folder", onSelect: () => void ed.openRecent(r.dir) },
                    {
                      label: t("Rename…"),
                      icon: "pencil",
                      onSelect: () => startRecentRename(r.dir, displayName()),
                    },
                    { separator: true },
                    {
                      label: t("Remove from recents"),
                      icon: "close",
                      danger: true,
                      onSelect: () => ed.removeRecent(r.dir),
                    },
                  ];
                  return (
                    <article class="recent">
                      <button
                        type="button"
                        class="recent-thumb-btn"
                        aria-label={t("Open {name}", { name: displayName() })}
                        data-tip={r.dir}
                        onClick={() => void ed.openRecent(r.dir)}
                      >
                        <Show when={r.thumb} fallback={<Icon name="film" size={22} />}>
                          <img src={r.thumb} alt="" draggable={false} />
                        </Show>
                      </button>
                      <div class="recent-body">
                        <Show
                          when={renamingDir() === r.dir}
                          fallback={
                            <button
                              type="button"
                              class="recent-title-btn"
                              aria-label={t("Rename project, {name}", { name: displayName() })}
                              data-tip={t("Rename project")}
                              onClick={() => startRecentRename(r.dir, displayName())}
                            >
                              <span class="recent-title-text">{displayName()}</span>
                              <Icon name="pencil" size={11} class="recent-title-edit" />
                            </button>
                          }
                        >
                          <input
                            ref={renameInputEl}
                            class="input recent-title-input"
                            value={renameDraft()}
                            spellcheck={false}
                            aria-label={t("Project name")}
                            onInput={(e) => setRenameDraft(e.currentTarget.value)}
                            onKeyDown={(e) => {
                              if (e.isComposing) return;
                              if (e.key === "Escape") {
                                e.preventDefault();
                                endRecentRename(r.dir, false);
                              } else if (e.key === "Enter") {
                                e.preventDefault();
                                endRecentRename(r.dir, true);
                              }
                            }}
                            onBlur={() => endRecentRename(r.dir, true)}
                          />
                        </Show>
                        <div class="recent-foot">
                          <small class="tabular">{metaLine()}</small>
                          <Menu
                            align="end"
                            items={cardMenuItems}
                            trigger={(m) => (
                              <button
                                type="button"
                                class="recent-more"
                                classList={{ on: m.open }}
                                ref={m.ref}
                                aria-label={t("Project actions for {name}", { name: displayName() })}
                                onClick={m.toggle}
                              >
                                <Icon name="more" size={14} />
                              </button>
                            )}
                          />
                        </div>
                      </div>
                    </article>
                  );
                }}
              </For>
            </div>
          </Show>
        </section>
      </div>
    </main>
  );
}
