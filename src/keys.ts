// Which key was pressed, and whether it was meant for a field. Shortcuts are written with
// the key names of a US keyboard ("KeyZ", "Comma", as in KeyboardEvent.code).

/** Punctuation that shortcuts use, by the character it types. */
const PUNCTUATION: Record<string, string> = {
  ",": "Comma",
  ".": "Period",
  "[": "BracketLeft",
  "]": "BracketRight",
};

/**
 * The key a shortcut is matched on. The letter printed on the key decides, not its place:
 * Ctrl+Z is the Z key on a German or a French keyboard too. A key that types no Latin letter
 * (a Russian or Greek layout, Chinese input) is known by its place, as on a US keyboard.
 */
export function shortcutCode(e: Pick<KeyboardEvent, "key" | "code">): string {
  if (/^[a-z]$/i.test(e.key)) return `Key${e.key.toUpperCase()}`;
  if (PUNCTUATION[e.key]) return PUNCTUATION[e.key];
  // A letter key of the US layout that types a sign here is that sign, not the letter.
  if (/^Key[A-Z]$/.test(e.code) && /^[!-~]$/.test(e.key)) return "";
  return e.code;
}

/** Inputs nobody types into: a slider, a color picker, a check box. */
const NOT_TYPED = new Set(["range", "color", "checkbox", "radio", "button", "submit", "reset", "file", "image"]);

/** Whether `target` is somewhere text is typed. After a slider or a color picker was used it
 *  keeps the focus, and shortcuts have to go on working. */
export function inTextField(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  const field = target.closest("input, textarea, select, [contenteditable=true]");
  if (!field) return false;
  return !(field instanceof HTMLInputElement && NOT_TYPED.has(field.type));
}

const SLIDER_KEYS = new Set([
  "ArrowLeft",
  "ArrowRight",
  "ArrowUp",
  "ArrowDown",
  "Home",
  "End",
  "PageUp",
  "PageDown",
]);

/** Whether the focused control uses this key itself: a slider its arrows, a color picker the
 *  keys that open it. */
export function controlTakesKey(e: KeyboardEvent): boolean {
  if (!(e.target instanceof HTMLInputElement)) return false;
  if (e.target.type === "range") return SLIDER_KEYS.has(e.key);
  return e.target.type === "color" && (e.key === "Enter" || e.key === " ") && e.target.matches(":focus-visible");
}

/** A number as people type it: "1.5", "1,5", "1.5s", "30%" or a time like "1:05.5". Null when
 *  it isn't one. */
export function parseTyped(raw: string): number | null {
  const time = /^\s*(\d+):(\d{1,2}(?:[.,]\d+)?)\s*$/.exec(raw);
  if (time) return Number(time[1]) * 60 + Number(time[2].replace(",", "."));
  const number = /[+-]?\d*[.,]?\d+|[+-]?\d+[.,]?/.exec(raw.trim());
  if (!number) return null;
  const n = Number(number[0].replace(",", "."));
  return Number.isFinite(n) ? n : null;
}
