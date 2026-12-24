<div align="center">

<img src=".github/assets/logo.png" alt="Vuoom logo" width="110" />

# Vuoom

**Screen recordings that zoom where it matters.**

A **free, open-source screen recorder for Windows and macOS** with cinematic **auto-zoom**.
Record your screen, the camera glides into the action, and you export a small,
crisp **demo GIF or MP4** ready for your GitHub README, changelog, Slack, or
product post. No account, no watermark, no subscription.

<a href="https://apps.microsoft.com/detail/9P3LZBNTXNVW?referrer=appbadge&cid=github-readme"><picture><source media="(prefers-color-scheme: dark)" srcset="https://get.microsoft.com/images/en-us%20light.svg"><img src="https://get.microsoft.com/images/en-us%20dark.svg" alt="Download Vuoom from the Microsoft Store" width="205"></picture></a>

**[Download from GitHub](https://github.com/Razee4315/Vuoom/releases/latest)** (Windows and macOS) · **[Website](https://razee4315.github.io/Vuoom/)** · **[Guide](https://razee4315.github.io/Vuoom/guide/)**

[![Latest release](https://img.shields.io/github/v/release/Razee4315/Vuoom?label=download&color=e5484d)](https://github.com/Razee4315/Vuoom/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Razee4315/Vuoom/total?color=2ea44f)](https://github.com/Razee4315/Vuoom/releases)
[![CI](https://img.shields.io/badge/CI-Windows%20checks-0078d4)](https://github.com/Razee4315/Vuoom/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](./LICENSE)
![Platform: Windows 10/11 and macOS 14+](https://img.shields.io/badge/platform-Windows%2010%2F11%20%7C%20macOS%2014%2B-0078d4)

<img src=".github/assets/demo-zoom.webp" alt="Two clicks in a shop dashboard, and the picture zooms to each one by itself. Free, open source, stays on your computer, no watermark, no subscription." width="820" />

</div>

---

## Why Vuoom?

A flat recording of your whole screen makes UI text tiny and the "wow" moment
invisible. The tools that fix this, the ones that smoothly zoom into each click
like a little camera operator (Screen Studio and friends), are **Mac-only, paid,
or both**. Vuoom is that experience as a free Screen Studio alternative for
Windows, in a small native app:

**Record, zoom happens where you point, cut the dead air, export a GIF or MP4
you can paste anywhere.**

## A studio, not a toolbar

<img src=".github/assets/screenshot-editor.png" alt="The Vuoom editor: zoom blocks, annotation lanes, speed regions and cuts on one timeline" width="820" />

The interface is a quiet workspace built from floating panels you control:

- **Tools stay visible.** Choose a tool by name on the left. Toggle the inspector
  with `Ctrl+2` or the timeline with `Ctrl+3`. Drag their dividers to resize them
  or press `Ctrl+0` to reset the layout.
- **Edit one thing at a time.** The **Video** tab groups frame and background,
  zoom and timing, audio and captions, mouse and keyboard, and camera settings.
  Use `Ctrl+F` to find a setting. Choose a tool or a timeline item to see its
  controls in **Selection**.
- **Search every action** with `Ctrl+K`, right-click anything for its menu, and
  hover any control to see its shortcut.
- **Choose a capture area.** Select Region, Full screen or Window. Open **Options**
  to adjust frame rate, zoom strength and countdown.

| | |
|---|---|
| <img src=".github/assets/screenshot-home.png" alt="Vuoom home with recovery and recents" /> | <img src=".github/assets/screenshot-record.png" alt="Picking a region to record" /> |
| **Home that starts the right take.** Region, full screen or window, with device controls and recording options. Recovery and recent projects appear below. | **Frame the recording.** Select an area, check its size and press Record. |
| <img src=".github/assets/screenshot-export.png" alt="The export card with GIF and MP4 presets" /> | <img src=".github/assets/screenshot-editor-light.png" alt="The editor in the light theme" /> |
| **Export without a wizard.** Format cards, presets, sliders, an honest size estimate and a fit-under-N-MB helper, then copy or reveal. | **Five themes, re-tuned.** Black and white first, plus Graphite, Paper and Midnight. No purple anywhere. |

## Features

- 🎥 **Native capture**: Windows Graphics Capture at full resolution: a region
  (free or 16:9 / 9:16 / 1:1 / 4:5), a whole display, or a single app window,
  on any monitor, with pause/resume. Capture is paced at the compositor to the
  frame rate you pick (24 / 30 / 60 fps), so a 144 Hz screen doesn't burn CPU on
  frames nobody needs.
- 🖱️ **A smooth pointer**: record without the real cursor and Vuoom draws a
  clean one from your movements, gliding (jitter smoothed out with no lag),
  pressing on every click, sized so it stays legible in a small GIF,
  scaling with the zoom like the real thing, and (if you like) fading away
  while it rests, back just before it moves.
- 🎙️ **Narration and system sound**: record your microphone, everything the
  computer plays, or both, each as its own track with a live level meter while
  you frame the shot. Audio is timed by the same clock as the frames, so it
  stays in sync through every cut and speed-up; sped-up stretches play silent.
  Waveforms sit on the timeline, with volume and mute per track, and MP4
  exports carry an AAC soundtrack.
- 🎥 **You, in the corner**: record your webcam alongside the screen and it
  appears as a bubble you can move to any corner, resize, reshape (circle,
  rounded square, 16:9) and mirror after the fact. The record HUD previews it
  live, right where it will sit.
- 🧹 **Studio-clean narration**: one switch removes fan noise, hum and hiss
  (RNNoise), another evens out a voice that drifts toward and away from the
  mic, with peaks held safely under clipping. Both work on a copy, so the
  original recording is always one click away.
- 💬 **Captions, made offline**: one click turns your narration into captions,
  on your own computer (whisper.cpp; the speech model downloads once, nothing is
  uploaded). They show in the preview and in every GIF and MP4, bottom or top, at
  the size you pick; fix any word in the inspector, drag a caption's bar to
  retime it, and save an `.srt` file timed to your export for YouTube and other
  players.
- 🗜️ **Recordings that stay small**: frames are stored losslessly as LZ4
  compressed XOR deltas with periodic keyframes, typically 20x+ smaller than raw
  pixels, streamed to disk as you record so length is bounded by your drive and
  a crash never loses the take.
- 🔍 **Cinematic zoom**: press `Ctrl+Shift+Z` while recording to glide the camera
  into your cursor (and again to pull back out). Critically damped spring motion,
  never a hard cut. In the editor every zoom is aimable (follow the cursor or lock
  a crosshair), has a feel (Smooth / Snappy / Slow), and **Auto zooms** can
  re-plan them from your clicks at any strength. Every zoom and pan carries a
  touch of motion blur, like a camera shutter, so even a 30 fps GIF glides.
- 🎞️ **A real editor, not a video NLE**: timeline with named, colour-coded tracks,
  magnetic snapping, trim handles (or `I` / `O`), cuts, speed-ups, **Skim idle**
  (2 to 8x on dead stretches), timeline zoom, undo/redo across everything.
- ✂️ **Visual crop**: drag a crop rectangle right on the video with aspect locks
  and rule-of-thirds guides, or pick a centered preset.
- ✏️ **Annotations**: text you type right on the video (six display fonts,
  bold/italic, several lines, legible plate), a freehand **pen and marker**,
  straight or **curved arrows**, lines, **numbered steps**, boxes, ellipses,
  highlights, a **spotlight** that dims everything else, and **hide masks** (black
  or pixelated) that stay on what they cover through a zoom, each with its own
  timeline bar, colour, opacity, fade in / fade out and stacking order.
- 👆 **Demo polish**: click ripples, a keystroke overlay that shows shortcuts
  (never plain typing), and Subtle / Studio frame presets on seven backdrops.
- 📦 **Export GIF or MP4**: optimized GIF with a live size estimate and a
  fit-under-N-MB helper, or H.264 MP4 up to 60 fps encoded by Windows on your
  GPU (NVENC / Quick Sync / AMF) when available. One-click **Copy** pastes the
  file anywhere.
- 💾 **Projects and crash recovery**: save a `.vuoom` project in seconds (the
  compressed frames are copied, not re-encoded), reopen it from the recents grid,
  and recover the last unsaved take after a crash. Need another go? **Add a take**
  and it joins the same timeline.
- 🌏 **English and 简体中文**: the whole app, picked up from Windows or set in Settings.
- 🎨 **Five themes**, reduced-motion mode, and zero purple.
- 🪶 **Lightweight**: Tauri + Rust, not Electron. The webview is just the
  cockpit; capture, compositing (wgpu) and encoding run natively.

## Quick start

1. On Windows, get Vuoom from the
   **[Microsoft Store](https://apps.microsoft.com/detail/9P3LZBNTXNVW)**: it is
   signed by Microsoft and the Store keeps it up to date (Windows 10 version 2004
   or later). Or **[download](https://github.com/Razee4315/Vuoom/releases/latest)**
   the `.exe` or `.msi` installer, or the `.dmg` for macOS.
   > The files on GitHub are not yet code-signed: SmartScreen will warn. Click
   > *More info, then Run anyway*.
2. Press **Record**, frame your shot, turn on the microphone if you want to
   narrate, hit **Start**.
3. While recording: `Ctrl+Shift+Z` to zoom in/out, **Pause** if you need a
   beat, `Ctrl+Shift+X` to stop.
4. Trim the ends, cut the fumbles, skim the idle parts, drop a text label or
   arrow, toggle click ripples.
5. **Export** as an MP4 video to keep sound, or choose a silent GIF or WebP
   animation. Open **Advanced options** to set frame rate, width and quality
   or fit an animation under a file size limit.

## Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+Shift+R` | Start the record flow |
| `Ctrl+Shift+Z` | Zoom in / out at the cursor (while recording) |
| `Ctrl+Shift+X` | Stop recording (global) |
| `Ctrl+K` | Search every action |
| `Space` | Play / pause |
| `←` / `→` | Scrub the playhead (`Shift` = 1s jumps, `Home`/`End` = trim bounds) |
| `I` / `O` | Trim start / end at the playhead (`Shift` clears) |
| `Z` / `X` / `C` | Insert a zoom / speed-up / cut at the playhead |
| `V` `T` `A` `N` `P` `S` `H` `L` `M` | Select, Text, Arrow, Step, Pen, Shape, Highlight, Spotlight, Hide |
| `Shift` while drawing | Arrows at 45 degree steps, square shapes |
| Arrow keys | Nudge the selected annotation (`Shift` = bigger steps) |
| `Ctrl+Z` / `Ctrl+Y` | Undo / redo any edit |
| `Ctrl+D` / `Ctrl+C` / `Ctrl+V` | Duplicate / copy / paste annotations |
| `Ctrl+]` / `Ctrl+[` | Bring forward / send backward (`Shift` = front / back) |
| `Delete` | Remove the selected annotation, zoom, speed-up, or cut |
| `Ctrl+2` / `Ctrl+3` | Show or hide the inspector / timeline |
| `Ctrl+0` | Reset the layout |
| `Ctrl+S` / `Ctrl+O` | Save / open a project |
| `Ctrl+Shift+S` | Save the project under a new name |
| `Ctrl+E` | Export MP4, GIF or WebP |
| `Ctrl+,` | Settings |
| `?` | Keyboard cheat sheet |

## How it's built

```
SolidJS + Vite (editor UI)  <-WebSocket preview-  Rust engine
                                                  |- vuoom-capture   Windows Graphics Capture (any monitor)
                                                  |- vuoom-audio     mic + system sound (WASAPI), edit-aware mixer
                                                  |- vuoom-input     global input log (QPC-stamped)
                                                  |- vuoom-zoom      auto-zoom planner + spring camera
                                                  |- vuoom-render    wgpu compositor (zoom, text, shapes, overlays)
                                                  |- vuoom-encode    GIF encoding + size estimation
                                                  |- vuoom-project   .vuoom project model (undo-able edits)
                                                  `- app shell       MP4 (Media Foundation), disk-backed
                                                                     frame store + crash recovery
```

The same `render(t)` path drives scrubbing **and** export, so what you preview
is exactly what ships. While recording, frames stream straight to disk as
compressed deltas: clip length is bounded by your drive, not your RAM. The UI is
a SolidJS app whose state lives in one editor store (`src/editor/`) that the
components in `src/components/` render. Design docs live in
[`docs/`](./docs), including the [redesign blueprint](docs/AUDIT-AND-REDESIGN.md).

## macOS

Vuoom runs natively on Macs with Apple Silicon and macOS 14 or later: ScreenCaptureKit
capture at full Retina resolution, a Quartz event tap for clicks and hotkeys, AVFoundation
for the webcam and MP4 export (hardware H.264), Metal for the compositor and for offline
captions. Shortcuts use Command (`⌘K`, `⌘E`, `⇧⌘Z` to zoom while recording, `⇧⌘X` to stop).

The first time, macOS asks for **Screen Recording** (needed for every take; quit and reopen
Vuoom after allowing it) and **Accessibility** (lets auto zoom see your clicks and keeps the
hotkeys from reaching the app you record). The Home screen shows what is still missing,
with a button for each. Builds that aren't notarized need a right-click > Open the first
time. Porting notes: [`docs/19-macOS-Port-Plan.md`](docs/19-macOS-Port-Plan.md).

## Building from source

```sh
pnpm install
pnpm tauri dev      # run locally
pnpm tauri build    # produce installers (.msi/.exe on Windows, .app/.dmg on a Mac)
```

On a Mac you need the Xcode command line tools, CMake (`brew install cmake`, for
whisper.cpp), Rust and pnpm.

### Working on the UI without building Rust

The frontend ships with a browser mock of the engine, so you can run the whole
interface in a plain browser (handy on low-end machines):

```sh
pnpm dev            # then open the printed localhost URL with ?mock=1
```

Useful mock URL flags: `?mock=1` (force the mock), `&demo=1` (load a sample
take), `&export=1` (open export), `&record=1` (jump to the region selector),
`&theme=graphite` (force a theme), `&lang=zh-CN` (force the language). The mock is dev-only; the packaged app never
uses it.

Releases are built and published by [GitHub Actions](.github/workflows/release.yml)
on every push to `main`; CI runs typecheck, Biome, clippy (deny warnings), and
the full Rust test suite.

## License

[Apache-2.0](./LICENSE). Free for everyone, forever. That's the point.
