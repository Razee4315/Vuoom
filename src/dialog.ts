import { onCleanup } from "solid-js";

// Modal accessibility: manages background .app inert/aria-hidden state via a reference count,
// tags dialogs role="dialog"/aria-modal, traps Tab/Shift+Tab focus, closes on Esc, and safely
// restores focus when a dialog unmounts.
export const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

let openModalCount = 0;
/** The dialogs that are open, the one on top last. */
const dialogs: HTMLElement[] = [];

function setAppInert(inert: boolean): void {
  const app = document.querySelector<HTMLElement>(".app");
  if (!app) return;
  app.inert = inert;
  if (inert) app.setAttribute("aria-hidden", "true");
  else app.removeAttribute("aria-hidden");
}

/** Increment the modal/overlay inert lock on .app and return an idempotent release fn. */
export function lockAppInert(): () => void {
  let unlocked = false;
  openModalCount++;
  if (openModalCount === 1) setAppInert(true);
  return () => {
    if (unlocked) return;
    unlocked = true;
    openModalCount = Math.max(0, openModalCount - 1);
    if (openModalCount === 0) setAppInert(false);
  };
}

export function dialogA11y(
  el: HTMLElement,
  label: string,
  onClose: () => void,
  opts?: { initialFocus?: () => HTMLElement | null },
) {
  el.setAttribute("role", "dialog");
  el.setAttribute("aria-modal", "true");
  el.setAttribute("aria-label", label);
  if (!el.hasAttribute("tabindex")) el.tabIndex = -1;
  const opener = document.activeElement as HTMLElement | null;
  const unlockInert = lockAppInert();
  const items = () =>
    Array.from(el.querySelectorAll<HTMLElement>(FOCUSABLE)).filter((n) => n.offsetParent !== null);
  queueMicrotask(() => (opts?.initialFocus?.() ?? items()[0] ?? el).focus());
  const onKey = (e: KeyboardEvent) => {
    if (e.isComposing) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      onClose();
      return;
    }
    if (e.key !== "Tab") return;
    const f = items();
    if (f.length === 0) {
      e.preventDefault();
      el.focus();
      return;
    }
    const first = f[0];
    const last = f[f.length - 1];
    const active = document.activeElement;
    if (!el.contains(active)) {
      e.preventDefault();
      (e.shiftKey ? last : first).focus();
      return;
    }
    if (e.shiftKey && (active === first || active === el)) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && active === last) {
      e.preventDefault();
      first.focus();
    }
  };
  // A button that goes away while it has the focus (Clear, once it is confirmed) leaves the
  // focus on the page, outside the dialog: Esc and Tab still belong to the one on top.
  const onStrayKey = (e: KeyboardEvent) => {
    const nowhere = e.target === document.body || e.target === document.documentElement;
    if (nowhere && dialogs.at(-1) === el) onKey(e);
  };
  dialogs.push(el);
  el.addEventListener("keydown", onKey);
  document.addEventListener("keydown", onStrayKey);
  onCleanup(() => {
    dialogs.splice(dialogs.indexOf(el), 1);
    el.removeEventListener("keydown", onKey);
    document.removeEventListener("keydown", onStrayKey);
    unlockInert();
    queueMicrotask(() => {
      if (openModalCount > 0) return;
      if (opener?.isConnected && opener.offsetParent !== null) {
        opener.focus();
      } else {
        document
          .querySelector<HTMLElement>(".app button:not([disabled]), .app input:not([disabled])")
          ?.focus();
      }
    });
  });
}
