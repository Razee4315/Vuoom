# 17, Tungsten Darkroom Redesign (2026-11-25)

Co-designed with GPT-6.2 Sol and executed across `website/`, superseding `docs/15-paper-cut-redesign.md`.

## 1. Visual Direction
- **Identity**: *Tungsten Darkroom* (default darkroom `#110F0E`) and *Daylight Archival Studio* (`#F4F0E8` toggleable via header lighting control and persisted in `localStorage['vuoom-theme']`).
- **Palette**: Smoked obsidian glass, blackened aluminum, archival warm stone, 1px specular top-edge rims (`--rim`), Vuoom Record Crimson (`#E5484D` / `#C62F38`), warm tungsten accent (`#E4A45F`), and emerald status (`#4FB37F`). Zero purple anywhere.
- **Typography**: `Bricolage Grotesque Variable` display, `Geist Variable` body & controls, `Geist Mono Variable` timecodes, specs, and byte readouts.
- **Real Product Proof Only**: Replaced legacy mock-bar editor screenshots with genuine `take-flat.png`, `take-zoom.png`, `screenshot-home.png`, and real video reels (`demo.mp4`, `github.mp4`, `voice.mp4`, `launch.mp4`).

## 2. Bespoke Tactile Cut-Paper Graphics (`website/tools/`)
13 cohesive screen-recording cut-paper graphics, minimalist wallpapers, and theme-matched backdrop plates generated via `codex exec -m gpt-6.2-astra` `image_gen` (`tools/manifest.mjs`, `tools/generate.mjs`) and audited/trimmed/encoded to WebP (`tools/process.py` -> `src/assets/studio/*.webp`), including three pixel-aligned `-i` edit chains (`hero-bg-dark` -> `hero-bg-light`, `graphic-zoom-rest` -> `graphic-zoom-active`, and `closing-bg-dark` -> `closing-bg-light`).

## 3. Homepage designs

Minimal opens in Daylight and uses the [recording shortcut keyboard](hero-artwork.md) with a centered headline, a real screen capture and a short path to the installers. The red R key and Watch demo play the 42-second product demo. The footer links to all three designs. Computer and Astronaut keep the interactive studio described below.
1. **Homepage hero** uses a [recording computer or spacewalk](hero-artwork.md), selected in the footer, as the subject for an interactive camera demo. Visitors can click to zoom, use the keyboard, scrub or play a short example, and open the same product demo.
2. **Capability ribbon** links to the shipped features and stays still at rest.
3. **Dark Cinema Screening Room (`ScreeningRoom.astro` / `screening-room.ts`)**: Centered dark theater switching between `github.mp4` and `voice.mp4` (`preload="none"` at rest).
4. **Gallery Studio Finisher (`StudioFinisher.astro` / `studio-finisher.ts`)**: Clean frameless preview card wrapping dark `<Video name="github" deferSource />` inside `None`/`Subtle`/`Studio` frames and 4 balanced wallpapers (`Crimson`, `Sage`, `Paper`, `Obsidian`) alongside `graphic-timeline`.
5. **Streamlined Voice Cleanup + Export Estimator (`AudioCaptionsPanel.astro`, `ExportEstimator.astro`)**: Ambient RNNoise noise-floor waveform + Web Audio toggle (`graphic-soundwave`), cycling live subtitle strip, and preset-calibrated GIF/MP4 byte calculator (`graphic-export`) with `Fit under 10 MB`.
6. **GSAP Motion Choreography (`motion.ts`)**: Scroll-triggered `[data-reveal]` / `[data-reveal-stagger]` reveals and subtle scrubbed depth parallax under `gsap.matchMedia()`.

## 4. Multi-Platform v2.2.0 Coverage
Updated copy, download routing (`lib/github.ts`, `scripts/download.ts`, `pages/download.astro`), schema, FAQ, and comparisons for **Windows 10/11** (`.exe`/`.msi`) and **macOS 14+ Apple Silicon** (`.dmg`).
