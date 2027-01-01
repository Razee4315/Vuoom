// How well a command answers what was typed in Ctrl+K. Lower is better, -1 is no match.

/** The letters of `q` in order somewhere in `text`, close together. */
function letters(text: string, q: string): number {
  let ti = 0;
  let gaps = 0;
  for (const ch of q) {
    const at = text.indexOf(ch, ti);
    if (at < 0) return -1;
    gaps += at - ti;
    ti = at + 1;
  }
  // Scattered letters across the whole label are noise, not a match.
  return gaps <= q.length * 2 ? 1000 + gaps : -1;
}

/** `label` as it is shown, then `words`, the other names people have for it ("split" for a
 *  cut), and only then letters that happen to be in the label. */
export function matchScore(label: string, group: string, words: string, query: string): number {
  const q = query.trim().toLowerCase();
  if (!q) return 0;
  for (const text of [label.toLowerCase(), `${group} ${label}`.toLowerCase()]) {
    const at = text.indexOf(q);
    if (at >= 0) return at;
  }
  const names = words.toLowerCase().split(/\s+/);
  if (q.split(/\s+/).every((typed) => names.some((name) => name.startsWith(typed)))) return 500;
  const loose = [label, `${group} ${label}`].map((text) => letters(text.toLowerCase(), q)).filter((s) => s >= 0);
  return loose.length > 0 ? Math.min(...loose) : -1;
}
