# Changelog

All notable changes to Vuoom. Newest first. Full notes for every version are on
[GitHub Releases](https://github.com/Razee4315/Vuoom/releases) and on the
[website](https://razee4315.github.io/Vuoom/changelog/).

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions
follow [Semantic Versioning](https://semver.org/). Vuoom updates itself from inside the app.

## [2.9.1] - 2026-12-25

### Changed
- **Saving a project again is quick.** Only what you changed is written; the recording is copied again only if it is a different one or the saved copy was touched.
- **Stepping backward through a 4K recording** is about ten times faster.
- **Long recordings stay smooth.** The preview, clips with many cuts and speed changes, and dragging one caption among thousands no longer slow down with the length.
- Noise removal skips a silent end instead of working through it, and the sample clip opens faster.
- The preview comes back at once if its connection drops, instead of after a second.

### Fixed
- **The 9:16, 1:1 and 4:5 recording shapes are those shapes.** On a landscape screen they gave a wide area instead, and dragging a fixed shape to the edge of the screen squashed it.
- **A recording goes on after a permission prompt, a locked screen or sleep.** The picture used to end for good if one lasted longer than five seconds.
- **Unsaved edits to an opened project survive a crash** or a restart, and are offered on Home like an unsaved take.
- Recovering a take keeps the voice and the camera after the last change on screen. A full disk no longer costs the whole narration.
- An export whose file is open in another program is saved beside it under a new name instead of being thrown away.
- An update that finished downloading asks about unsaved work before it installs, and can wait.
- Shortcuts follow the letters on your keyboard (German, French and others), and work after you used a slider or a color.
- Undo takes back what you did: drawing an arrow or moving a group is one step, two separate edits are two.
- Moving a group or a pen line against the edge of the picture keeps its shape. Arrow keys and **Ctrl+D** act on the whole group, and a right click keeps it.
- A click on a timeline block selects it, even if the hand isn't quite still.
- **Blocks on a long timeline have their true width.** On a two-hour clip every caption was drawn about 13 seconds wide, so its right edge was out of reach under the next ones.
- The timeline scrolls to what you just added or picked. A new cut, speed-up or caption could land out of sight, as if nothing had happened.
- **Ctrl+K** finds things by everyday names, like "split", "blur" or "volume", and has trimming, cropping and the pages of the Video panel.
- Text, arrows and captions added at the very end of a clip show up in the export.
- The last change in a window recording is kept when nothing moves after it, and a window that changes its size no longer stretches the picture.
- The computer's sound is followed to headphones that are plugged in during a recording.
- Colors are right when a fullscreen game is recorded with its display.
- A microphone or camera that isn't plugged in any more is replaced by the default one, as the menu shows, instead of leaving the take without voice.
- Recording again right after a long take starts on time, and works while an update downloads.
- A right click no longer throws away the area you framed or picks a window.
- A microphone or camera that Windows blocks says so, before the recording starts, and where to turn it on.
- Long window titles and names like "CON" no longer make an export fail.
- Saving under a new name gives the project that name. A recovered take no longer has the previous project's name.
- The title bar's text stays on one line in narrower windows.
- Typed numbers can use a comma, and times can be written as 1:05.
- Cancelling the speech model download works at once, and a damaged model is downloaded again.
- Saving captions asks before it replaces an .srt file.
- A project file from someone else has fewer ways to make Vuoom contact another computer.

## [2.9.0] - 2026-12-23

### Added
- **A Microsoft Store edition.** It installs beside the normal one and is updated by the Store. See `docs/20-Microsoft-Store.md`.
- Vuoom says what it is doing while you wait: opening and saving projects, finding devices, starting a recording, making captions, exporting, cancelling and updating.
- Closing Vuoom (or choosing Quit in the tray) with unsaved changes or a running export asks first.
- A warning during the recording if the picture stops being saved, and a note afterwards if a microphone, the computer's sound or a camera dropped out part way.

### Fixed
- **Vuoom starts on a clean Windows.** It no longer needs Microsoft's Visual C++ package to be installed.
- **Hidden areas stay hidden.** They are placed exactly where you draw them while zoomed in, keep their place when you crop or change the frame, and no longer smear at the edges with motion blur.
- **Cut parts never flash up** at the edge of a cut in the exported video.
- Undo, redo and delete act on what you picked: a zoom, cut or speed change is no longer mixed up with its neighbor, and a plain click no longer counts as an edit.
- Arrows and groups keep their shape at the edge of the picture.
- Choosing a crop no longer changes the project until you apply it, and crop presets are measured on the recording itself.
- Automatic zooms follow the action inside a cropped picture. **Auto zooms from clicks** ignores your manual zooms, and a zoom can't be added past the end of the clip.
- Recording a window that you move keeps clicks, zooms and the smooth pointer in place.
- A display that was unplugged is never swapped for another one, and a source that can't be recorded says so right away instead of recording nothing.
- Adding a take can no longer remove the clip it was added to, and its pointer matches the clip's. A recording never deletes more than the one earlier take it asked about.
- Saving over a project keeps the earlier save until the new one is whole, wherever it is cut off.
- Exports write to a temporary file of their own, so a cancelled or failed one never replaces or leaves behind a file. A graphics card reset stops the export with a message instead of black frames, and Vuoom picks up the new device by itself.
- Text labels, step markers, curved arrows, outlines, key presses and the camera bubble are drawn in the exported video the way the editor shows them.
- 1440p and 4K recordings shrink more evenly, so thin lines keep the same weight.

### Changed
- Crash recovery loses less: pauses, sound and pictures are written together as the recording goes, and a damaged end is dropped instead of the whole take.
- Projects from other people are checked before they are opened: damaged or oversized files are refused, and pictures on a network are left out.
- The diagnostics report leaves out file and folder names.
- Less memory and work: mouse movement is recorded at most 250 times a second, the preview skips what the editor draws itself, and large pictures are limited before they are opened.

## [2.8.4] - 2026-12-13

### Changed
- Choose a region, full screen or window on Home. Audio and camera stay within reach, and recording presets are under **Options**.
- The recording bar starts compact and lets you open a live preview during a take. Saved preview preferences still apply.
- Editor tools stay visible with their names. The **Video** tab groups settings by task, and **Selection** shows controls for the current tool or item. Press `Ctrl+F` to find a video setting.
- Export starts with MP4 unless you chose another default. GIF and WebP clearly indicate when sound will be omitted. Open **Advanced options** to adjust frame rate, width and quality or set an animation size target.

## [2.8.0] - 2026-12-08

### Graphics, GPU Compositor & Camera Physics
- **Linear-light studio compositing & analytical shadows (`composite.wgsl`, `compositor.rs`, `layout.rs`):** Upgraded window shadows to a 2-layer analytical contact-AO + Gaussian penumbra tinted by `Shadow::color`, clamped linear-light rounded-corner antialiasing, subtle top-weighted inner glass rim and outer contrast hairline on framed takes (keeping unframed output bit-exact), linear-light gradients with studio key-light falloff, 1.5-LSB TPDF IGN dithering across backgrounds and motion blur, and real GPU mip-sampled `Background::Blur`.
- **Sharper, faster resampling & centered motion blur (`composite.wgsl`, `scene.rs`, `compositor.rs`):** Added 2×2 neighborhood anti-ringing clamping to Catmull-Rom upscaling, fixed `1.25×–2.25×` Lanczos-2 box-filter collapse with CPU-precomputed uniform weights (eliminating shader `sin()` calls), disabled ROP blending on the opaque fullscreen composite pass, capped mipmap generation to required levels, and upgraded motion blur to a centered 180° shutter with stratified IGN jitter and adaptive 8–16 taps.
- **256×256 local cursor layer, 9-tap shadows & SDF pill overlays (`compositor.rs`, `sprite.wgsl`, `shapes.wgsl`, `shapes.rs`):** Replaced the full-resolution 4K `PointerLayer` with a bounded 256×256 local cursor target (128× VRAM/fillrate reduction), upgraded sprite shadows to a 9-tap Vogel-disk kernel, upgraded click ripples with easing + dark contrast underlay, added rounded-box and feathered inverted-SDF spotlight primitives, and cached `glyphon` prepared text state.
- **Mipmapped linear-light webcam PiP & capture quality (`compositor.rs`, `camera.wgsl`, `vuoom-camera`):** Added `frame_id` upload deduplication, linear-light mipmapped `Bgra8UnormSrgb` camera compositing with exact pixel SDF AA, fractional area downscaling, and Windows WIC JPEG quality 0.88.
- **Zoom & camera physics fixes (`vuoom-zoom`):** Fixed `CameraTarget::Manual` dead-zone offset, added spring settle snapping to reclaim static-frame deduplication seconds earlier, harmonized pan/zoom coupling, retained exiting `ZoomStyle` during zoom-out, and replaced linear keyframe scans with an O(F+K) cursor.

### Engine, Capture, Preview & Export Optimization
- **Decoupled GPU caches & direct mapped NV12 MP4 pipeline (`compositor.rs`, `session.rs`, `mp4.rs`, `macos/mp4.rs`):** Split `CompositeCache` into `SourceCache` + 2-slot LRU `TargetCache`, upgraded x86_64 AVX2 NV12 to 16 px/iter `_mm256_madd_epi16`, added bit-exact AArch64 NEON NV12 SIMD, wired direct GPU-mapped staging → recycled NV12 (`enc_cap = 2` at 4K), added direct-to-`CVPixelBuffer` writes and 4096-frame audio coalescing on macOS, and upgraded Windows `+faststart` to 1 MiB buffered copies.
- **Fused FrameStore & cancellable seeks (`frame_store.rs`, `session.rs`, `commands.rs`):** Fused parallel strip diff + word-wide `u64` XOR + duplicate detection with buffer recycling, added evicted `Arc<Vec<u8>>` recycling and persistent decode scratch, made `keyframe_near()` lock-free via positional reads, and added `seek_gen` cancellation mid-delta-replay.
- **Pipelined GIF/WebP, zero-alloc audio & capture hardening (`vuoom-encode`, `vuoom-audio`, `vuoom-capture`, `vuoom-preview`):** Offloaded GIF LZW writes onto a dedicated scoped thread with compile-time Bayer tables and single-pass size estimation, reused `OwnedPicture` across WebP frames with fast slider estimation, added zero-alloc `WavWriter` + 48 kHz 1:1 `WavStream` fast path, fixed macOS SCK buffer recycling, added Windows DXGI scratch reuse + zero-copy unchanged-frame fast path, enabled `TCP_NODELAY` + instant latest-frame replay on preview reconnect, and parallelized thumbnail shrinking.

### Frontend Performance & Studio Visual Craft
- **WebGL2/2D preview, HiDPI viewport waveform & indexed timeline (`preview.ts`, `Waveform.tsx`, `geometry.ts`, `createEditor.ts`, `Stage.tsx`, `Timeline.tsx`, `sync.ts`, `CropEditor.tsx`):** Fixed dropped pointer-release coordinates and hidden-window preview disconnects, added WebGL2 GPU texture blit with 2D `alpha:false`/`desynchronized:true` fallback, rebuilt Waveform as a viewport-sized HiDPI two-tone rounded-cap canvas dimmed inside cuts, unified cuts and speed regions into one indexed timeline map with clock-anchored audio resync, rendered real Stage annotation fades with per-ID drag invalidation, moved the playhead to compositor-only `translate3d`, loaded filmstrips on demand, and eliminated drag reflows/storage thrash.
- **Export-truth Stage, token purity & Studio UI (`src/styles/**`, `RecordOverlay.*`, `ui.tsx`, `Inspector.tsx`, `StatusBar.tsx`, `scripts/check-tokens.mjs`):** Restored square export-truth Stage corners, removed crimson leaks and purple swatch stops, fixed the inverted ruler tick contrast hierarchy, separated Cut/Zoom/Pen/Arrow hues, added accessible roving-tabindex `SwatchGroup` with 44×28 backdrop miniatures and live CSS-var frame cards, unified `RecordOverlay` onto Tungsten design tokens, removed playback busy-pulse from `StatusBar`, and enforced token hygiene in CI.

## [Unreleased]

### macOS
- **Guided permission setup (`Permissions.tsx`, `permissions.ts`, `commands.rs`, `home.css`):** The three permission cards are one two-step setup card (Screen Recording, Accessibility; Input Monitoring is no longer asked for, Accessibility covers it). Each step has one button and a live state: Turn on, waiting for the switch, Restart Vuoom, On. Vuoom is told the moment a switch is turned on in System Settings and comes back to the front after Accessibility; Record takes the user through the same steps instead of failing.
- **Stale permission switches repair themselves (`commands.rs`):** A build without a Developer ID is a new app to macOS after every update, so the switch in System Settings stayed on but belonged to the old build and toggling it changed nothing. Asking for a permission Vuoom doesn't have now clears that record first (`tccutil reset`, Vuoom only), so the next switch always takes.
- **Screen Recording that only needs a restart is detected (`commands.rs`, `lib.rs`):** A fresh copy of Vuoom is asked (`--probe-screen-access`), because a running process keeps the answer it got at launch. The card then offers a one-click restart instead of asking again.

### Fixed
- **Redo after Undo (`createEditor.ts`):** The Redo button went dead after every Undo since 2.5.0 (the re-sync counted as a new edit); the keyboard shortcut was unaffected.
- **macOS save paths and folders (`saveDir.ts`, `commands.rs`, `Settings.tsx`):** Exports were offered as `Vuoom\<name>` (a Windows separator inside the file name), "Open folder" launched `explorer`, and the default folder was described as "in Videos".
- **Pointer shapes without `NSApplication` (`vuoom-input/src/mac/cursor.rs`):** A missing standard cursor no longer panics on the event tap's thread.

## [2.6.0] - 2026-11-29

### Crispness, Quality & Performance
- **Linear-light high-acuity GPU resampling (`composite.wgsl`, `compositor.rs`):** Replaced gamma-space bilinear/box-average resampling with sRGB→linear **9-tap exact Catmull-Rom bicubic** for zoom upscaling and **Lanczos-2 weighted linear-light downscaling** for preview and framed output, while keeping unmodified 1:1 pixels bit-exact.
- **Exact physical-pixel Stage preview (`createEditor.ts`, `Stage.tsx`, `session.rs`):** Removed 160px bucket rounding and the 480px floor so settled frames match the canvas's exact physical display pixels (`devicePixelContentBoxSize` / fractional rect × DPR), repaint on shrink and grow, show `Fit · XX%` scale, and use exact fractional CSS widths at `100%`.
- **Sharper framed exports & faster scrubbing:** Preserved native 1:1 width on framed 1080p MP4 Balanced exports (`ExportDialog.tsx`), tightened motion blur to a `1/120s` shutter (`BLUR_MIN_PX = 1.5`), upgraded `FrameStore` to a bounded 8-frame / 128 MB LRU decode cache, and binary-searched active click ripples.

### Zero-Lag Mouse Pointer, Drag & Click Ripple Sync
- **Sample-and-hold frame selection (`session.rs`):** Switched frame lookup from nearest-neighbor to latest frame at or before `t` so future desktop frames never jump ahead of the pointer or click ripple.
- **DXGI timestamp separation (`dxgi.rs`):** Separated frame presentation monotonicity (`last_frame_qpc`) from pacing wall time (`last_sent`) to eliminate post-readback timestamp drift.
- **Drag-locked, click-pinned cursor smoothing (`normalize.rs`, `cursor.rs`):** Preserved `ButtonUp` as `InputEvent::DragEnd`, lowered default cursor smoothing (`50ms → 20ms`) and `PRESS_DOWN` (`60ms → 20ms`), kept raw interpolated tracking during drags, and hard-anchored smoothing to zero at every click and drag boundary so pointer tip and ripple center stay locked.

### Main Screen (Home), Project Naming & Auto-Update Polish
- **Flagship Home launcher (`Home.tsx`, `home.css`, `StudioArt.tsx`):** Balanced 2-column studio layout with aligned `New recording` / `Studio` headers, full-width non-truncating Audio, Camera, and Recording Options rows (with Frame & Mouse pointer controls), featured `Sample clip` studio stage preview, 3 one-click capture presets, and crisp aspect-preserving recent cards.
- **Persisted project naming & inline renaming (`vuoom-project`, `session.rs`, `Titlebar.tsx`, `Inspector.tsx`, `Home.tsx`):** Added `display_name` to `Project`, undoable `set_project_name`, async `rename_project_bundle`, smart auto-naming on recording stop, Unicode-preserving filenames, studio rename pills with pencil icons in Titlebar (`F2`) and Inspector, File menu & Command Palette `Rename project…`, and inline renaming on Home recent cards.
- **Cleaner launches & instant live releases:** Marked clean exit before Windows installer relaunch to eliminate false post-update crash toasts, quieted redundant post-recording announcement toasts, and switched `release.yml` to publish live releases (`releaseDraft: false`).

## [2.5.0] - 2026-11-28

### Redesign — Tungsten Darkroom & Daylight Archival Studio

A ground-up desktop UI redesign uniting Vuoom's desktop studio with its brand identity while tightening accessibility (WCAG 2.2 AA), keyboard precision, and startup/bundle performance (before/after captures in [`docs/ui-redesign/screenshots/`](./docs/ui-redesign/screenshots/)).

- **Design System, Themes & Zero-Flicker System Sync (`src/styles/tokens.css`, `src/themes.ts`, `index.html`):**
  - Introduced **Tungsten Darkroom** (smoked obsidian chrome with warm specular `--rim` highlights) and **Daylight Archival Studio** (warm archival paper chrome), paired with a neutral matte video **Stage** (`#181818` / `#D8D8D8`) so recordings never pick up a color cast.
  - Added automatic **System** appearance resolution before first splash paint (zero light-mode startup flash) with live OS theme synchronization, alongside calibrated `Mono Dark`, `Mono Light`, `Graphite`, and `Midnight` appearances.
  - Separated WCAG 2.2 AA Record Crimson button fills (`--record: #C62F38`, `>= 5.4:1`) from text tokens (`--record-text`), calibrated all text/status/border contrast across all 6 themes, subsetted `@fontsource-variable/inter` to Latin only (`-135.5 KB` gzip in `dist/`), and restored `tabular-nums` for every timecode, dimension, and byte readout.
  - Replaced all 9 `backdrop-filter: blur()` usages and `100vmax` spread shadows with opaque `.island` surfaces and bounded dim rectangles; removed all infinite idle CSS animations and gated motion cleanly behind `prefers-reduced-motion` and Settings -> Reduce motion (`MOTION.md`).
- **Home, Titlebar & StatusBar (`Home.tsx`, `Titlebar.tsx`, `StatusBar.tsx`, `StudioArt.tsx`):**
  - Rebuilt Home into a top-aligned 2-column studio layout (capture modes & inline audio/camera/options controls on the left; recent projects contact sheet or bespoke SVG empty-state reel on the right) that fits both `1280×800` and `880×560` without scrolling.
  - Standardized Titlebar chrome, hid disabled Undo/Redo on Home, aligned `File`/`View` menus, and upgraded StatusBar with semantic recording/save states and quick shortcuts.
- **3-Column Studio Workspace, Stage, Crop & Timeline (`App.tsx`, `ToolRail.tsx`, `Stage.tsx`, `CropEditor.tsx`, `Timeline.tsx`):**
  - Promoted `ToolRail` to a full-height left column (`116px` labeled / `48px` compact) so all 11 tools and the collapse toggle fit cleanly even at `880×560` with zero clipping.
  - Rebuilt `CropEditor` into a 2-row stage grid (`minmax(0, 1fr) auto`) with a single-row `37px` floating bar at `1280×800` (`Free`, ratios, `X/Y/W/H` scrubbers, `Reset`, `Cancel`, `Apply`), automatic `Bounds` disclosure on narrow viewports, 1px/10px source-pixel keyboard stepping, 1-source-pixel crop persistence (`1e-5` full-frame tolerance across frontend & `vuoom-project`), and exact preservation of custom Frame padding/corners/shadow across Crop Apply/Cancel.
  - Added true 1:1 physical-pixel `"100%"` stage zoom, keyboard-accessible `role="slider"` playhead & trim handles on Timeline, zero-overlap compact Timeline header (`<= 560px`) with viewport-clamped `View` menu, and a static waveform loading baseline.
- **Inspector, Modals & Recording Overlays (`Inspector.tsx`, `Settings.tsx`, `ExportDialog.tsx`, `CommandPalette.tsx`, `SourcePicker.tsx`, `Permissions.tsx`, `RecordOverlay.tsx`, `WindowPicker.tsx`):**
  - Pinned Inspector's `36px` WAI-ARIA `tablist` (with roving focus and manual tab lock) and `32px` search bar outside scroll; opened fresh clips with a `.clip-summary` header, `Frame` expanded, grouped disclosures (*Framing*, *Motion*, *Sound & Text*, *Presentation*, *Clip facts*), armed-tool quick placement, multi-select shared edits, Fixed-point X/Y scrubbers, and color-accurate click-effect previews.
  - Redesigned Settings (`760px` with pinned header, `System` split card, 6 scoped `[data-theme]` miniatures, inline Storage recovery confirmation, keyboard-safe `HotkeyField`), ExportDialog (`640px` with pinned header/footer at `880×560`, balanced 3-up format cards, deduplicated presets, abortable `Fit under`), CommandPalette (WAI-ARIA `combobox`, Raycast footer, `Home`/`End` scroll), SourcePicker (pinned search + Refresh), and macOS Permissions (`Input Monitoring` + persistent retry errors).
  - Rebuilt `RecordOverlay` into a single-row opaque `44px` HUD with smart top-flip on low selections, compact `Setup` menu (`< 1040px`) matching full `Options`, keyboard 1px move / Shift+resize + display-clamped physical W×H inputs, reliable `"Continue without camera"` engine sync before capture start, 4s camera first-frame timeout, keyboard-navigable `WindowPicker`, and complete `zh-CN` translations (`1,169/1,169` keys).
- **Verified Budgets (`v2.5.0` vs `v2.4.0`):**
  - Packaged `dist/` standalone: `1,363.4 KB` raw / `531.5 KB` gzip (**-49.6 KB raw / -135.5 KB gzip** vs `v2.4.0`, under `1,478 KB / 694 KB` budget).
  - Windows `vuoom.exe`: `31,301,120 B` (**-155 KB** vs `v2.4.0`).
  - Live WebView2 splash-to-usable: `1,647 ms` (**-437 ms** vs `v2.4.0`'s `2,084 ms`, under `2,050 ms` budget), `4.28 MB` JS heap, `0` console/runtime errors.

## [2.4.0] - 2026-11-27

### Performance & Engine Optimizations (Low-End Hardware & OBS-Level Export Pipeline)

- **Universal Stage-1 duplicate-frame deduplication (`FrameKey` + `StreamFrame::Repeat`):** Screen recordings often hold static frames while paused, reading, or thinking. Exporters now compare lock-free pixel IDs (`FrameStore::pixels_id_at`), webcam indices (`Frames::index_at`), and visually observable scene parameters (`Scene::visually_equal`, ignoring `ResolvedCamera::t`) *before* LZ4 decoding, GPU upload, or pixel encoding—emitting zero-copy repeats directly across MP4 (`Mp4Encoder::write_repeat`), GIF (`export_gif_stream_dedup`), and animated WebP (`export_webp_stream_dedup`).
- **Double-buffered GPU `ExportStream` & plain 1:1 CPU fast path (`vuoom-render`):**
  - Eliminated double `device.poll(Wait)` stalls by combining render + readback copy into one queue submission and double-buffering two readback staging buffers via `ExportStream` (`WaitForSubmissionIndex` overlapping frame `N + 1` on GPU with frame `N` encode on CPU).
  - Unstyled 1:1 frames (`is_plain_1to1`) bypass the GPU entirely with parallel `rayon` BGRA→RGBA swizzling into recycled staging vectors.
  - Added growable reusable `shape_vbuf`/`layer_vbuf`, shaped `LabelKey`/`CaptionKey` `glyphon::Buffer` caches, zero-copy `fontdb::Source::Binary` bundled fonts, and parallel `FontSystem::new()` overlapped with GPU adapter selection.
  - Updated adapter initialization to `Backends::PRIMARY` + `PowerPreference::HighPerformance` with discrete hardware fallback (`Quadro M1200` selected over Integrated `Intel HD Graphics 630` on hybrid laptops) and an automatic `is_software` fast shader fallback (`taps: [1.0, 1.0]`, `blur: 0.0`) on CPU rasterizers.
- **L1/L2-friendly parallel GIF quantizer & faster WebP defaults (`vuoom-encode`):**
  - Replaced the single-threaded 33.5 MB (`1 << 24`) `GlobalQuantizer` cache with `rayon` per-row quantization using `64 KB` (`1 << 14` `u32`) per-thread caches; reduced `PALETTE_SAMPLE_FRAMES` to `24` reusing sample 0.
  - Tuned WebP defaults to `method: 3`, gated expensive `use_sharp_yuv` on `!lossless && method >= 5 && quality >= 90`, and capped lossless `method <= 2`.
- **Windows H.264 MediaFoundation & frame store tuning (`src-tauri`):**
  - Fixed Windows encoder probe order `[(true, true), (true, false), (false, true), (false, false)]` so hardware MFTs are never skipped prematurely on strict profile negotiation, and configured `H264_PROFILE_MAIN` + `QualityVsSpeed = 30` when falling back to software encoding; processed `rgba_to_nv12` in 8-row-pair cache-friendly strips.
  - Added reusable `ReadState::scratch` read buffer in `FrameStore` (`frame_store.rs`), direct clone fast path in `LivePreview::sample`, parallel PNG thumbnail generation via `encode_png_fast_to_vec`, and offloaded heavy/blocking Tauri commands (`thumbnails`, `seek`, `export_*`, `estimate_gif`, `save/open_project_bundle`, recovery/diagnostics/undo/redo, `list_windows`) to `spawn_blocking` while preserving synchronous record-overlay ordering.
- **Lower idle WebView2 & recording UI overhead (`src/`):**
  - Removed continuous infinite CSS blur (`blur(20px)` + `glow-drift`) and `box-shadow` (`live`) animations on Home (`src/styles/home.css`) to eliminate constant WebView2 idle repaints.
  - Paused the editor `preview` WebSocket while recording overlay owns the screen (`src/editor/createEditor.ts`), gated `ExportDialog` 1s elapsed timer on active export + `!document.hidden`, and serialized size estimation probes via `createSyncSlot`.

### Benchmarks (`--profile perf`, i7-7820HQ / Intel HD 630 + Quadro M1200)

- **`perf_4k_export`:** Adapter switched `Intel HD Graphics 630` -> `Quadro M1200 (Vulkan, DiscreteGpu)`; 4K plain export improved **+32.5%** (`20.0 -> 26.5 fps`, composite `42 ms -> 13 ms`); 4K framed (`4094×2304`) export held `17.5 fps` vs `17.4 fps` with composite nearly **2x** faster (`45 ms -> 24 ms`).
- **`perf_1min_exports` (60s 1080p realistic desktop recording, Studio frame + shadow + zoom):**
  - MP4 (`1080p @ 30fps`): **12.45 s** (`144.6 fps`, **4.82x** realtime), `7,156.7 KB`
  - WebP lossy (`1080p @ 20fps`, `q=80`): **22.64 s** (`53.0 fps`, **2.65x** realtime), `512.5 KB`
  - WebP lossless (`1080p @ 20fps`): **29.02 s** (`41.4 fps`, **2.07x** realtime), `260.2 KB`
  - GIF (`1280px @ 15fps`, `dither=true`): **5.66 s** (`159.0 fps`, **10.60x** realtime), `2,322.2 KB`
- **Packaged `dist/` bundle (`vite build`):** `1,446,889 B` (`1,413.0 KB`) raw / `682,987 B` (`667.0 KB`) gzip (within `<= 1,478 KB raw / <= 694 KB gz` budget).

## [2.3.0] - 2026-11-27

### Added

- **Animated WebP export ([#100](https://github.com/Razee4315/Vuoom/issues/100)):** New WebP export format powered by vendored Google `libwebp` (`crates/vuoom-encode/src/webp.rs`) supporting lossy quality control, pixel-exact Lossless mode, up to 60 fps, debounced size estimation, `Fit under __ MB` target sizing, and format preference in Settings (`v2.3.0` keeps Apache-2.0 compliance).
- **Mini Bar mode & Countdown Start Now:** Turning **Live preview** off collapses the floating recording panel into a compact `420×68` Mini Bar with time, compact audio meters, Pause/Resume, and Stop (disabling live preview frame encoding and WebSocket streaming cleanly); countdown adds an SVG progress ring and a **Start now** control (also bound to `Enter`).
- **Paused frosted veil:** Pausing mid-take overlays a clear status veil with a one-click **Resume** pill inside the monitor stage.

### Fixed

- **Recording startup overlap & inner button collision:** Kept the selector overlay mounted through `preparing` until `enter_stopbar` finishes shrinking and parking the host window so the panel no longer flashes full-screen over the desktop at take start; anchored `.rec-timebox` and `.rec-btn-group` side-by-side inside dedicated header (`36px`) and bottom deck (`54px`) chrome so timer readouts, keyboard hints, Pause/Resume, and Stop never overlap.
- **Work-area & window-aware panel parking:** `enter_stopbar` and `set_panel_size` now park inside `mon.work_area()` (clearing taskbars/Docks) across 8 candidate perimeter positions (`pick_panel_spot`) and avoid recorded regions and captured window bounds (`BorderState::avoid_rect`).
- **Timer & meter background hygiene:** Recording elapsed ticker and `AudioControls` level polling clean up properly and pause when `document.hidden` becomes true.

## [2.2.0] - 2026-11-23

### Performance & Efficiency
- Cut Rust host idle CPU by **58.8%** when focused (`0.456% -> 0.188%` single-core) and to **0.00%** when minimized (`0.094% -> 0.000%`), reducing total app + WebView2 idle CPU by **19.6%** focused and **22.9%** minimized (`Permissions.tsx` now skips macOS permission IPC/focus/4s polling on Windows and pauses/stops macOS polling when granted or hidden).
- Stripped the browser mock backend (`install-*.js`, `41.4 KB` raw / `14.0 KB` gzip) from packaged desktop builds via build-time `!__TAURI_BUILD__` tree-shaking and disabled `modulePreload` polyfill (`dist/` `-41.6 KB` raw / `-14.0 KB` gzip, Vite internal build `-31.9%` faster).

### Security & Dependencies
- Lockstep upgrade to Tauri `2.12.7` (`tauri-plugin-updater 2.14.1`, `@tauri-apps/api 2.12.5`, `@tauri-apps/cli 2.12.6`, and updated plugins), pulling `zip 9.8.2` to eliminate all 6 `zip 4.x` advisories (`RUSTSEC-2026-0367/0368/0369/0429/0545/0548`).
- Patched Rust transitive dependencies (`url 2.5.9`, `cookie 0.18.3`, `clipboard-win 5.4.3`, `swash 0.2.10`, `event-listener 5.4.2`, `memmap2 0.9.12`, `rustix 1.1.6`), cutting `cargo-audit` vulnerabilities from `9 -> 2` (and warnings `23 -> 13`), deduplicating `color_quant 1.1.0`, trimming unused crate dependencies (`cargo-machete` `0`), and making `cargo-deny check` green (`advisories`, `bans`, `licenses`, `sources`).
- Updated frontend tooling to Vite `8.3.8`, `vite-plugin-solid 2.11.17`, Biome `2.6.8`, TypeScript `5.9.3` (`ES2023`), and `@fontsource-variable/inter 5.3.0`, cutting `pnpm audit` advisories from `19 -> 9` (`0` advisories shipped in `dist/`).

### Build & Tooling
- Dropped unused mobile `staticlib`/`cdylib` crate types, enabled `rust-lld` linker on Windows x64 MSVC, and tuned dev debuginfo to `line-tables-only` (`debug = false` on dependencies): **-31.1%** `cargo clippy`, **-32.5%** `cargo test --workspace`, and **-15.4%** isolated incremental release build.
- Updated workspace MSRV to `1.90` and resolved Rust `1.100` Clippy/Cargo lints (`session.rs` duplicate `#[allow]`, macOS-gated `vuoom-input` `tracing`).

### Platform & Reliability (since v2.1.0)
- Native macOS support on Apple Silicon (macOS 14+) (#102).
- Explicit state machines for the record, update, and export flows (#101).

## [2.1.0] - 2026-10-31

### Added
- Try a sample clip, on Home, in the File menu and on the welcome card: the whole editor to play
  with before recording anything.
- A big area at 60 fps offers 30 fps before the take, on a PC that may struggle with it.
- Simplified Chinese: the whole app, the installer, and captions that split properly (#94).
  Vuoom picks it up from Windows, and Settings has a language switch.
- Add a take: File > Add a take to this clip records onto the end of the clip, sharing one
  timeline with its pointer, zooms and sound, so a video can take more than one go (#30).
- Numbered steps: the Step tool (`N`) places 1, 2, 3 in discs for walkthroughs.
- Curved arrows, with weights up to 5%. Hold `Shift` while drawing for 45 degree steps, and
  squares with the Shape tool, which can now draw ellipses too. A new arrow takes the color
  and weight of the last one.
- Hide can pixelate instead of blacking out.
- Slow motion: a speed region goes down to 0.25x.
- An export says how long it has left. Opening a project shows that it is working.
- The Vuoom website at <https://razee4315.github.io/Vuoom/>: download, features, comparisons,
  guide, shortcuts, FAQ, changelog, privacy, terms, security, licences and a press kit.
- `CHANGELOG.md`, `PRIVACY.md` and `SUPPORT.md`.
- Settings > About > Copy report: your Vuoom and Windows versions, GPU, displays and the
  end of the log, ready to paste into a bug report (your user folder is hidden, nothing is
  sent). Open logs folder sits next to it. If Vuoom didn't close normally last time, it
  offers the report on the next launch.
- Auto zoom: a take recorded without pressing Ctrl+Shift+Z now gets a few calm zooms where
  you clicked (at most four a minute, none longer than 8 seconds), with a Remove button on
  the notice. Press the hotkey even once and only your own zooms are used. Switch it off in
  Home > Options, the record panel's Options menu or Settings.
- The smooth pointer changes shape like the real one: a text beam over text, a hand over a
  link, resize and move arrows, a crosshair.
- Your own pointer: Clip > Pointer > Look can use any picture as the pointer (click its
  preview to set where it points) or a simple dot, with an opacity slider and a shadow
  switch. New takes start with the look you chose last.
- Click effects: four animations (Ripple, Rings, Pulse, Burst) in any color, with size,
  length and opacity sliders, under Clip > Overlays.
- The zoom and stop hotkeys can be changed (Settings > Shortcuts), and the app you are
  recording no longer receives them: Ctrl+Shift+Z used to also trigger Redo in it.
- The region picker offers the area you recorded last time, and Record remembers whether you
  last recorded a region, the full screen or a window.
- MP4 exports keep the take's own size, up to 4K, and its frame rate. "Balanced" is 1080p at
  30 fps and "High quality" is the full size at up to 60 fps (they were 1000 and 1280 px wide).
- GIF gradients (backdrops, shadows, the webcam) are dithered so they don't show bands, with
  a switch in the export card. Flat interface colors are left as they are.

### Changed
- 4K is much lighter: unchanged parts of the screen cost nothing to store or read back, and
  an export reads, draws and encodes side by side. Measured on a 4-core machine with no GPU,
  frames store at 96 fps with a video playing on a 4K screen, and 300 to 580 fps while typing.
  A playing preview uses a lighter frame and sharpens when it stops.
- MP4 exports get the bitrate 4K at 60 fps calls for, where they used to stop at 50 Mbps.
- Text labels fade in and out in exports as they do in the editor.
- A frame (Subtle, Studio) is now added around the recording instead of squeezing the
  recording into the same size: the picture keeps its shape and every pixel, so text stays as
  sharp as it was recorded. Annotations on a project saved with a frame may sit a little to
  the side of where they were.
- MP4: frames reach the encoder in its own format with a fixed BT.709 conversion that is
  written into the file, so colors look the same in every player. The encoder uses the High
  profile and variable bitrate, with a keyframe every two seconds.
- Exports and the editor preview are scaled on the GPU, averaging every source pixel, rather
  than on the processor afterwards: faster, and small text no longer breaks up when a take is
  exported smaller than it was recorded.
- Recording is lighter: only the rows of the screen that changed are compressed, frame buffers
  are reused, and the editor preview is drawn at the size it is shown.

### Fixed
- Every take lost its opening frames while the audio devices opened. Frames are now taken from
  the first one, at any resolution.
- A hide mask stays on what it covers through a zoom and never fades. Private details could
  slide out from under one during a zoom, or show through while it faded in.
- A long 4K export can't run the computer out of memory: frames used to pile up whenever the
  encoder fell behind.
- A framed 4K take exports: its picture is wider than H.264 allows, which used to fail.
- Takes of a mostly still screen export at the frame rate they were recorded at, instead of a
  rate worked out from how little moved, which made zooms stutter.
- Window takes: the pointer, clicks and zooms were a title bar's height off.
- A region dragged off the edge of the display keeps its shape, and the pointer stays on target.
- HDR displays record through Windows Graphics Capture, which converts the picture.
- Clicks outside the recorded area no longer zoom or show a ripple.
- The smooth pointer is sized to your screen, so it doesn't shrink on a small region.
- Small text is readable in every theme, and status colors hold up on the light themes.
- The frame's shadow is drawn (the slider and the presets set it, nothing rendered it).
- A frame no longer stretches the recording sideways (about 4% on Subtle, 8% on Studio).
- Recording a window on Windows 10 now holds the frame rate you chose instead of capturing
  every screen refresh.
- The outermost row of pixels of an export is no longer mixed with the backdrop.
- Saving a project is now all-or-nothing: the new save is written beside the folder and
  swapped in only once complete, so a full disk or a crash mid-save can no longer break an
  earlier save. Vuoom checks for enough free space before writing anything (#30).
- Opening a project that can't be opened keeps the clip you had, and says why in plain words
  (folder gone, save cut short, damaged file). A project cut short opens with the frames that
  survive instead of failing outright.
- `SECURITY.md` and `NOTICE` now describe the app as it is: the two network requests it makes
  (the update check and the one-time captions model) and the built-in GIF encoder.

## [2.0.0] - 2026-09-24

A new studio: sound, a webcam, captions made on your PC, and tools to mark up your video.

### Added
- Microphone and system sound, kept in sync with the picture, with voice clean-up (noise
  removal and even volume).
- A webcam bubble in any corner: shape, size and mirroring are editable after recording.
- Offline captions made by whisper.cpp on your PC; fix, retime and restyle them, and save `.srt`.
- A smooth, redrawn pointer that can hide when still, and motion blur on zooms and pans.
- Pen and Marker (`P`), Spotlight (`L`), Zoom and Crop tools, alongside arrows, shapes,
  highlights and Hide for private details.
- Frame and backdrop controls: padding, corners, shadow, custom colours, four new backdrops
  and your own picture as the backdrop.
- Search in the Clip panel (`Ctrl+F`).

### Changed
- A calmer start screen with sound, camera and options on one row.
- A redesigned studio: tool rail grouped by task, a timeline with a frame strip, and panels you
  can show, hide and resize.
- Faster full-screen recording, a real-time live preview, and zooms that appear the moment you
  press `Ctrl+Shift+Z`.
- The recording panel never shows up in the video, even over the recorded area.
- Export settings are remembered and projects save instantly.

## Earlier versions

Versions 0.1.x are listed on [GitHub Releases](https://github.com/Razee4315/Vuoom/releases).

[Unreleased]: https://github.com/Razee4315/Vuoom/compare/v2.2.0...HEAD
[2.8.4]: https://github.com/Razee4315/Vuoom/compare/v2.8.3...v2.8.4
[2.2.0]: https://github.com/Razee4315/Vuoom/compare/v2.1.0...v2.2.0
[2.1.0]: https://github.com/Razee4315/Vuoom/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/Razee4315/Vuoom/releases/tag/v2.0.0
