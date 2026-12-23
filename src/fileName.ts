// Turning a project's name into a file name every system takes.

/** Names Windows keeps for devices, with or without an ending ("CON", "nul.mp4"). */
const RESERVED = /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i;
/** Long enough to recognize a title by, short enough to leave room for the folder and the
 *  ending: a path has 260 characters, a name on a Mac 255 bytes. */
const MAX_CHARS = 80;
const MAX_BYTES = 180;

/** `name` without the signs a file name can't have, or "vuoom" when nothing is left. */
export function fileStem(name: string): string {
  let chars = Array.from(
    Array.from(name, (ch) => (ch.charCodeAt(0) < 32 ? "-" : ch))
      .join("")
      .replace(/[<>:"/\\|?*]+/g, "-")
      .replace(/\s+/g, " ")
      .trim()
      .replace(/^[.-]+/, ""),
  ).slice(0, MAX_CHARS);
  const bytes = new TextEncoder();
  while (bytes.encode(chars.join("")).length > MAX_BYTES) chars = chars.slice(0, -1);
  // Windows drops dots and spaces at the end, and the file would then not be found.
  const stem = chars.join("").replace(/[.\s-]+$/, "");
  if (!stem) return "vuoom";
  return RESERVED.test(stem) ? `_${stem}` : stem;
}
