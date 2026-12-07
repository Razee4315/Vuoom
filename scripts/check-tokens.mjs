#!/usr/bin/env node
// Token hygiene guardrail (zero dependencies): every color, shadow tint, and scrim outside
// src/styles/tokens.css must come from a design token, so the 6 palettes stay the single
// source of truth. Scans src/styles/*.css (except tokens.css) and src/RecordOverlay.css for:
//   - raw hex colors (#fff, #c62f38, #11223344) in declaration values
//   - raw rgb()/rgba()/hsl()/hsla() color functions in declaration values
//   - !important (cascade order comes from @layer, never from !important)
//   - backdrop-filter (no blur tax over live <canvas> video)
//   - 100vmax (no viewport-sized spread shadows; use bounded dim rectangles)
// Usage: node scripts/check-tokens.mjs   (exit code 1 when any regression is found)

import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const stylesDir = join(root, "src", "styles");

const files = [
  ...readdirSync(stylesDir)
    .filter((f) => f.endsWith(".css") && f !== "tokens.css")
    .sort()
    .map((f) => join(stylesDir, f)),
  join(root, "src", "RecordOverlay.css"),
];

/** Blank out comments while keeping offsets (and therefore line numbers) intact. */
const stripComments = (css) => css.replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, " "));

const lineAt = (text, index) => {
  let line = 1;
  for (let i = 0; i < index; i++) if (text.charCodeAt(i) === 10) line++;
  return line;
};

const VALUE_RULES = [
  { name: "raw hex color", re: /#[0-9a-fA-F]{3,8}\b/g },
  { name: "raw rgb()/hsl() color", re: /\b(?:rgba?|hsla?)\s*\(/g },
];
const ANYWHERE_RULES = [
  { name: "!important", re: /!\s*important\b/gi },
  { name: "backdrop-filter", re: /(?:-webkit-)?backdrop-filter\s*:/gi },
  { name: "100vmax spread", re: /\b100vmax\b/gi },
];

const problems = [];
for (const file of files) {
  let raw;
  try {
    raw = readFileSync(file, "utf8");
  } catch {
    continue; // a missing optional stylesheet is not a regression
  }
  const css = stripComments(raw);
  const rel = relative(root, file).replaceAll("\\", "/");

  // Declarations only (prop: value;), so selectors like #root or :hover never match.
  const decl = /([a-zA-Z-]+)\s*:\s*([^;{}]+);/g;
  for (let m = decl.exec(css); m; m = decl.exec(css)) {
    const valueStart = m.index + m[0].indexOf(m[2], m[1].length);
    for (const rule of VALUE_RULES) {
      rule.re.lastIndex = 0;
      for (let v = rule.re.exec(m[2]); v; v = rule.re.exec(m[2])) {
        const at = valueStart + v.index;
        problems.push({ rel, line: lineAt(css, at), rule: rule.name, text: `${m[1]}: ${m[2].trim().replace(/\s+/g, " ")}` });
      }
    }
  }
  for (const rule of ANYWHERE_RULES) {
    rule.re.lastIndex = 0;
    for (let v = rule.re.exec(css); v; v = rule.re.exec(css)) {
      const line = lineAt(css, v.index);
      problems.push({ rel, line, rule: rule.name, text: raw.split("\n")[line - 1].trim() });
    }
  }
}

if (problems.length) {
  problems.sort((a, b) => a.rel.localeCompare(b.rel) || a.line - b.line);
  for (const p of problems) console.error(`${p.rel}:${p.line}  ${p.rule}  →  ${p.text}`);
  console.error(`\n✗ check-tokens: ${problems.length} token-hygiene regression(s) in ${files.length} stylesheets.`);
  console.error("  Use tokens from src/styles/tokens.css (see DESIGN_SYSTEM.md) instead.");
  process.exit(1);
}
console.log(`✓ check-tokens: ${files.length} stylesheets clean (no raw colors, !important, backdrop-filter, or 100vmax).`);
