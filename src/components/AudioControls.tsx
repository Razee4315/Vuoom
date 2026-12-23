// Recording audio controls shared by Home, the record HUD, Settings and the live panel:
// the device list, the choice pushed to the engine, a live input meter, and the menu that
// picks a microphone and system sound.
import { createEffect, createMemo, createSignal, onCleanup, onMount, untrack, type JSX } from "solid-js";
import { invoke } from "../bridge";
import { friendlyError } from "../format";
import { t } from "../i18n";
import { Icon } from "../icons";
import { prefs } from "../prefs";
import type { AudioDevices } from "../types";
import { Menu, type MenuItem, toast } from "../ui";

const NO_DEVICES: AudioDevices = { inputs: [], has_output: false };
const [devices, setDevices] = createSignal<AudioDevices>(NO_DEVICES);
let devicesGen = 0;
let devicesCache: Promise<AudioDevices> | null = null;
const [audioLoadError, setAudioLoadError] = createSignal(false);
export { audioLoadError };

/** Microphones and system-sound availability (cached; `refresh` re-reads the system). */
export function loadAudioDevices(refresh = false): Promise<AudioDevices> {
  if (!devicesCache || refresh) {
    const gen = ++devicesGen;
    setAudioLoadError(false);
    devicesCache = invoke<AudioDevices>("list_audio_devices")
      .then((res) => {
        if (gen === devicesGen) setDevices(res);
        return res;
      })
      .catch(() => {
        if (gen === devicesGen) {
          setAudioLoadError(true);
          setDevices(NO_DEVICES);
        }
        return NO_DEVICES;
      });
  }
  return devicesCache;
}

export const retryAudioDevices = (): Promise<AudioDevices> => loadAudioDevices(true);

/** A signal holding the shared device list, refreshed on mount. */
export function createAudioDevices() {
  onMount(() => {
    void loadAudioDevices(true);
  });
  return devices;
}

/** The microphone to open: the chosen one, or while that isn't plugged in the default one
 *  (`null`), which is also what the menu shows then. */
const wantedMic = (): string | null => {
  const id = prefs.micDevice();
  const known = devices().inputs;
  return known.length > 0 && !known.some((d) => d.id === id) ? null : id;
};

/** Hand the current audio preferences to the engine for the next recording. */
export function pushAudioChoice(): void {
  void invoke("set_capture_audio", {
    mic: prefs.recordMic(),
    micDevice: wantedMic(),
    system: prefs.recordSystem(),
  }).catch(() => undefined);
}

/** A short label for what the next take will record. */
export function audioSummary(): string {
  const mic = prefs.recordMic();
  const sys = prefs.recordSystem();
  if (mic && sys) return t("Mic + system");
  if (mic) return t("Mic");
  if (sys) return t("System sound");
  return t("No audio");
}

/** Name of the chosen microphone, for tooltips. */
export function micName(devices: AudioDevices): string {
  const id = prefs.micDevice();
  const d = devices.inputs.find((x) => x.id === id) ?? devices.inputs.find((x) => x.is_default);
  return d?.name ?? t("Default microphone");
}

/** Menu entries: microphone off / each device, then system sound. */
export function audioMenuItems(devices: AudioDevices): MenuItem[] {
  const pickMic = (on: boolean, id: string | null) => {
    prefs.recordMic.set(on);
    if (on) prefs.micDevice.set(id);
    pushAudioChoice();
  };
  const current = prefs.micDevice();
  const knownCurrent = devices.inputs.some((d) => d.id === current);
  const items: MenuItem[] = [
    { heading: t("Microphone") },
    { label: t("Off"), icon: "micOff", checked: !prefs.recordMic(), onSelect: () => pickMic(false, null) },
  ];
  if (devices.inputs.length === 0) {
    items.push({
      label: t("Default microphone"),
      icon: "mic",
      checked: prefs.recordMic(),
      onSelect: () => pickMic(true, null),
    });
  }
  for (const d of devices.inputs) {
    const chosen = prefs.recordMic() && (current === d.id || (!knownCurrent && d.is_default));
    items.push({
      label: d.is_default ? t("{name} (default)", { name: d.name }) : d.name,
      icon: "mic",
      checked: chosen,
      onSelect: () => pickMic(true, d.is_default ? null : d.id),
    });
  }
  items.push({ heading: t("Computer sound") });
  items.push({
    label: t("Record system sound"),
    icon: "volume",
    checked: prefs.recordSystem(),
    disabled: devices.inputs.length > 0 && !devices.has_output,
    onSelect: () => {
      prefs.recordSystem.set(!prefs.recordSystem());
      pushAudioChoice();
    },
  });
  return items;
}

/**
 * Live input levels (0..1) polled from the engine while `active()` is true and at least one
 * audio source (microphone or system sound) is enabled, pausing completely when hidden and
 * scheduling the next non-overlapping poll only after each IPC completes.
 */
export function createLevels(active: () => boolean) {
  const [mic, setMic] = createSignal(0);
  const [system, setSystem] = createSignal(0);
  let timer: number | undefined;
  let runId = 0;

  const wantsPoll = () => active() && (prefs.recordMic() || prefs.recordSystem());

  const clear = () => {
    if (timer !== undefined) window.clearTimeout(timer);
    timer = undefined;
  };

  const schedule = (id: number) => {
    clear();
    if (id !== runId || !wantsPoll() || document.hidden) return;
    timer = window.setTimeout(() => void tick(id), 70);
  };

  const tick = async (id: number) => {
    timer = undefined;
    if (id !== runId || !wantsPoll() || document.hidden) return;
    try {
      const l = await invoke<{ mic: number; system: number }>("audio_levels");
      if (id === runId && wantsPoll() && !document.hidden) {
        setMic((m) => Math.max(l.mic, m * 0.72));
        setSystem((s) => Math.max(l.system, s * 0.72));
      }
    } catch {
      /* older engine: meters stay flat */
    } finally {
      schedule(id);
    }
  };

  const onVis = () => {
    if (!wantsPoll()) return;
    if (document.hidden) {
      runId++;
      clear();
    } else {
      runId++;
      schedule(runId);
    }
  };

  createEffect(() => {
    const on = wantsPoll();
    runId++;
    clear();
    if (on) {
      if (!document.hidden) schedule(runId);
    } else {
      setMic(0);
      setSystem(0);
    }
  });

  document.addEventListener("visibilitychange", onVis);
  onCleanup(() => {
    runId++;
    clear();
    document.removeEventListener("visibilitychange", onVis);
  });
  return { mic, system };
}

/** Run the engine's microphone check (a meter before recording) while `on()` is true. */
export function useMicCheck(on: () => boolean): void {
  const mic = createMemo(wantedMic);
  createEffect(() => {
    const active = on();
    const device = mic();
    // The take has to use the microphone the meter shows: the list may have changed (one was
    // plugged in or taken out) since the choice was handed over.
    if (active) untrack(pushAudioChoice);
    void invoke("set_mic_check", { on: active, device }).catch((e) => {
      // Said while there is still time to do something about it, not after a silent take.
      if (active) toast(friendlyError(`audio: ${String(e)}`), "error", 9000);
    });
  });
  onCleanup(() => {
    void invoke("set_mic_check", { on: false, device: null }).catch(() => undefined);
  });
}

/** A compact button that opens the audio menu, showing what the next take records. */
export function AudioPicker(props: { class?: string }): JSX.Element {
  const devices = createAudioDevices();
  const off = () => !prefs.recordMic() && !prefs.recordSystem();
  return (
    <Menu
      items={() => audioMenuItems(devices())}
      trigger={(m) => (
        <button
          type="button"
          class={`audio-picker ${props.class ?? ""}`}
          classList={{ on: m.open, off: off() }}
          ref={m.ref}
          data-tip={prefs.recordMic() ? micName(devices()) : t("Record your voice or the computer's sound")}
          onClick={() => {
            if (!m.open) void loadAudioDevices(true);
            m.toggle();
          }}
        >
          <Icon name={prefs.recordMic() ? "mic" : prefs.recordSystem() ? "volume" : "micOff"} size={14} />
          <span>{audioSummary()}</span>
          <Icon name="chevronDown" size={12} />
        </button>
      )}
    />
  );
}

/** A horizontal level bar: teal, warming to amber near the top and red when clipping.
 *  Purely visual feedback, so it's hidden from assistive technology. */
export function LevelMeter(props: { level: number; class?: string }): JSX.Element {
  const pct = () => Math.round(Math.min(1, Math.sqrt(Math.max(0, props.level))) * 100);
  return (
    <span
      class={`meter ${props.class ?? ""}`}
      classList={{ hot: props.level > 0.5, clip: props.level > 0.95 }}
      aria-hidden="true"
    >
      <span class="meter-fill" style={{ "--level": String(pct() / 100) }} />
    </span>
  );
}
