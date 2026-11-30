// macOS only: the setup card. Two switches (Screen Recording, Accessibility), each a step
// with one button and a live state: Turn on, waiting for the switch, Restart Vuoom, On.
// The state follows System Settings by itself (see ../permissions), so the user never has
// to work out what to do next. Shows nothing on Windows, or once both switches work.
import { createEffect, For, onCleanup, onMount, Show } from "solid-js";
import { t } from "../i18n";
import { Icon } from "../icons";
import {
  askFailed,
  checkFailed,
  checkPermissions,
  opening,
  type PermKind,
  type PermState,
  permState,
  perms,
  permsReady,
  requestPermission,
  restartForPermissions,
} from "../permissions";
import { isMac } from "../platform";
import { prefs } from "../prefs";
import { Banner } from "../ui";

const STEPS = (): { kind: PermKind; title: string; why: string }[] => [
  {
    kind: "screen",
    title: t("Screen Recording"),
    why: t("So Vuoom can record your screen and the Mac's sound."),
  },
  {
    kind: "accessibility",
    title: t("Accessibility"),
    why: t("So auto zoom can follow your clicks, and the zoom and stop shortcuts work in any app."),
  },
];

export default function PermissionsCard() {
  if (!isMac) return null;

  onMount(() => {
    void checkPermissions();
    const again = () => {
      if (!document.hidden) void checkPermissions();
    };
    window.addEventListener("focus", again);
    document.addEventListener("visibilitychange", again);
    onCleanup(() => {
      window.removeEventListener("focus", again);
      document.removeEventListener("visibilitychange", again);
    });
  });

  createEffect(() => {
    // Poll only while a switch is missing: quickly while System Settings is open for one,
    // slowly otherwise. The engine's own notice usually arrives first; this is the net.
    if (perms() === null || permsReady() || checkFailed()) return;
    const waiting = STEPS().some((s) => permState(s.kind) === "waiting");
    const timer = window.setInterval(
      () => {
        if (!document.hidden) void checkPermissions();
      },
      waiting ? 1000 : 4000,
    );
    onCleanup(() => window.clearInterval(timer));
  });

  const done = () => STEPS().filter((s) => permState(s.kind) === "on").length;
  /** The step to do now: the first one that isn't finished. */
  const current = () => STEPS().find((s) => permState(s.kind) !== "on")?.kind;

  const hint = (kind: PermKind, state: PermState): string | null => {
    if (state === "waiting") {
      return kind === "screen"
        ? t("System Settings is open. Switch Vuoom on in the list, then choose Quit & Reopen when macOS offers it.")
        : t("System Settings is open. Switch Vuoom on in the list. Vuoom comes back by itself.");
    }
    if (state === "restart") return t("Switched on. macOS applies it the next time Vuoom starts.");
    return null;
  };

  return (
    <Show when={checkFailed() || (perms() !== null && !permsReady())}>
      <section class="perm-setup" aria-label={t("Permissions")}>
        <header class="perm-setup-head">
          <div class="perm-setup-title">
            <strong>
              {prefs.macPermsGranted()
                ? t("macOS needs these switched on again")
                : t("Two switches, then you can record")}
            </strong>
            <small>
              {prefs.macPermsGranted()
                ? t("Vuoom was updated, and macOS treats the new version as a new app.")
                : t("macOS asks before any app may record the screen. It takes a minute, once.")}
            </small>
          </div>
          <Show when={perms() !== null}>
            <span class="perm-setup-count tabular-nums" role="status">
              {t("{done} of {total} done", { done: done(), total: STEPS().length })}
            </span>
          </Show>
        </header>

        <Show when={checkFailed()}>
          <Banner
            kind="error"
            action={
              <button type="button" class="btn sm" onClick={() => void checkPermissions()}>
                {t("Try again")}
              </button>
            }
          >
            {t("Couldn't check macOS permissions.")}
          </Banner>
        </Show>

        <Show when={perms() !== null}>
          <ol class="perm-steps">
            <For each={STEPS()}>
              {(step, i) => {
                const state = () => permState(step.kind);
                const isCurrent = () => current() === step.kind;
                return (
                  <li class="perm-step" classList={{ done: state() === "on", current: isCurrent() }}>
                    <span class="perm-step-mark" aria-hidden="true">
                      <Show when={state() === "on"} fallback={<span class="tabular-nums">{i() + 1}</span>}>
                        <Icon name="check" size={13} />
                      </Show>
                    </span>
                    <div class="perm-step-text">
                      <strong>{step.title}</strong>
                      <small>{hint(step.kind, state()) ?? step.why}</small>
                      <Show when={askFailed() === step.kind}>
                        <small class="perm-step-error" role="alert">
                          {t("Couldn't open macOS permission settings.")}
                        </small>
                      </Show>
                    </div>
                    <Show when={state() === "on"}>
                      <span class="perm-step-on">{t("On")}</span>
                    </Show>
                    <Show when={state() === "restart"}>
                      <button type="button" class="btn sm primary" onClick={() => void restartForPermissions()}>
                        {t("Restart Vuoom")}
                      </button>
                    </Show>
                    <Show when={state() === "off" || state() === "waiting"}>
                      <button
                        type="button"
                        class="btn sm"
                        classList={{ primary: isCurrent() && state() === "off" }}
                        disabled={opening() !== null}
                        aria-label={t("Turn on {permission}", { permission: step.title })}
                        onClick={() => void requestPermission(step.kind)}
                      >
                        {opening() === step.kind
                          ? t("Opening…")
                          : state() === "waiting"
                            ? t("Open Settings again")
                            : t("Turn on")}
                      </button>
                    </Show>
                  </li>
                );
              }}
            </For>
          </ol>
        </Show>
      </section>
    </Show>
  );
}
