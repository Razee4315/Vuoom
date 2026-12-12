# 17, Tungsten Darkroom Redesign (2026-11-25)

Co-designed with GPT-6.2 Sol and executed across `website/`, superseding `docs/15-paper-cut-redesign.md`.

## 1. Visual Direction
- **Identity**: *Tungsten Darkroom* (dark mode `#110F0E`) and *Daylight Archival Studio* (`#F4F0E8` toggleable via header lighting control and persisted in `localStorage['vuoom-theme']`).
- **Palette**: Smoked obsidian glass, blackened aluminum, archival warm stone, 1px specular top-edge rims (`--rim`), Vuoom Record Crimson (`#E5484D` / `#C62F38`), warm tungsten accent (`#E4A45F`), and emerald status (`#4FB37F`). Zero purple anywhere.
- **Typography**: `Bricolage Grotesque Variable` display, `Geist Variable` body & controls, `Geist Mono Variable` timecodes, specs, and byte readouts.
- **Real Product Proof Only**: Replaced legacy mock-bar editor screenshots with genuine `take-flat.png`, `take-zoom.png`, `screenshot-home.png`, and real video reels (`demo.mp4`, `github.mp4`, `voice.mp4`, `launch.mp4`).

## 2. Bespoke Tactile Cut-Paper Graphics (`website/tools/`)
13 cohesive screen-recording cut-paper graphics, minimalist wallpapers, and theme-matched backdrop plates generated via `codex exec -m gpt-6.2-astra` `image_gen` (`tools/manifest.mjs`, `tools/generate.mjs`) and audited/trimmed/encoded to WebP (`tools/process.py` -> `src/assets/studio/*.webp`), including three pixel-aligned `-i` edit chains (`hero-bg-dark` -> `hero-bg-light`, `graphic-zoom-rest` -> `graphic-zoom-active`, and `closing-bg-dark` -> `closing-bg-light`).

## 3. Homepage

1. **Keyboard hero** fills the viewport with the [recording shortcut keyboard](hero-artwork.md). The red R key and Watch demo open the 42-second promo.
2. **Auto-zoom in action** shows the browser recording once. Frame and background controls share that player. The narrated clip remains on the captions feature page.
3. **FAQ** contains three short answers and a file size estimator that visitors can expand.
4. **Downloads** links directly to both installers. The homepage footer keeps essential links, and interior pages retain the full sitemap.

## 4. Multi-Platform v2.2.0 Coverage
Updated copy, download routing (`lib/github.ts`, `scripts/download.ts`, `pages/download.astro`), schema, FAQ, and comparisons for **Windows 10/11** (`.exe`/`.msi`) and **macOS 14+ Apple Silicon** (`.dmg`).
