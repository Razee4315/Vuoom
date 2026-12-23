# Vuoom website rules

## Stack
Astro 7 static, no framework, no animation library. Fonts via @fontsource-variable (Geist).
Deployed to GitHub Pages by `.github/workflows/pages.yml` on every push to `main` that touches `website/`.
Base path: `/Vuoom/` (see astro.config.mjs).

## Docs
Design and motion: `docs/02-design.md` · Copy and SEO: `docs/10-content.md` · Decisions: `docs/13-decision-log.md`

## Rules
1. Colours come from `src/styles/tokens.css` and `src/take/palette.ts`.
2. The browser does the scrolling. No scroll-driven zooms, no motion blur (docs/02-design.md, Motion).
3. Every animation has a reduced-motion version, and nothing animates off screen.
4. Every interactive element has a visible `:focus-visible` state and a target of at least 24 by 24.
5. Internal links go through `url()` from `src/lib/site.ts` so the base path is respected.
6. Copy: no em dashes, "pointer" not cursor, one line per idea, only features that ship.
7. Never publish a recording that shows someone's own browser, files or accounts.
8. Never claim a test passed without running it.
