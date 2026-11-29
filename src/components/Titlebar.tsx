// The window's title bar: uniform 28px studio controls, rename with Esc revert, truthful
// history states, >=48px drag track, and a compact Workspace overflow menu below 960px.
import { createEffect, createSignal, Show } from "solid-js";
import { useEditor } from "../editor/context";
import { t } from "../i18n";
import { Icon } from "../icons";
import { LogoMark } from "../Logo";
import { isMac, keyText } from "../platform";
import { layout, resetLayout } from "../prefs";
import { IconButton, Menu, type MenuItem } from "../ui";
import WindowControls from "../WindowControls";

export default function Titlebar() {
  const ed = useEditor();
  const [draftName, setDraftName] = createSignal("");
  let nameInputEl: HTMLInputElement | undefined;
  let nameBtnEl: HTMLButtonElement | undefined;
  let finishingRename = false;

  const startRename = () => {
    if (!ed.hasClip()) return;
    finishingRename = false;
    setDraftName(ed.projectName());
    ed.setRenamingProject(true);
    queueMicrotask(() => {
      nameInputEl?.focus();
      nameInputEl?.select();
    });
  };

  createEffect(() => {
    if (ed.renamingProject()) {
      finishingRename = false;
      setDraftName(ed.projectName());
      queueMicrotask(() => {
        nameInputEl?.focus();
        nameInputEl?.select();
      });
    }
  });

  const finishRename = (commit: boolean) => {
    if (finishingRename) return;
    finishingRename = true;
    const raw = draftName();
    ed.setRenamingProject(false);
    if (commit) {
      void ed.commitProjectName(raw);
    }
    queueMicrotask(() => nameBtnEl?.focus());
  };

  const fileItems = (): MenuItem[] => [
    { label: t("New recording"), icon: "region", kbd: "Ctrl+Shift+R", onSelect: () => void ed.startRecord() },
    { label: t("Record full screen"), icon: "fullscreen", onSelect: () => void ed.startRecord("full") },
    { label: t("Record a window"), icon: "window", onSelect: () => void ed.startRecord("window") },
    {
      label: t("Add a take to this clip…"),
      icon: "plus",
      disabled: !ed.hasClip(),
      onSelect: () => void ed.addTake(),
    },
    { label: t("Try a sample clip"), icon: "wand", onSelect: () => void ed.trySample() },
    { separator: true },
    { label: t("Open project…"), icon: "folder", kbd: "Ctrl+O", onSelect: () => void ed.onOpenProject() },
    {
      label: t("Rename project…"),
      icon: "pencil",
      kbd: "F2",
      disabled: !ed.hasClip(),
      onSelect: () => ed.requestRenameProject(),
    },
    {
      label: ed.projectDir() ? t("Save project") : t("Save project…"),
      icon: "save",
      kbd: "Ctrl+S",
      disabled: !ed.hasClip(),
      onSelect: () => void ed.onSaveProject(),
    },
    {
      label: t("Save project as…"),
      icon: "save",
      kbd: "Ctrl+Shift+S",
      disabled: !ed.hasClip(),
      onSelect: () => void ed.onSaveProjectAs(),
    },
    {
      label: t("Export GIF, WebP or MP4…"),
      icon: "export",
      kbd: "Ctrl+E",
      disabled: !ed.hasClip(),
      onSelect: () => ed.setShowExport(true),
    },
    ...(ed.recoverable() !== null
      ? ([
          { separator: true },
          { label: t("Recover last session"), icon: "history", onSelect: () => void ed.onRecover() },
        ] as MenuItem[])
      : []),
    ...(ed.recents().length > 0
      ? ([
          { heading: t("Recent") },
          ...ed.recents().slice(0, 5).map(
            (r): MenuItem => ({ label: r.name, icon: "film", onSelect: () => void ed.openRecent(r.dir) }),
          ),
        ] as MenuItem[])
      : []),
    { separator: true },
    { label: t("Settings…"), icon: "settings", kbd: "Ctrl+,", onSelect: () => ed.setSettingsTab("general") },
  ];

  const viewItems = (): MenuItem[] => [
    {
      label: t("Tools"),
      kbd: "Ctrl+1",
      checked: layout.railOpen(),
      onSelect: () => layout.railOpen.set(!layout.railOpen()),
    },
    {
      label: t("Inspector"),
      kbd: "Ctrl+2",
      checked: layout.inspectorOpen(),
      onSelect: () => layout.inspectorOpen.set(!layout.inspectorOpen()),
    },
    {
      label: t("Timeline"),
      kbd: "Ctrl+3",
      checked: layout.timelineOpen(),
      onSelect: () => layout.timelineOpen.set(!layout.timelineOpen()),
    },
    { separator: true },
    {
      label: t("Compact tool rail"),
      checked: layout.railCompact(),
      onSelect: () => layout.railCompact.set(!layout.railCompact()),
    },
    {
      label: t("Composition guides"),
      kbd: "G",
      checked: layout.guides(),
      onSelect: () => layout.guides.set(!layout.guides()),
    },
    {
      label: t("Frame thumbnails"),
      checked: layout.filmstrip(),
      onSelect: () => layout.filmstrip.set(!layout.filmstrip()),
    },
    {
      label: t("Annotations on one lane"),
      checked: layout.compactNotes(),
      onSelect: () => layout.compactNotes.set(!layout.compactNotes()),
    },
    { separator: true },
    { label: t("Reset layout"), icon: "reset", kbd: "Ctrl+0", onSelect: resetLayout },
    { separator: true },
    { label: t("Keyboard shortcuts"), icon: "keyboard", kbd: "?", onSelect: () => ed.setSettingsTab("shortcuts") },
  ];

  const workspaceItems = (): MenuItem[] => [
    ...(ed.hasClip()
      ? ([
          {
            label: t("Tools"),
            kbd: "Ctrl+1",
            checked: layout.railOpen(),
            onSelect: () => layout.railOpen.set(!layout.railOpen()),
          },
          {
            label: t("Timeline"),
            kbd: "Ctrl+3",
            checked: layout.timelineOpen(),
            onSelect: () => layout.timelineOpen.set(!layout.timelineOpen()),
          },
          {
            label: t("Inspector"),
            kbd: "Ctrl+2",
            checked: layout.inspectorOpen(),
            onSelect: () => layout.inspectorOpen.set(!layout.inspectorOpen()),
          },
          { separator: true },
        ] as MenuItem[])
      : []),
    { label: t("Settings"), icon: "settings", kbd: "Ctrl+,", onSelect: () => ed.setSettingsTab("general") },
    ...(ed.update()
      ? ([
          { separator: true },
          {
            label: ed.updating() ? t("Updating…") : t("Install v{version} and restart", { version: ed.update()!.version }),
            icon: "download",
            disabled: ed.updating(),
            onSelect: () => void ed.runUpdate(),
          },
        ] as MenuItem[])
      : []),
  ];

  return (
    <header class="titlebar" data-tauri-drag-region="">
      <div class="tb-brand" data-tauri-drag-region="">
        <LogoMark size={18} />
      </div>
      <button
        type="button"
        class="btn record sm tb-record"
        ref={ed.refs.recordBtn}
        data-tip={t("Start a new recording")}
        data-kbd="Ctrl+Shift+R"
        onClick={() => void ed.startRecord()}
      >
        <span class="rec-dot" /> {t("Record")}
      </button>

      <nav class="tb-menus" aria-label={t("Application menu")}>
        <Menu
          items={fileItems}
          trigger={(m) => (
            <button type="button" class="tb-menu" classList={{ on: m.open }} ref={m.ref} onClick={m.toggle}>
              {t("File")}
            </button>
          )}
        />
        <Menu
          items={viewItems}
          trigger={(m) => (
            <button type="button" class="tb-menu" classList={{ on: m.open }} ref={m.ref} onClick={m.toggle}>
              {t("View")}
            </button>
          )}
        />
      </nav>

      <Show when={ed.hasClip()}>
        <div class="tb-project">
          <Show
            when={ed.renamingProject()}
            fallback={
              <button
                ref={nameBtnEl}
                type="button"
                class="tb-name-btn"
                aria-label={t("Rename project, {name}", { name: ed.projectName() })}
                data-tip={t("Rename project")}
                data-kbd="F2"
                onClick={startRename}
                onDblClick={startRename}
              >
                <span class="tb-name-text">{ed.projectName()}</span>
                <Icon name="pencil" size={12} class="tb-name-edit" />
                <span class="tb-dirty-slot">
                  <Show when={ed.dirty()}>
                    <span class="tb-dirty" aria-hidden="true" />
                    <span class="sr-only">{t("Unsaved changes")}</span>
                  </Show>
                </span>
              </button>
            }
          >
            <input
              ref={nameInputEl}
              class="tb-name"
              value={draftName()}
              spellcheck={false}
              aria-label={t("Project name")}
              onInput={(e) => setDraftName(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.isComposing) return;
                if (e.key === "Escape") {
                  e.preventDefault();
                  finishRename(false);
                } else if (e.key === "Enter") {
                  e.preventDefault();
                  finishRename(true);
                }
              }}
              onBlur={() => finishRename(true)}
            />
          </Show>
        </div>
      </Show>

      <div class="tb-drag" data-tauri-drag-region="" />

      <button
        type="button"
        class="tb-search"
        aria-label={t("Search actions")}
        data-tip={t("Search every action")}
        data-kbd="Ctrl+K"
        onClick={() => ed.setShowPalette(true)}
      >
        <Icon name="search" size={14} />
        <span>{t("Search actions")}</span>
        <kbd>{isMac ? keyText("Ctrl+K") : "Ctrl K"}</kbd>
      </button>

      <Show when={ed.hasClip()}>
        <div class="tb-group">
          <IconButton icon="undo" tip={t("Undo")} kbd="Ctrl+Z" disabled={!ed.canUndo()} onClick={() => void ed.doUndo()} />
          <IconButton icon="redo" tip={t("Redo")} kbd="Ctrl+Y" disabled={!ed.canRedo()} onClick={() => void ed.doRedo()} />
        </div>

        <div class="tb-group tb-panels">
          <IconButton
            icon="panelLeft"
            tip={t("Tools")}
            kbd="Ctrl+1"
            active={layout.railOpen()}
            onClick={() => layout.railOpen.set(!layout.railOpen())}
          />
          <IconButton
            icon="panelBottom"
            tip={t("Timeline")}
            kbd="Ctrl+3"
            active={layout.timelineOpen()}
            onClick={() => layout.timelineOpen.set(!layout.timelineOpen())}
          />
          <IconButton
            icon="panelRight"
            tip={t("Inspector")}
            kbd="Ctrl+2"
            active={layout.inspectorOpen()}
            onClick={() => layout.inspectorOpen.set(!layout.inspectorOpen())}
          />
        </div>
      </Show>

      <IconButton
        class="tb-settings-btn"
        icon="settings"
        tip={t("Settings")}
        kbd="Ctrl+,"
        onClick={() => ed.setSettingsTab("general")}
      />

      <Show when={ed.update()}>
        <button
          type="button"
          class="btn sm tb-update"
          disabled={ed.updating()}
          data-tip={t("Install v{version} and restart", { version: ed.update()!.version })}
          onClick={() => void ed.runUpdate()}
        >
          <Icon name="download" size={14} />
          {ed.updating() ? t("Updating…") : t("Update")}
        </button>
      </Show>

      <Menu
        align="end"
        items={workspaceItems}
        trigger={(m) => (
          <button
            type="button"
            class="ibtn tb-overflow"
            classList={{ on: m.open }}
            ref={m.ref}
            aria-label={t("Workspace")}
            data-tip={t("Workspace")}
            onClick={m.toggle}
          >
            <Icon name="more" size={16} />
          </button>
        )}
      />

      <button
        type="button"
        class="btn primary sm tb-export"
        disabled={!ed.hasClip()}
        data-tip={t("Export a GIF, WebP or MP4")}
        data-kbd="Ctrl+E"
        onClick={() => ed.setShowExport(true)}
      >
        <Icon name="export" size={14} />
        {t("Export")}
      </button>

      <Show when={!isMac}>
        <WindowControls />
      </Show>
    </header>
  );
}
