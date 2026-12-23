// Home centers the next recording. The library appears when there are projects to resume.
import { createMemo, createSignal, For, Show } from "solid-js";
import { useEditor } from "../editor/context";
import { RECORD_KEYS } from "../hotkeys";
import { t } from "../i18n";
import { Icon } from "../icons";
import { prefs } from "../prefs";
import { Banner, IconButton, Menu, type MenuItem, Seg } from "../ui";
import { audioLoadError, AudioPicker, retryAudioDevices } from "./AudioControls";
import { cameraLoadError, CameraPicker, retryCameras } from "./CameraControls";
import PermissionsCard from "./Permissions";
import { CaptureArt } from "./StudioArt";

const fmtDuration = (secs: number) => {
  const s = Math.max(0, Math.round(secs));
  const m = Math.floor(s / 60);
  const rem = s % 60;
  return `${m}:${String(rem).padStart(2, "0")}`;
};

export default function Home() {
  const ed = useEditor();
  const recordPending = () => ed.recordStep() === "pending";
  const recordLabel = () => {
    switch (ed.recordMode()) {
      case "region": return t("Record region");
      case "full": return t("Record full screen");
      case "window": return t("Record a window");
    }
  };

  return (
    <main class="home">
      <div class="home-content">
        <Show when={ed.engineError()}>
          {(err) => (
            <Banner
              kind="error"
              class="home-engine-error"
              action={
                <button type="button" class="btn sm" onClick={() => void ed.copyDiagnostics()}>
                  <Icon name="copy" size={13} /> {t("Copy diagnostic report")}
                </button>
              }
            >
              {err()}
            </Banner>
          )}
        </Show>
        <PermissionsCard />
        <section class="home-capture" aria-label={t("New recording")}>
          <h1 class="home-title">{t("New recording")}</h1>
          <Seg
            class="illustrated"
            full
            label={t("Choose what to record")}
            value={ed.recordMode()}
            onChange={prefs.recordMode.set}
            options={[
              { value: "region", label: <><CaptureArt mode="region" />{t("Region")}</>, tip: t("Any area you drag out") },
              { value: "full", label: <><CaptureArt mode="full" />{t("Full screen")}</>, tip: t("Everything on one display") },
              { value: "window", label: <><CaptureArt mode="window" />{t("Window")}</>, tip: t("One app, wherever it goes") },
            ]}
          />

          <div class="home-devices">
            <AudioPicker class="ghost" />
            <CameraPicker class="ghost" />
            <button
              type="button"
              class="btn ghost"
              aria-haspopup="dialog"
              data-tip={t("Recording options")}
              onClick={() => ed.setSettingsTab("recording")}
            >
              <Icon name="sliders" size={14} /> {t("Options")}
            </button>
          </div>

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

          <button
            type="button"
            class="btn record lg home-record"
            disabled={recordPending() || !!ed.engineError()}
            aria-busy={recordPending()}
            data-tip={t("Start a new recording")}
            data-kbd={RECORD_KEYS}
            onClick={() => void ed.startRecord()}
          >
            <Show when={recordPending()} fallback={<span class="rec-dot" />}>
              <span class="spinner btn-spinner" aria-hidden="true" />
            </Show>
            {recordPending() ? t("Preparing…") : recordLabel()}
          </button>
        </section>

        <div class="home-projects">
          <Show when={ed.recoverable() !== null}>
            <button
              type="button"
              class="btn ghost home-recover"
              data-tip={t("{seconds}s with the edits you made.", { seconds: ed.recoverable()!.toFixed(1) })}
              onClick={() => void ed.onRecover()}
            >
              <Icon name="history" size={16} /> {t("Recover unsaved take")}
              <span class="tabular">{fmtDuration(ed.recoverable()!)}</span>
            </button>
          </Show>
          <button type="button" class="btn ghost" data-kbd="Ctrl+O" onClick={() => void ed.onOpenProject()}>
            <Icon name="folder" size={16} /> {t("Open project…")}
          </button>
          <button type="button" class="btn ghost" onClick={() => void ed.trySample()}>
            <Icon name="film" size={16} /> {t("Open sample")}
          </button>
        </div>

        <Show when={ed.recents().length > 0}>
          <RecentProjects />
        </Show>
      </div>
    </main>
  );
}

function RecentProjects() {
  const ed = useEditor();
  const [renamingDir, setRenamingDir] = createSignal<string | null>(null);
  const [renameDraft, setRenameDraft] = createSignal("");
  let searchEl: HTMLInputElement | undefined;
  let renameInputEl: HTMLInputElement | undefined;
  let finishingRecentRename = false;

  const filtered = createMemo(() => {
    const q = ed.recentSearch().trim().toLowerCase();
    return q ? ed.recents().filter((r) => r.name.toLowerCase().includes(q)) : ed.recents();
  });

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

  return (
    <section class="home-library" aria-label={t("Recent projects")}>
      <header class="home-recents-head">
        <h2>{t("Recent projects")}</h2>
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
      </header>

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
            const projectMenuItems = (): MenuItem[] => [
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
                <Show
                  when={renamingDir() === r.dir}
                  fallback={
                    <button
                      type="button"
                      class="btn ghost recent-open"
                      aria-label={t("Open {name}", { name: displayName() })}
                      data-tip={r.dir}
                      onClick={() => void ed.openRecent(r.dir)}
                    >
                      <span class="recent-thumb">
                        <Show when={r.thumb} fallback={<Icon name="film" size={18} />}>
                          <img src={r.thumb} alt="" draggable={false} />
                        </Show>
                      </span>
                      <span class="recent-info">
                        <strong>{displayName()}</strong>
                        <small class="tabular">{metaLine()}</small>
                      </span>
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
                <Menu
                  align="end"
                  items={projectMenuItems}
                  trigger={(m) => (
                    <button
                      type="button"
                      class="ibtn recent-more"
                      classList={{ on: m.open }}
                      ref={m.ref}
                      aria-label={t("Project actions for {name}", { name: displayName() })}
                      onClick={m.toggle}
                    >
                      <Icon name="more" size={14} />
                    </button>
                  )}
                />
              </article>
            );
          }}
        </For>
      </div>
    </section>
  );
}
